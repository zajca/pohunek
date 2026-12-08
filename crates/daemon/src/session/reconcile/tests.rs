use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use pohunek_test_support::wait::{wait_until, HANG_GUARD};

use crate::agent::NativeReferenceProvenance;
#[cfg(target_os = "linux")]
use base64::Engine as _;
use pohunek_session_worker::{
    ChildIdentity as JournalChildIdentity, Journal, JournalRecord,
    RuntimeOutcome as JournalRuntimeOutcome, RuntimePhase as JournalRuntimePhase, Server,
    ServerArgs, WorkerConfig,
};
use pohunek_worker_protocol::AncestryMatcher;
use pohunek_worker_protocol::{
    ActiveIdentityClaim, ControlCode, ControlError, ControlMessage, ControlReader, ControlResponse,
    ControlWriter, Dimensions, Initialize, InitializeLimits, InputPolicy, InspectSnapshot,
    LaunchIdentity, ProcessIdentity, ReleasedIdentityClaim, ReportedLaunchIdentity, ResponseKind,
    RuntimePhase as WorkerRuntimePhase, SecretEnv, SessionId as WorkerSessionId, StopPolicy,
    SubagentField, SubagentPhase, SubagentSnapshot, TransactionId, Version, WorkerId,
    WorkerInstanceId,
};
use protocol::{
    AgentActivity, CwdSource, ProcessStartIdentity, ReportSequence, RuntimeInventoryStatus,
    RuntimeRef, RuntimeState, SessionId, SessionInfo, SessionNewParams,
    SessionReportNativeIdParams, SessionRuntime, SessionState, StateSource,
};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::net::UnixStream;

use super::{
    apply_worker_identities_with, import_worker_identities, import_worker_subagents,
    map_worker_subagents, merge_persisted_recovery, validate_worker_identity_process_facts,
    SessionRegistry,
};
use crate::agent::{InputRules, NativeSessionLaunch, SessionRefKind};
use crate::catalog_anchor::CatalogTrust;
use crate::procwatch::readable_host::ReadableHost;
use crate::procwatch::{
    ExitWatch, HostInspector, OwnershipMarkers, Pid, ProcessFact,
    ProcessIdentity as OsProcessIdentity, ProcessInspector,
};
use crate::runtime::lifecycle::DEV_WORKER_CONNECT;
use crate::runtime::{EnvironmentSource, LaunchEnvironment};
use crate::session::upgrade_preflight::{PreflightOptions, ReleaseInputs};
use crate::session::SessionRegistryConfig;
use crate::session::{ensure_official_runtimes, EnsureInputs};
use crate::store::{
    DesiredState, NativeIdentityOrdering, ResumeBinding, RuntimeRecord, SessionRecord,
    SessionWriteOutcome, Store, StoredInputRules,
};
use pohunek_service_config::preflight::PROBE_BUDGET;

/// Interactive shell for registries whose sessions run the default shell.
///
/// A fixed `/bin/sh` keeps the sessions independent of the host user's
/// `$SHELL` and its startup files, whose background helpers can hold the PTY
/// open past the stop deadline.
fn hermetic_shell() -> crate::session::ShellCommand {
    crate::session::ShellCommand::new("/bin/sh", std::iter::empty::<String>())
}

/// Claude's config-home variable the fixture registry declares, so a
/// Claude recovery binding's transcript preflight verifies a fixture
/// transcript instead of scanning the test host's own Claude home.
const FIXTURE_CLAUDE_CONFIG_DIR: &str = "CLAUDE_CONFIG_DIR";

/// A registry whose launch environment points Claude's config home at
/// `claude_home`, for tests whose fixtures restore a Claude recovery
/// binding through the transcript preflight.
fn replacement_registry_with_claude_fixture(
    config: SessionRegistryConfig,
    claude_home: &Path,
) -> SessionRegistry {
    let crate::runtime::EnvironmentSource::Fixed(mut variables) =
        crate::test_support::thread_environment_source()
    else {
        panic!("a test fixture supplies an explicit environment");
    };
    variables.insert(FIXTURE_CLAUDE_CONFIG_DIR.into(), claude_home.into());
    let allowlist = pohunek_worker_protocol::DEFAULT_ENVIRONMENT_ALLOWLIST
        .iter()
        .map(|name| (*name).to_owned())
        .chain([FIXTURE_CLAUDE_CONFIG_DIR.to_owned()])
        .collect();
    SessionRegistry::new_with_runtimes_and_environment(
        config,
        crate::agent::host::fixture::official_host(),
        crate::runtime::EnvironmentSource::Fixed(variables),
        allowlist,
    )
}

fn temp_root() -> crate::test_support::ScopedDir {
    // Short enough for worker sockets named by full session ids on macOS.
    crate::test_support::scoped_dir("ph-rec-")
}

fn create_private_dir(path: &Path) {
    std::fs::create_dir_all(path).expect("create private test directory");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .expect("secure private test directory");
}

/// Releases the drain fixture's barriers when the Linux-only drain test ends.
#[cfg(target_os = "linux")]
struct ReleaseFiles(Vec<PathBuf>);

#[cfg(target_os = "linux")]
impl Drop for ReleaseFiles {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::write(path, b"release");
        }
    }
}

/// The [`ReadableHost`] view with injectable enumeration, descendant and
/// marker failures.
#[derive(Debug, Default)]
struct RetryInspector {
    fail_descendants: AtomicBool,
    fail_enumeration: AtomicBool,
    fail_markers: AtomicBool,
    /// Whether failing marker reads report `Unobservable` (an image being
    /// replaced) instead of `PermissionDenied` (markers withheld).
    markers_unobservable: AtomicBool,
    /// Marker reads that still report `Unobservable` before the process
    /// reads normally again.
    unobservable_reads: AtomicUsize,
    descendant_calls: AtomicUsize,
    /// Marker reads (the per-process step of a sweep scan) made so far.
    scans: AtomicUsize,
    /// Process-table enumerations (`same_user_processes`) made so far.
    table_scans: AtomicUsize,
    /// The thread a current-thread test runtime runs its tasks on.
    executor_thread: std::sync::OnceLock<std::thread::ThreadId>,
    /// Whether a scan ever ran on [`Self::executor_thread`] instead of the
    /// blocking pool.
    scanned_on_executor: AtomicBool,
    /// Age every process reports, in milliseconds; `u64::MAX` reports none.
    age_ms: std::sync::atomic::AtomicU64,
    inner: ReadableHost,
}

impl RetryInspector {
    fn fail_enumeration(&self, fail: bool) {
        self.fail_enumeration.store(fail, Ordering::Release);
    }

    fn fail_descendants(&self, fail: bool) {
        self.fail_descendants.store(fail, Ordering::Release);
    }

    fn fail_markers(&self, fail: bool) {
        self.fail_markers.store(fail, Ordering::Release);
    }

    /// The next `reads` marker reads are `Unobservable`, then the process
    /// reads normally.
    fn unobservable_for(&self, reads: usize) {
        self.unobservable_reads.store(reads, Ordering::Release);
    }

    fn markers_unobservable(&self, unobservable: bool) {
        self.markers_unobservable
            .store(unobservable, Ordering::Release);
    }

    fn descendant_calls(&self) -> usize {
        self.descendant_calls.load(Ordering::Acquire)
    }

    fn table_scans(&self) -> usize {
        self.table_scans.load(Ordering::Acquire)
    }

    fn scans(&self) -> usize {
        self.scans.load(Ordering::Acquire)
    }

    /// Treats the calling thread as the executor: a scan on it is a scan
    /// on the async executor.
    fn pin_executor_thread(&self) {
        let _ = self.executor_thread.set(std::thread::current().id());
    }

    fn scanned_on_executor(&self) -> bool {
        self.scanned_on_executor.load(Ordering::Acquire)
    }

    /// Makes every process report `age` (`None`: the host cannot tell).
    fn set_age(&self, age: Option<Duration>) {
        let millis = age.map_or(u64::MAX, |age| {
            u64::try_from(age.as_millis()).expect("test age fits")
        });
        self.age_ms.store(millis, Ordering::Release);
    }
}

impl ProcessInspector for RetryInspector {
    fn identity(
        &self,
        pid: Pid,
    ) -> Result<Option<crate::procwatch::ProcessIdentity>, crate::procwatch::Error> {
        self.inner.identity(pid)
    }

    fn is_running(&self, identity: OsProcessIdentity) -> Result<bool, crate::procwatch::Error> {
        self.inner.is_running(identity)
    }

    fn parent_pid(&self, pid: Pid) -> Result<Option<Pid>, crate::procwatch::Error> {
        self.inner.parent_pid(pid)
    }

    fn process(&self, pid: Pid) -> Result<Option<ProcessFact>, crate::procwatch::Error> {
        self.inner.process(pid)
    }

    fn process_age(
        &self,
        _identity: OsProcessIdentity,
    ) -> Result<Option<Duration>, crate::procwatch::Error> {
        Ok(match self.age_ms.load(Ordering::Acquire) {
            u64::MAX => None,
            millis => Some(Duration::from_millis(millis)),
        })
    }

    fn same_user_processes(&self) -> Result<Vec<ProcessFact>, crate::procwatch::Error> {
        self.table_scans.fetch_add(1, Ordering::AcqRel);
        if self.fail_enumeration.load(Ordering::Acquire) {
            return Err(crate::procwatch::Error::from_io(
                "test_enumeration",
                std::io::Error::other("process table unreadable"),
            ));
        }
        self.inner.same_user_processes()
    }

    fn descendants(&self, root: Pid) -> Result<Vec<ProcessFact>, crate::procwatch::Error> {
        self.descendant_calls.fetch_add(1, Ordering::AcqRel);
        if self.fail_descendants.load(Ordering::Acquire) {
            return Err(crate::procwatch::Error::from_io(
                "test_descendants",
                std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "transient process inspection failure",
                ),
            ));
        }
        self.inner.descendants(root)
    }

    fn cwd(&self, pid: Pid) -> Result<PathBuf, crate::procwatch::Error> {
        self.inner.cwd(pid)
    }

    fn executable(&self, pid: Pid) -> Result<Option<PathBuf>, crate::procwatch::Error> {
        self.inner.executable(pid)
    }

    fn exit_watch(
        &self,
        identity: OsProcessIdentity,
    ) -> Result<ExitWatch, crate::procwatch::Error> {
        self.inner.exit_watch(identity)
    }

    fn ownership_markers(&self, pid: Pid) -> Result<OwnershipMarkers, crate::procwatch::Error> {
        self.scans.fetch_add(1, Ordering::AcqRel);
        if self.executor_thread.get() == Some(&std::thread::current().id()) {
            self.scanned_on_executor.store(true, Ordering::Release);
        }
        if self
            .unobservable_reads
            .try_update(Ordering::AcqRel, Ordering::Acquire, |left| {
                left.checked_sub(1)
            })
            .is_ok()
        {
            return Err(crate::procwatch::Error::Unobservable {
                operation: "test_markers",
            });
        }
        if self.fail_markers.load(Ordering::Acquire) {
            if self.markers_unobservable.load(Ordering::Acquire) {
                return Err(crate::procwatch::Error::Unobservable {
                    operation: "test_markers",
                });
            }
            return Err(crate::procwatch::Error::from_io(
                "test_markers",
                std::io::Error::from(std::io::ErrorKind::PermissionDenied),
            ));
        }
        self.inner.ownership_markers(pid)
    }

    fn foreground_process_group(
        &self,
        root_pid: Pid,
    ) -> Result<Option<Pid>, crate::procwatch::Error> {
        self.inner.foreground_process_group(root_pid)
    }
}

/// In-PTY identity reporter used by the worker-identity fixtures.
///
/// The worker accepts a hook report only from the reported process or one
/// of its descendants, so a report cannot come from the test process. This
/// runs inside the managed PTY, publishes its own process id, and forwards
/// request files verbatim to the private worker socket. Callers that want a
/// self-report use the published id; callers that report the PTY root rely
/// on this process being a descendant of it.
///
/// Requests and responses are published through a temporary file plus a
/// rename so neither side can observe a partial file.
const IDENTITY_REPORTER: &str = r#"import json
import os
import socket
import sys
import time

pid_path, inbox = sys.argv[1], sys.argv[2]
endpoint = os.environ["POHUNEK_WORKER_SOCKET_PATH"]
os.makedirs(inbox, exist_ok=True)


def publish(path, payload):
    staged = path + ".staged"
    with open(staged, "wb") as handle:
        handle.write(payload)
    os.replace(staged, path)


publish(pid_path, str(os.getpid()).encode())

# Exit as soon as the launching process is gone, so the reporter never holds the
# PTY open past the lifetime of the tree it belongs to.
parent = os.getppid()

while os.getppid() == parent:
    for name in sorted(os.listdir(inbox)):
        if not name.endswith(".req"):
            continue
        request_path = os.path.join(inbox, name)
        try:
            with open(request_path, "rb") as handle:
                payload = handle.read()
        except OSError:
            continue
        try:
            client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            client.connect(endpoint)
            client.sendall(payload.rstrip() + b"\n")
            answer = client.recv(4096).splitlines()[0]
            client.close()
        except Exception as error:
            answer = json.dumps({"ok": False, "error": str(error)}).encode()
        publish(request_path[:-4] + ".res", answer)
        os.remove(request_path)
    time.sleep(0.02)
"#;

/// Handle to one in-PTY reporter: its published id and its request inbox.
#[derive(Debug, Clone)]
struct Reporter {
    pid_path: std::path::PathBuf,
    inbox: std::path::PathBuf,
}

impl Reporter {
    /// Returns the shell fragment that starts this reporter in the PTY.
    fn launch(&self, script: &Path) -> String {
        format!(
            "python3 {} {} {} &",
            script.display(),
            self.pid_path.display(),
            self.inbox.display()
        )
    }
}

/// Writes the reporter script and declares one reporter per name.
fn identity_reporters(root: &Path, names: &[&str]) -> (std::path::PathBuf, Vec<Reporter>) {
    let script = root.join("identity_reporter.py");
    std::fs::write(&script, IDENTITY_REPORTER).expect("write identity reporter");
    let reporters = names
        .iter()
        .map(|name| Reporter {
            pid_path: root.join(format!("{name}.pid")),
            inbox: root.join(format!("{name}-inbox")),
        })
        .collect();
    (script, reporters)
}

/// Sends one hook request from inside the managed PTY and returns its `ok`.
///
/// Mirrors [`send_identity_hook`]'s contract so a call site only changes
/// transport, never its assertion.
async fn send_identity_hook_from(reporter: &Reporter, request: serde_json::Value) -> bool {
    static NEXT_REQUEST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    let sequence = NEXT_REQUEST.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let base = reporter.inbox.join(format!("{sequence:06}"));
    let request_path = base.with_extension("req");
    let response_path = base.with_extension("res");
    let staged = base.with_extension("req.staged");
    let mut encoded = serde_json::to_vec(&request).expect("encode hook");
    encoded.push(b'\n');
    wait_for_directory(&reporter.inbox).await;
    std::fs::write(&staged, &encoded).expect("stage hook request");
    std::fs::rename(&staged, &request_path).expect("publish hook request");

    let answer = wait_until(
        &format!("in-PTY reporter answer to {}", request_path.display()),
        || async { std::fs::read(&response_path).ok() },
    )
    .await;
    serde_json::from_slice::<serde_json::Value>(&answer)
        .expect("decode hook response")
        .get("ok")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// Waits until the reporter has created its inbox directory.
async fn wait_for_directory(path: &Path) {
    wait_until(
        &format!("in-PTY reporter inbox {}", path.display()),
        || async { path.is_dir().then_some(()) },
    )
    .await;
}

async fn send_identity_hook(socket: &Path, request: serde_json::Value) -> bool {
    let stream = UnixStream::connect(socket).await.expect("connect hook");
    let (reader, mut writer) = stream.into_split();
    let mut encoded = serde_json::to_vec(&request).expect("encode hook");
    encoded.push(b'\n');
    writer.write_all(&encoded).await.expect("write hook");
    let mut response = String::new();
    BufReader::new(reader)
        .read_line(&mut response)
        .await
        .expect("read hook response");
    serde_json::from_str::<serde_json::Value>(&response)
        .expect("decode hook response")
        .get("ok")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// Waits until the pid file holds a pid. Writers publish it by rename, and
/// an empty or unparsable file is treated as not published yet.
async fn wait_for_pid_file(path: &Path) -> u32 {
    wait_until("the nested pid file", || async {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|contents| contents.trim().parse().ok())
    })
    .await
}

fn process_start_identity(pid: u32) -> u64 {
    HostInspector::new()
        .identity(pid)
        .expect("inspect process identity")
        .expect("process is live")
        .start_identity
        .get()
}

#[test]
fn reconciliation_imports_immutable_launch_and_nested_active_identity() {
    let mut record = identity_record();
    record.active_agent_origin = Some(crate::store::ActiveAgentOrigin::Observed);
    let snapshot = identity_snapshot("native-launch");

    let active =
        import_worker_identities(&mut record, &snapshot).expect("import worker identities");
    assert_eq!(
        record.info.native_session_id.as_deref(),
        Some("native-launch")
    );
    assert_eq!(
        record
            .recovery
            .as_ref()
            .and_then(|binding| binding.native_session_id.as_deref()),
        Some("native-launch")
    );
    assert_eq!(record.info.active_agent.as_deref(), Some("claude"));
    assert_eq!(record.info.active_agent_base, Some(RuntimeRef::claude()));
    assert_eq!(record.info.active_agent_pid, Some(60));
    assert_eq!(
        record.info.active_agent_session_id.as_deref(),
        Some("nested-native")
    );
    assert_eq!(active.active.expect("active report").pid, Some(60));
    assert_eq!(
        record.active_agent_origin,
        Some(crate::store::ActiveAgentOrigin::Reported),
        "a worker-reported identity is reported, whatever the record held"
    );

    let conflict = import_worker_identities(&mut record, &identity_snapshot("different-launch"))
        .expect_err("immutable launch identity conflict");
    assert_eq!(conflict, "launch_identity_reference_mismatch");
    assert_eq!(
        record.info.native_session_id.as_deref(),
        Some("native-launch"),
        "conflicting hook must not replace the accepted launch identity"
    );
}

/// How one stored recovery binding relates to a worker's launch identity.
struct LaunchIdentityCase {
    name: &'static str,
    /// Edits the record before the worker's launch identity is imported.
    prepare: fn(&mut SessionRecord),
    /// Edits the identity the worker reports.
    report: fn(&mut ReportedLaunchIdentity),
    /// The rejection reason, or `None` when the identity is accepted.
    expected: Option<&'static str>,
}

fn no_spec(record: &mut SessionRecord) {
    record
        .recovery
        .as_mut()
        .expect("recovery binding")
        .native_launch = None;
}
fn no_spec_stored_id(record: &mut SessionRecord) {
    no_spec(record);
    record.info.native_session_id = Some("native-launch".to_owned());
    record
        .recovery
        .as_mut()
        .expect("recovery binding")
        .native_session_id = Some("native-launch".to_owned());
}
fn no_spec_stored_other_id(record: &mut SessionRecord) {
    no_spec_stored_id(record);
    record.info.native_session_id = Some("native-stored".to_owned());
    record
        .recovery
        .as_mut()
        .expect("recovery binding")
        .native_session_id = Some("native-stored".to_owned());
}
fn no_spec_stored_path(record: &mut SessionRecord) {
    no_spec(record);
    record.info.native_session_path = Some("/work/stored.jsonl".to_owned());
    record
        .recovery
        .as_mut()
        .expect("recovery binding")
        .native_session_path = Some("/work/stored.jsonl".to_owned());
}
fn path_spec(record: &mut SessionRecord) {
    record
        .recovery
        .as_mut()
        .expect("recovery binding")
        .native_launch = Some(test_native_launch(SessionRefKind::Path));
}
fn no_recovery(record: &mut SessionRecord) {
    record.recovery = None;
}
fn unchanged(_: &mut ReportedLaunchIdentity) {}
fn other_provider(identity: &mut ReportedLaunchIdentity) {
    identity.provider = "claude".to_owned();
}

/// A binding whose launch spec the migration could not restore carries no
/// reference kind; the worker's launch identity then decides nothing about
/// the binding, and only a stored reference that contradicts it is a
/// conflict.
#[test]
fn launch_identity_conflicts_only_on_a_real_contradiction() {
    let cases = [
        LaunchIdentityCase {
            name: "no spec, nothing stored",
            prepare: no_spec,
            report: unchanged,
            expected: None,
        },
        LaunchIdentityCase {
            name: "no spec, the same id stored",
            prepare: no_spec_stored_id,
            report: unchanged,
            expected: None,
        },
        LaunchIdentityCase {
            name: "no spec, another id stored",
            prepare: no_spec_stored_other_id,
            report: unchanged,
            expected: Some("launch_identity_reference_mismatch"),
        },
        LaunchIdentityCase {
            name: "no spec, a path stored for an id report",
            prepare: no_spec_stored_path,
            report: unchanged,
            expected: Some("launch_identity_reference_kind_mismatch"),
        },
        LaunchIdentityCase {
            name: "a path spec contradicts an id report",
            prepare: path_spec,
            report: unchanged,
            expected: Some("launch_identity_reference_kind_mismatch"),
        },
        LaunchIdentityCase {
            name: "no spec, another provider",
            prepare: no_spec,
            report: other_provider,
            expected: Some("launch_identity_provider_mismatch"),
        },
        LaunchIdentityCase {
            name: "no recovery binding",
            prepare: no_recovery,
            report: unchanged,
            expected: Some("launch_identity_recovery_missing"),
        },
    ];
    for case in cases {
        let mut record = identity_record();
        (case.prepare)(&mut record);
        let mut snapshot = identity_snapshot("native-launch");
        snapshot.active_identity = None;
        (case.report)(snapshot.launch_identity.as_mut().expect("launch identity"));

        let outcome = import_worker_identities(&mut record, &snapshot);

        assert_eq!(
            outcome.as_ref().err().copied(),
            case.expected,
            "{}",
            case.name
        );
        if case.expected.is_none() {
            assert_eq!(
                record.info.native_session_id.as_deref(),
                Some("native-launch"),
                "{}: the reported reference is recorded",
                case.name
            );
            assert_eq!(
                record
                    .recovery
                    .as_ref()
                    .and_then(|binding| binding.native_session_id.as_deref()),
                Some("native-launch"),
                "{}: the binding keeps the reference",
                case.name
            );
        }
    }
}

#[test]
fn reconciliation_rejects_stale_or_overlong_active_identity_and_clears_release() {
    assert_eq!(
        protocol::MAX_IDENTITY_CLAIM_TTL_SECS,
        pohunek_worker_protocol::MAX_IDENTITY_CLAIM_TTL_SECS
    );
    let mut expired = identity_snapshot("native-launch");
    expired
        .active_identity
        .as_mut()
        .expect("active identity")
        .expires_at = (OffsetDateTime::now_utc() - time::Duration::seconds(1))
        .format(&Rfc3339)
        .expect("format expiry");
    assert_eq!(
        import_worker_identities(&mut identity_record(), &expired).expect_err("expired identity"),
        "active_identity_expired_or_overlong"
    );

    let mut overlong = identity_snapshot("native-launch");
    overlong
        .active_identity
        .as_mut()
        .expect("active identity")
        .expires_at = (OffsetDateTime::now_utc()
        + time::Duration::seconds(
            i64::try_from(protocol::MAX_IDENTITY_CLAIM_TTL_SECS).expect("TTL fits i64") + 1,
        ))
    .format(&Rfc3339)
    .expect("format expiry");
    assert_eq!(
        import_worker_identities(&mut identity_record(), &overlong).expect_err("overlong identity"),
        "active_identity_expired_or_overlong"
    );

    let mut record = identity_record();
    import_worker_identities(&mut record, &identity_snapshot("native-launch"))
        .expect("initial active identity");
    let mut released = identity_snapshot("native-launch");
    released.active_identity = None;
    let unreported = import_worker_identities(&mut record, &released).expect("empty identity");
    assert!(!unreported.privately_reported);
    assert_eq!(record.info.active_agent.as_deref(), Some("claude"));
    released.active_identity_release = Some(ReleasedIdentityClaim {
        provider: "claude".to_owned(),
        process: ProcessIdentity {
            pid: 60,
            start_identity: 600,
        },
        sequence: 8,
    });
    let projection = import_worker_identities(&mut record, &released).expect("released identity");
    assert!(projection.privately_reported);
    assert!(projection.active.is_none());
    assert_eq!(projection.release.expect("release").sequence, 8);
    assert!(record.info.active_agent.is_none());
    assert!(record.info.active_agent_base.is_none());
    assert!(record.info.active_agent_pid.is_none());
    assert!(record.info.active_agent_session_id.is_none());
    assert!(record.info.active_agent_session_path.is_none());
}

#[test]
fn invalid_worker_snapshot_does_not_partially_mutate_record() {
    let mut record = identity_record();
    let original = record.clone();
    let mut snapshot = identity_snapshot("new-native-launch");
    snapshot
        .active_identity
        .as_mut()
        .expect("active identity")
        .reference_kind = Some("invalid".to_owned());

    assert_eq!(
        import_worker_identities(&mut record, &snapshot).expect_err("invalid active reference"),
        "active_identity_reference_kind_invalid"
    );
    assert_eq!(record, original);
}

#[test]
fn restart_identity_requires_current_descendant_pid_and_start_identity() {
    let snapshot = identity_snapshot("native-launch");
    let root = crate::procwatch::ProcessFact {
        pid: 50,
        pgid: 50,
        ppid: 1,
        start_identity: crate::procwatch::StartIdentity::new(500),
        comm: "codex".to_owned(),
        cmdline: vec!["codex".to_owned()],
    };
    let descendant = crate::procwatch::ProcessFact {
        pid: 60,
        pgid: 50,
        ppid: 50,
        start_identity: crate::procwatch::StartIdentity::new(600),
        comm: "claude".to_owned(),
        cmdline: vec!["claude".to_owned()],
    };
    validate_worker_identity_process_facts(&snapshot, &root, std::slice::from_ref(&descendant))
        .expect("current descendant identity");

    let reused = crate::procwatch::ProcessFact {
        start_identity: crate::procwatch::StartIdentity::new(601),
        ..descendant
    };
    assert_eq!(
        validate_worker_identity_process_facts(&snapshot, &root, &[reused])
            .expect_err("reused descendant pid"),
        "active_identity_process_invalid"
    );

    let mut released = snapshot;
    let active = released.active_identity.take().expect("active identity");
    released.active_identity_release = Some(ReleasedIdentityClaim {
        provider: active.provider,
        process: active.process,
        sequence: active.sequence + 1,
    });
    validate_worker_identity_process_facts(&released, &root, &[])
        .expect("validated release remains history after its process exits");
}

#[test]
fn identities_outside_the_pty_tree_are_refused_under_every_schema_resolution() {
    let root = crate::procwatch::ProcessFact {
        pid: 50,
        pgid: 50,
        ppid: 1,
        start_identity: crate::procwatch::StartIdentity::new(500),
        comm: "codex".to_owned(),
        cmdline: vec!["codex".to_owned()],
    };
    // The active identity (pid 60) is outside the tree: the root has no
    // descendants. The launch identity is the root itself.
    for schema in [
        Some("identity-subagent-v1"),
        Some("identity-v1"),
        Some("identity-v9"),
        None,
    ] {
        let mut snapshot = identity_snapshot("native-launch");
        snapshot.hook_schema = schema.map(str::to_owned);
        assert_eq!(
            validate_worker_identity_process_facts(&snapshot, &root, &[])
                .expect_err("an active identity outside the PTY tree"),
            "active_identity_process_invalid",
            "{schema:?}"
        );
        let mut launch = identity_snapshot("native-launch");
        launch.hook_schema = schema.map(str::to_owned);
        launch.active_identity = None;
        launch
            .launch_identity
            .as_mut()
            .expect("launch identity")
            .process = ProcessIdentity {
            pid: 61,
            start_identity: 610,
        };
        assert_eq!(
            validate_worker_identity_process_facts(&launch, &root, &[])
                .expect_err("a launch identity outside the PTY tree"),
            "launch_identity_process_invalid",
            "{schema:?}"
        );
    }
}

#[test]
fn attach_snapshot_capability_error_is_not_classified_as_worker_loss() {
    let error = crate::runtime::WorkerError::AttachSnapshotUnsupported {
        selected_version: pohunek_worker_protocol::PREVIOUS_VERSION,
    };

    assert_eq!(
        super::classify_connect_error(&error),
        (RuntimeState::Incompatible, "attach_snapshot_unsupported")
    );
}

/// Frozen schema-4 layout: the next schema bump keeps it readable as N-1
/// by decoding exactly these fields.
const SCHEMA_FOUR_JOURNAL: &str = r#"{
        "schema_version": 4, "session_id": "s-1", "worker_id": "worker-1",
        "executable": "/opt/pohunek/libexec/pohunek/0.1.0/pohunek-sessiond",
        "version": "0.1.0", "generation": "abcd2345", "runtime_id": "runtime-1",
        "protocol_minimum": 5, "protocol_maximum": 6, "worker_pid": 41,
        "worker_start_identity": "410", "boot_identity": "boot-test",
        "child": {"pid": 50}, "cols": 80, "rows": 24, "phase": "live",
        "outcome": null, "subagents": []
    }"#;

/// A schema-4 journal as the protocol-8 worker writes it after a forwarded
/// report: the claim carries the label, the origin and the session
/// annotation, and no reference. `@EXPIRES_AT@` stands for the claim's
/// lease, which the offline reader honours.
const FORWARDED_CLAIM_JOURNAL: &str = r#"{
        "schema_version": 4, "session_id": "s-1", "worker_id": "worker-1",
        "executable": "/opt/pohunek/libexec/pohunek/0.36.0/pohunek-sessiond",
        "version": "0.36.0", "generation": "abcd2345", "runtime_id": "runtime-1",
        "protocol_minimum": 7, "protocol_maximum": 8, "worker_pid": 41,
        "worker_start_identity": "410", "boot_identity": "boot-test",
        "child": {"pid": 50, "process_group": 50, "start_identity": "500"},
        "cols": 80, "rows": 24, "phase": "live", "outcome": null,
        "launch_identity": null, "pending_launch_claims": [],
        "active_identity": {
            "provider": "claude",
            "process": {"pid": 50, "process_group": 50, "start_identity": "500"},
            "sequence": 100, "expires_at": "@EXPIRES_AT@",
            "reference_kind": null, "native_reference": null,
            "agent": "tuned", "origin": "forwarded",
            "reported_session": {"kind": "id", "value": "annotation-1"}
        },
        "active_identity_release": null, "active_identity_revision": 1,
        "native_reference_claim": null, "subagent_revision": 0, "subagents": [],
        "hook_schema": "identity-subagent-v1"
    }"#;

#[test]
fn a_journal_with_a_forwarded_claim_reads_offline_as_a_provider_only_claim() {
    let expires_at = (OffsetDateTime::now_utc() + time::Duration::seconds(30))
        .format(&Rfc3339)
        .expect("format expiry");
    let journal = FORWARDED_CLAIM_JOURNAL.replace("@EXPIRES_AT@", &expires_at);

    let evidence = serde_json::from_str::<super::JournalEvidence>(&journal)
        .expect("the offline reader accepts the added journal fields");
    let snapshot = evidence
        .snapshot()
        .expect("the journal stands for a snapshot");

    let claim = snapshot.active_identity.expect("the active claim");
    assert_eq!(claim.provider, "claude");
    assert_eq!(claim.sequence, 100);
    assert_eq!(
        (
            claim.reference_kind,
            claim.native_reference,
            claim.agent,
            claim.origin,
            claim.reported_session,
        ),
        (None, None, None, None, None),
        "an offline reader sees the provider-only claim a previous release would"
    );
    assert_eq!(snapshot.active_identity_revision, None);
    assert!(snapshot.launch_identity.is_none());
    assert!(snapshot.native_reference.is_none());
}

fn forwarded_snapshot(
    reported_session: Option<(pohunek_worker_protocol::ReportedSessionKind, &str)>,
) -> InspectSnapshot {
    let mut snapshot = identity_snapshot("launch-native");
    let claim = snapshot.active_identity.as_mut().expect("active claim");
    claim.reference_kind = None;
    claim.native_reference = None;
    claim.origin = Some(pohunek_worker_protocol::ClaimOrigin::Forwarded);
    claim.agent = Some("tuned".to_owned());
    claim.reported_session =
        reported_session.map(|(kind, value)| pohunek_worker_protocol::ReportedSession {
            kind,
            value: value.to_owned(),
            transcript_path: None,
        });
    snapshot
}

#[test]
fn a_forwarded_claim_annotates_the_active_session_and_never_the_native_reference() {
    use pohunek_worker_protocol::ReportedSessionKind;

    let schema = pohunek_worker_protocol::hook_schema("identity-subagent-v1");
    let mut record = identity_record();

    let by_id = forwarded_snapshot(Some((ReportedSessionKind::Id, "annotation-1")));
    apply_worker_identities_with(&mut record, &by_id, Ok(schema)).expect("forwarded claim");
    assert_eq!(
        record.info.active_agent_session_id.as_deref(),
        Some("annotation-1")
    );
    assert_eq!(record.info.active_agent_session_path, None);
    assert_eq!(record.info.active_agent.as_deref(), Some("claude"));
    assert_eq!(
        record.active_agent_origin,
        Some(crate::store::ActiveAgentOrigin::Reported)
    );
    assert_eq!(
        record.info.native_session_id.as_deref(),
        Some("launch-native"),
        "the native reference stays the launch identity the snapshot reports"
    );
    assert_eq!(record.info.native_session_path, None);
    assert_ne!(
        record
            .recovery
            .as_ref()
            .and_then(|binding| binding.native_session_id.as_deref()),
        Some("annotation-1"),
        "the annotation never reaches the resume binding"
    );

    let mut with_transcript = forwarded_snapshot(Some((ReportedSessionKind::Id, "annotation-1")));
    with_transcript
        .active_identity
        .as_mut()
        .and_then(|claim| claim.reported_session.as_mut())
        .expect("annotation")
        .transcript_path = Some("/work/session.jsonl".to_owned());
    let mut record = identity_record();
    apply_worker_identities_with(&mut record, &with_transcript, Ok(schema))
        .expect("id and transcript path");
    assert_eq!(
        record.info.active_agent_session_id.as_deref(),
        Some("annotation-1")
    );
    assert_eq!(
        record.info.active_agent_session_path.as_deref(),
        Some("/work/session.jsonl"),
        "an id and its transcript path are both kept"
    );
    assert_eq!(record.info.native_session_path, None);

    let by_path = forwarded_snapshot(Some((ReportedSessionKind::Path, "/work/session.jsonl")));
    let mut record = identity_record();
    apply_worker_identities_with(&mut record, &by_path, Ok(schema)).expect("path annotation");
    assert_eq!(record.info.active_agent_session_id, None);
    assert_eq!(
        record.info.active_agent_session_path.as_deref(),
        Some("/work/session.jsonl")
    );

    let relative = forwarded_snapshot(Some((ReportedSessionKind::Path, "relative/path")));
    let mut record = identity_record();
    apply_worker_identities_with(&mut record, &relative, Ok(schema))
        .expect("a refused annotation is dropped, not fatal");
    assert_eq!(record.info.active_agent_session_path, None);
}

#[test]
fn a_forwarded_claim_that_carries_a_reference_is_refused() {
    let schema = pohunek_worker_protocol::hook_schema("identity-subagent-v1");
    let mut snapshot = forwarded_snapshot(None);
    let claim = snapshot.active_identity.as_mut().expect("active claim");
    claim.reference_kind = Some("id".to_owned());
    claim.native_reference = Some("smuggled".to_owned());

    assert_eq!(
        apply_worker_identities_with(&mut identity_record(), &snapshot, Ok(schema))
            .expect_err("a forwarded claim has no native reference"),
        "active_identity_forwarded_reference_invalid"
    );
}

#[test]
fn frozen_schema_four_layout_decodes_as_the_previous_schema_after_a_bump() {
    use crate::runtime::lifecycle::{schema_in_window, WORKER_JOURNAL_READABLE_SCHEMAS};

    let evidence = serde_json::from_str::<super::JournalEvidence>(SCHEMA_FOUR_JOURNAL)
        .expect("the daemon reads the schema-4 layout");
    assert_eq!(evidence.generation, "abcd2345");
    assert_eq!(evidence.phase, super::JournalPhase::Live);
    assert!(schema_in_window(4, 5, &[4, 5]));
    assert!(!schema_in_window(3, 4, WORKER_JOURNAL_READABLE_SCHEMAS));
    assert!(!schema_in_window(4, 6, &[4, 5, 6]));
}

/// The record of an assigned runtime whose worker instance is
/// `runtime-identity`, holding `assigned-ref`.
fn ended_assigned_record() -> SessionRecord {
    assigned_record("assigned-ref")
}

#[test]
fn an_ended_worker_hands_its_journaled_reference_over_only_when_it_proves_its_binding() {
    let reported = |snapshot: &mut InspectSnapshot, pid: u32| {
        snapshot.native_reference = Some(pohunek_worker_protocol::ReportedNativeReference {
            provider: "codex".to_owned(),
            process: ProcessIdentity {
                pid,
                start_identity: u64::from(pid) * 10,
            },
            sequence: 8,
            reference_kind: "id".to_owned(),
            native_reference: "journaled-ref".to_owned(),
        });
    };
    let held = |record: &SessionRecord| record.info.native_session_id.clone();

    let mut snapshot = switch_snapshot(Some("assigned-ref"), None);
    reported(&mut snapshot, 50);
    let mut record = ended_assigned_record();
    super::import_native_reference(&mut record, &snapshot);
    assert_eq!(held(&record).as_deref(), Some("journaled-ref"));
    assert_eq!(provenance_of(&record), NativeReferenceProvenance::Reported);

    // Another worker instance, a reference of a process that is not the
    // verified launch process, and a missing launch claim prove nothing.
    let mut other_instance = snapshot.clone();
    other_instance.worker_instance_id =
        Some(WorkerInstanceId::new("another-instance").expect("instance id"));
    let mut nested = switch_snapshot(Some("assigned-ref"), None);
    reported(&mut nested, 60);
    let mut unverified = snapshot.clone();
    unverified.launch_identity = None;
    for (name, snapshot) in [
        ("another instance", other_instance),
        ("not the launch process", nested),
        ("no verified launch", unverified),
    ] {
        let mut record = ended_assigned_record();
        super::import_native_reference(&mut record, &snapshot);
        assert_eq!(held(&record).as_deref(), Some("assigned-ref"), "{name}");
    }
    let mut no_instance = ended_assigned_record();
    no_instance.runtime.worker_instance_id = None;
    super::import_native_reference(&mut no_instance, &snapshot);
    assert_eq!(held(&no_instance).as_deref(), Some("assigned-ref"));
}

/// The terminal journal of the assigned runtime's worker, whose launch
/// process reported `journaled-ref` after the launch claim named
/// `assigned-ref`.
fn ended_evidence(record: &SessionRecord) -> super::JournalEvidence {
    super::JournalEvidence {
        schema_version: crate::runtime::lifecycle::WORKER_JOURNAL_SCHEMA_VERSION,
        session_id: record.session_id.clone(),
        worker_id: record.runtime.worker_id.clone().expect("worker id"),
        generation: "abcd2345".to_owned(),
        executable: PathBuf::from("/usr/libexec/pohunek-sessiond"),
        worker_pid: 41,
        worker_start_identity: "410".to_owned(),
        boot_identity: "boot-test".to_owned(),
        worker_spawn_id: None,
        worker_coalitions: None,
        worker_control_group: None,
        worker_manager: None,
        boot_session_id: None,
        worker_instance_id: record.runtime.worker_instance_id.clone(),
        version: Some("0.0.0-test".to_owned()),
        child: Some(super::JournalChild {
            pid: 50,
            start_identity: "500".to_owned(),
        }),
        cols: Some(80),
        rows: Some(24),
        phase: super::JournalPhase::Terminal,
        outcome: Some(super::JournalOutcome {
            exit_code: Some(0),
            signal: None,
            success: true,
            output_forced_closed: false,
        }),
        subagents: Vec::new(),
        hook_schema: None,
        protocol_minimum: None,
        protocol_maximum: None,
        launch_identity: serde_json::from_value(serde_json::json!({
            "provider": "codex", "reference_kind": "id",
            "native_reference": "assigned-ref",
            "process": {"pid": 50, "start_identity": "500"}
        }))
        .expect("launch identity"),
        active_identity: None,
        active_identity_release: None,
        native_reference_claim: serde_json::from_value(serde_json::json!({
            "provider": "codex", "sequence": 8, "reference_kind": "id",
            "native_reference": "journaled-ref",
            "process": {"pid": 50, "start_identity": "500"}
        }))
        .expect("native reference"),
    }
}

#[test]
fn a_terminal_journal_carries_the_journaled_reference_into_its_snapshot() {
    let record = ended_assigned_record();
    let snapshot = ended_evidence(&record)
        .snapshot()
        .expect("a readable journal");
    let reference = snapshot.native_reference.expect("journaled reference");
    assert_eq!(reference.native_reference, "journaled-ref");
    assert_eq!(reference.sequence, 8);
}

#[tokio::test]
async fn a_terminal_journal_import_records_the_journaled_reference() {
    let registry = SessionRegistry::new(SessionRegistryConfig {
        shell_command: crate::session::ShellCommand::new("/bin/sh", ["-c", "sleep 1"]),
        ..SessionRegistryConfig::default()
    });
    let record = ended_assigned_record();
    let id = SessionId(record.session_id.clone());
    assert!(
        registry
            .import_terminal_journal(record.clone(), ended_evidence(&record))
            .await
    );
    let info = registry
        .inspect(&id)
        .await
        .expect("inspect the ended session");
    assert_eq!(info.native_session_id.as_deref(), Some("journaled-ref"));
}

/// The terminal journal of a previous-release worker: it keeps the
/// conversation switch only as its leased active identity claim and
/// journals no separate native reference.
fn legacy_evidence(record: &SessionRecord) -> super::JournalEvidence {
    let mut legacy = ended_evidence(record);
    legacy.native_reference_claim = None;
    legacy.active_identity = Some(
        serde_json::from_value(serde_json::json!({
            "provider": "codex", "sequence": 8, "reference_kind": "id",
            "native_reference": "switched-before-the-stop",
            "expires_at": (OffsetDateTime::now_utc() + time::Duration::seconds(30))
                .format(&Rfc3339)
                .expect("format identity expiry"),
            "process": {"pid": 50, "start_identity": "500"}
        }))
        .expect("active identity"),
    );
    legacy
}

/// A previous-release journal holds the switch as the active claim, so
/// the terminal import keeps it the way the live identity import would.
#[tokio::test]
async fn a_terminal_legacy_journal_keeps_the_switched_conversation() {
    let registry = SessionRegistry::new(SessionRegistryConfig {
        shell_command: crate::session::ShellCommand::new("/bin/sh", ["-c", "sleep 1"]),
        ..SessionRegistryConfig::default()
    });
    let mut record = ended_assigned_record();
    pin_official_codex(&mut record);
    let id = SessionId(record.session_id.clone());
    assert!(
        registry
            .import_terminal_journal(record.clone(), legacy_evidence(&record))
            .await
    );
    let info = registry
        .inspect(&id)
        .await
        .expect("inspect the ended session");
    assert_eq!(
        info.native_session_id.as_deref(),
        Some("switched-before-the-stop")
    );
}

/// The active-claim fallback is as strict as the journaled reference: a
/// foreign process and a sequence older than the accepted report never
/// promote the recovery target, and the same shape with a current
/// sequence does.
#[test]
fn a_terminal_legacy_journal_never_imports_a_claim_that_fails_its_proofs() {
    let schema = Ok(pohunek_worker_protocol::hook_schema("identity-subagent-v1"));
    let claim_at = |pid: u32, sequence: u64| {
        let mut snapshot = legacy_evidence(&ended_assigned_record())
            .snapshot()
            .expect("a readable journal");
        snapshot.active_identity = Some(pohunek_worker_protocol::ActiveIdentityClaim {
            provider: "codex".to_owned(),
            process: ProcessIdentity {
                pid,
                start_identity: u64::from(pid) * 10,
            },
            sequence,
            expires_at: snapshot
                .active_identity
                .as_ref()
                .map(|claim| claim.expires_at.clone())
                .expect("an expiry"),
            reference_kind: Some("id".to_owned()),
            native_reference: Some("switched-before-the-stop".to_owned()),
            agent: None,
            origin: None,
            reported_session: None,
        });
        snapshot
    };

    // A claim of another process than the verified launch never imports.
    let mut foreign = ended_assigned_record();
    super::import_terminal_native_reference(&mut foreign, &claim_at(999, 8), schema);
    assert_eq!(
        foreign.info.native_session_id.as_deref(),
        Some("assigned-ref"),
        "a foreign process claim never promotes the recovery target"
    );

    // A record the launch process already reported at sequence 8 rejects
    // a delayed claim of sequence 3 and adopts sequence 9.
    let mut stale = ended_assigned_record();
    stale.native_identity_ordering = Some(crate::store::NativeIdentityOrdering::accepting(
        None,
        "runtime-identity",
        50,
        500,
        crate::store::ReportTransport::Worker,
        8,
    ));
    super::import_terminal_native_reference(&mut stale, &claim_at(50, 3), schema);
    assert_eq!(
        stale.info.native_session_id.as_deref(),
        Some("assigned-ref"),
        "a delayed claim never replaces the accepted report"
    );
    super::import_terminal_native_reference(&mut stale, &claim_at(50, 9), schema);
    assert_eq!(
        stale.info.native_session_id.as_deref(),
        Some("switched-before-the-stop"),
        "a newer claim of the verified launch process promotes the target"
    );
}

#[test]
fn terminal_journal_identity_mismatch_and_duplicates_fail_closed() {
    let record = identity_record();
    let exact = super::JournalEvidence {
        schema_version: crate::runtime::lifecycle::WORKER_JOURNAL_SCHEMA_VERSION,
        session_id: record.session_id.clone(),
        worker_id: record.runtime.worker_id.clone().expect("worker id"),
        generation: "abcd2345".to_owned(),
        executable: PathBuf::from("/usr/libexec/pohunek-sessiond"),
        worker_pid: 41,
        worker_start_identity: "410".to_owned(),
        boot_identity: "boot-test".to_owned(),
        worker_spawn_id: None,
        worker_coalitions: None,
        worker_control_group: None,
        worker_manager: None,
        boot_session_id: None,
        worker_instance_id: record.runtime.worker_instance_id.clone(),
        version: Some("0.0.0-test".to_owned()),
        child: Some(super::JournalChild {
            pid: 50,
            start_identity: "500".to_owned(),
        }),
        cols: Some(80),
        rows: Some(24),
        phase: super::JournalPhase::Terminal,
        outcome: Some(super::JournalOutcome {
            exit_code: Some(0),
            signal: None,
            success: true,
            output_forced_closed: false,
        }),
        subagents: Vec::new(),
        hook_schema: None,
        protocol_minimum: None,
        protocol_maximum: None,
        launch_identity: None,
        active_identity: None,
        active_identity_release: None,
        native_reference_claim: None,
    };
    let mut mismatch = exact.clone();
    mismatch.worker_id = "different-worker".to_owned();

    assert!(matches!(
        super::classify_terminal_journals(
            &super::WorkerJournalScan {
                evidence: vec![mismatch],
                ..Default::default()
            },
            &record
        ),
        super::TerminalJournalClassification::Conflict
    ));
    assert!(matches!(
        super::classify_terminal_journals(
            &super::WorkerJournalScan {
                evidence: vec![exact.clone(), exact],
                ..Default::default()
            },
            &record
        ),
        super::TerminalJournalClassification::Conflict
    ));
}

#[test]
fn repeated_journal_scans_warn_once_per_unsupported_journal() {
    const SESSIONS: usize = 3;
    const SCANS: usize = 4;
    let logs = crate::runtime::lifecycle::tests::LogCapture::default();
    let _subscriber = logs.install();
    let root = temp_root();
    let state_root = root.join("workers");
    std::fs::create_dir_all(&state_root).expect("create the state root");
    std::fs::set_permissions(&state_root, std::fs::Permissions::from_mode(0o700))
        .expect("secure the state root");
    for index in 0..SESSIONS {
        let session_dir = state_root.join(format!("s-{index}"));
        std::fs::create_dir(&session_dir).expect("create the journal directory");
        std::fs::set_permissions(&session_dir, std::fs::Permissions::from_mode(0o700))
            .expect("secure the journal directory");
        let path = session_dir.join("worker-old.json");
        std::fs::write(&path, br#"{"schema_version":1}"#).expect("write a schema 1 journal");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .expect("secure the journal");
    }

    for _ in 0..SCANS {
        let journals = super::scan_worker_journals(&state_root).expect("scan journals");
        assert_eq!(journals.len(), SESSIONS);
        assert!(journals.values().all(|scan| scan.rejected
            == [(
                "worker-old.json".to_owned(),
                super::JournalReject::UnsupportedSchema(1)
            )]));
    }

    let logged = logs.text();
    let reports = |level: &str| {
        logged
            .lines()
            .filter(|line| {
                line.contains(level) && line.contains("worker journal schema is unsupported")
            })
            .count()
    };
    assert_eq!(reports("WARN"), SESSIONS, "{logged}");
    assert_eq!(reports("DEBUG"), SESSIONS * (SCANS - 1), "{logged}");
}

#[test]
fn journal_scan_marks_malformed_and_identity_mismatched_managed_files_as_conflicts() {
    let root = temp_root();
    let state_root = root.join("workers");
    let session_dir = state_root.join("s-91");
    std::fs::create_dir_all(&session_dir).expect("create journal directory");
    for path in [&state_root, &session_dir] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .expect("secure journal directory");
    }
    let mut journal = JournalRecord::bootstrap(
        "s-91".to_owned(),
        "worker-valid".to_owned(),
        pohunek_session_worker::WorkerOrigin {
            executable: PathBuf::from("/usr/libexec/pohunek-sessiond"),
            version: "0.0.0-test".to_owned(),
            generation: "abcd2345".to_owned(),
        },
        41,
        "410".to_owned(),
        "boot-test".to_owned(),
        (1, 2),
        "2026-09-20T00:00:00Z".to_owned(),
    );
    journal.phase = JournalRuntimePhase::Terminal;
    Journal::new(session_dir.join("worker-valid.json"))
        .write(&journal)
        .expect("write valid journal");
    let valid_bytes =
        std::fs::read(session_dir.join("worker-valid.json")).expect("read valid journal fixture");
    for (name, bytes) in [
        ("worker-valid.json.tmp", valid_bytes.as_slice()),
        ("worker-malformed.json", b"not json".as_slice()),
        ("worker-other.json", valid_bytes.as_slice()),
    ] {
        let path = session_dir.join(name);
        std::fs::write(&path, bytes).expect("write ignored journal fixture");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .expect("secure ignored journal fixture");
    }

    let journals = super::scan_worker_journals(&state_root).expect("scan journals");
    let accepted = journals
        .get("s-91")
        .expect("valid session journal accepted");
    assert_eq!(accepted.evidence.len(), 1);
    assert_eq!(accepted.evidence[0].worker_id, "worker-valid");
    assert!(accepted.conflict);
    assert!(matches!(
        super::classify_terminal_journals(
            &super::WorkerJournalScan {
                evidence: accepted.evidence.clone(),
                conflict: accepted.conflict,
                rejected: accepted.rejected.clone(),
                outdated: accepted.outdated.clone(),
            },
            &identity_record()
        ),
        super::TerminalJournalClassification::Conflict
    ));
}

/// Writes a terminal journal of `worker` for session `session` below `dir`.
fn write_terminal_journal(dir: &Path, session: &str, worker: &str) {
    let mut journal = JournalRecord::bootstrap(
        session.to_owned(),
        worker.to_owned(),
        pohunek_session_worker::WorkerOrigin {
            executable: PathBuf::from("/usr/libexec/pohunek-sessiond"),
            version: "0.0.0-test".to_owned(),
            generation: "abcd2345".to_owned(),
        },
        41,
        "410".to_owned(),
        "boot-test".to_owned(),
        (1, 2),
        "2026-09-20T00:00:00Z".to_owned(),
    );
    journal.phase = JournalRuntimePhase::Terminal;
    Journal::new(dir.join(format!("{worker}.json")))
        .write(&journal)
        .expect("write the journal");
}

/// One session directory of the equivalence table.
fn journal_session_dir(state_root: &Path, name: &str) -> PathBuf {
    let dir = state_root.join(name);
    std::fs::create_dir_all(&dir).expect("create the session directory");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
        .expect("secure the session directory");
    dir
}

#[test]
fn a_session_scan_equals_its_entry_of_the_full_scan_and_opens_no_other_session() {
    let root = temp_root();
    let state_root = root.join("workers");
    std::fs::create_dir_all(&state_root).expect("create the journal root");
    std::fs::set_permissions(&state_root, std::fs::Permissions::from_mode(0o700))
        .expect("secure the journal root");
    write_terminal_journal(
        &journal_session_dir(&state_root, "s-91"),
        "s-91",
        "worker-a",
    );
    std::fs::write(
        journal_session_dir(&state_root, "s-92").join("worker-malformed.json"),
        b"not json",
    )
    .expect("write the malformed journal");
    journal_session_dir(&state_root, "s-93");
    let loose = journal_session_dir(&state_root, "s-94");
    std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o755))
        .expect("loosen the session directory");
    std::os::unix::fs::symlink(root.join("elsewhere"), state_root.join("s-95"))
        .expect("link a session directory");

    let full = super::scan_worker_journals(&state_root).expect("full scan");
    for session in [
        "s-91",
        "s-92",
        "s-93",
        "s-94",
        "s-95",
        "s-96",
        "not a session id",
    ] {
        let before = super::OPENED_SESSION_DIRECTORIES.with(std::cell::Cell::get);
        let scoped = super::scan_session_journals(&state_root, session).expect("session scan");
        let opened = super::OPENED_SESSION_DIRECTORIES.with(std::cell::Cell::get) - before;
        let expected = full.get(session).cloned().unwrap_or_default();
        assert_eq!(format!("{scoped:?}"), format!("{expected:?}"), "{session}");
        let expected_opened = u64::from(session != "not a session id");
        assert_eq!(
            opened, expected_opened,
            "{session} opened {opened} directories"
        );
    }
    assert!(full["s-91"].evidence.len() == 1 && !full["s-91"].conflict);
    assert!(full["s-92"].conflict);
    assert!(!full.contains_key("s-93"));
    let mut keys: Vec<_> = full.keys().collect();
    keys.sort();
    // The loose directory and the link are conflicts; the empty one is absent.
    assert_eq!(keys, ["s-91", "s-92", "s-94", "s-95"], "{keys:?}");
}

#[test]
fn a_session_scan_fails_like_the_full_scan_on_an_unsafe_root_and_is_empty_without_one() {
    let root = temp_root();
    let state_root = root.join("workers");
    let absent = super::scan_session_journals(&state_root, "s-1").expect("no root");
    assert!(!absent.conflict && absent.evidence.is_empty());
    assert!(super::scan_worker_journals(&state_root)
        .expect("no root")
        .is_empty());
    std::fs::create_dir_all(&state_root).expect("create the journal root");
    std::fs::set_permissions(&state_root, std::fs::Permissions::from_mode(0o755))
        .expect("loosen the journal root");
    super::scan_worker_journals(&state_root).unwrap_err();
    super::scan_session_journals(&state_root, "s-1").unwrap_err();
}

#[test]
fn same_provider_nested_identity_keeps_launch_reference_immutable() {
    for (provider, agent_base, kind, launch_reference, nested_reference) in [
        (
            "codex",
            RuntimeRef::codex(),
            SessionRefKind::Id,
            "codex-launch",
            "codex-nested",
        ),
        (
            "claude",
            RuntimeRef::claude(),
            SessionRefKind::Path,
            "/work/claude-launch.jsonl",
            "/work/claude-nested.jsonl",
        ),
        (
            "hermes",
            RuntimeRef::hermes(),
            SessionRefKind::Id,
            "hermes-launch",
            "hermes-nested",
        ),
    ] {
        let mut record = identity_record();
        record.info.agent = provider.to_owned();
        record.info.agent_base = agent_base.clone();
        let binding = record.recovery.as_mut().expect("recovery");
        binding.agent = provider.to_owned();
        binding.agent_base = agent_base;
        binding.native_launch = Some(test_native_launch(kind));
        let mut snapshot = identity_snapshot(launch_reference);
        snapshot.launch_identity.as_mut().expect("launch").provider = provider.to_owned();
        snapshot
            .launch_identity
            .as_mut()
            .expect("launch")
            .reference_kind = match kind {
            SessionRefKind::Id => "id".to_owned(),
            SessionRefKind::Path => "path".to_owned(),
        };
        let active = snapshot.active_identity.as_mut().expect("active");
        active.provider = provider.to_owned();
        active.reference_kind = Some(match kind {
            SessionRefKind::Id => "id".to_owned(),
            SessionRefKind::Path => "path".to_owned(),
        });
        active.native_reference = Some(nested_reference.to_owned());

        import_worker_identities(&mut record, &snapshot).expect("import same-provider nesting");

        match kind {
            SessionRefKind::Id => {
                assert_eq!(
                    record.info.native_session_id.as_deref(),
                    Some(launch_reference)
                );
                assert_eq!(
                    record.info.active_agent_session_id.as_deref(),
                    Some(nested_reference)
                );
            }
            SessionRefKind::Path => {
                assert_eq!(
                    record.info.native_session_path.as_deref(),
                    Some(launch_reference)
                );
                assert_eq!(
                    record.info.active_agent_session_path.as_deref(),
                    Some(nested_reference)
                );
            }
        }
    }
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "startup retry test owns one complete worker adoption lifecycle fixture"
)]
async fn startup_retries_transient_identity_validation_after_adopting_worker() {
    let root = temp_root();
    let runtime_root = root.join("runtime/workers");
    let session_id = "s-209";
    let worker_id = "worker-startup-identity-retry";
    let (controller, worker_instance_id, child_pid, server_task, reporter) =
        spawn_initialized_worker_with_reporter(&root, &runtime_root, session_id, worker_id).await;
    let child = controller
        .inspect()
        .await
        .expect("inspect initialized worker")
        .child_process
        .expect("worker child identity");
    let expires_at = (OffsetDateTime::now_utc() + time::Duration::seconds(30))
        .format(&Rfc3339)
        .expect("format identity expiry");
    assert!(
        send_identity_hook_from(
            &reporter,
            serde_json::json!({
                "type": "identity_report",
                "runtime_id": worker_instance_id.as_str(),
                "provider": "codex",
                "pid": child.pid,
                "start_identity": child.start_identity,
                "sequence": 1,
                "expires_at": expires_at,
                "reference_kind": null,
                "native_reference": null
            }),
        )
        .await,
        "worker accepts a report from inside the managed PTY"
    );
    assert!(
        controller
            .inspect()
            .await
            .expect("inspect reported identity")
            .active_identity
            .is_some(),
        "worker retains the active identity for startup reconciliation"
    );

    let mut record = identity_record();
    record.session_id = session_id.to_owned();
    record.info.id = SessionId(session_id.to_owned());
    record.info.agent = "shell".to_owned();
    record.info.agent_base = RuntimeRef::shell();
    record.info.cwd = root.clone();
    record.info.pid = child_pid;
    let info_runtime = record.info.runtime.as_mut().expect("runtime info");
    info_runtime.worker_id = Some(worker_id.to_owned());
    info_runtime.worker_instance_id = Some(worker_instance_id.to_string());
    record.runtime.worker_id = Some(worker_id.to_owned());
    record.runtime.worker_instance_id = Some(worker_instance_id.to_string());
    let recovery = record.recovery.as_mut().expect("recovery binding");
    recovery.session_id = session_id.to_owned();
    recovery.agent = "shell".to_owned();
    recovery.agent_base = RuntimeRef::shell();
    recovery.cwd = root.clone();
    recovery.program = "/bin/sh".to_owned();
    recovery.args = vec!["-c".to_owned(), "sleep 30".to_owned()];
    let store_path = root.join("data/metadata.jsonl");
    bind_test_generation(&mut record);
    Store::new(store_path.clone())
        .record_session(&record)
        .expect("persist logical record");
    drop(controller);
    tokio::time::sleep(Duration::from_millis(50)).await;

    let inspector = Arc::new(RetryInspector::default());
    inspector.fail_descendants(true);
    let registry_inspector: Arc<dyn ProcessInspector> = Arc::<RetryInspector>::clone(&inspector);
    let replacement = SessionRegistry::new_with_inspector(
        SessionRegistryConfig {
            shell_command: hermetic_shell(),
            store_path: Some(store_path),
            worker_runtime_root: Some(runtime_root),
            worker_state_root: Some(root.join("state/workers")),
            worker_connect_deadline: Duration::from_millis(300),
            procwatch_poll: Duration::from_secs(60),
            ..SessionRegistryConfig::default()
        },
        registry_inspector,
    );

    Box::pin(replacement.reconcile_workers())
        .await
        .expect("adopt worker with deferred identity validation");
    let adopted = replacement
        .inspect(&SessionId(session_id.to_owned()))
        .await
        .expect("worker remains available during identity retry");
    assert_eq!(
        adopted.runtime.expect("runtime").state,
        RuntimeState::Live,
        "transient optional identity validation must not quarantine a live worker"
    );
    assert!(adopted.active_agent.is_none());
    replacement
        .inner
        .sessions
        .lock()
        .await
        .get(&SessionId(session_id.to_owned()))
        .expect("adopted session entry")
        .procwatch_cancel
        .cancel();

    inspector.fail_descendants(false);
    let deadline = tokio::time::Instant::now() + HANG_GUARD;
    loop {
        let retried = replacement
            .inspect(&SessionId(session_id.to_owned()))
            .await
            .expect("inspect retried identity");
        if retried.active_agent.as_deref() == Some("codex") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "startup watcher did not retry the deferred identity after {} validation calls",
            inspector.descendant_calls()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    replacement
        .stop(&SessionId(session_id.to_owned()))
        .await
        .expect("stop adopted worker");
    server_task.abort();
}

/// The worker binds a hook report to the process it names.
///
/// A report is accepted from the subject itself and from a process it
/// spawned — the shapes the pinned Hermes plugin and the Codex/Claude child
/// hooks actually have — and rejected from a same-session sibling or from a
/// process outside the managed PTY entirely. The `POHUNEK_*` environment the
/// worker injects into the PTY root makes the sibling case reachable by any
/// command the operator runs in that terminal, which is why it is covered
/// here and not only in theory.
#[tokio::test]
async fn identity_reports_are_bound_to_the_process_they_name() {
    let root = temp_root();
    let runtime_root = root.join("runtime/workers");
    let session_id = "s-211";
    let worker_id = "worker-identity-subject-binding";
    let (controller, worker_instance_id, _child_pid, server_task, reporters) =
        spawn_initialized_worker_with_reporters(
            &root,
            &runtime_root,
            session_id,
            worker_id,
            &["first", "second"],
        )
        .await;
    let socket = controller.socket_path().to_path_buf();
    let child = controller
        .inspect()
        .await
        .expect("inspect initialized worker")
        .child_process
        .expect("worker child identity");
    let first = reporters[0].clone();
    let second = reporters[1].clone();
    let second_pid = wait_for_pid_file(&second.pid_path).await;
    let second_start = process_start_identity(second_pid);

    let report = |pid: u32, start_identity: u64, sequence: u64| {
        let expires_at = (OffsetDateTime::now_utc() + time::Duration::seconds(30))
            .format(&Rfc3339)
            .expect("format identity expiry");
        serde_json::json!({
            "type": "identity_report",
            "runtime_id": worker_instance_id.as_str(),
            "provider": "claude",
            "pid": pid,
            "start_identity": start_identity,
            "sequence": sequence,
            "expires_at": expires_at,
            "reference_kind": "id",
            "native_reference": "subject-binding"
        })
    };

    assert!(
        !send_identity_hook(&socket, report(child.pid, child.start_identity, 1)).await,
        "a process outside the managed PTY cannot report an identity in it"
    );
    assert!(
        !send_identity_hook_from(&first, report(second_pid, second_start, 2)).await,
        "a same-session sibling cannot report another process's identity"
    );
    assert!(
        send_identity_hook_from(&second, report(second_pid, second_start, 3)).await,
        "a process may report its own identity"
    );
    assert!(
        send_identity_hook_from(&first, report(child.pid, child.start_identity, 4)).await,
        "a child hook may report the agent that spawned it"
    );

    assert_eq!(
        controller
            .inspect()
            .await
            .expect("inspect reported identity")
            .active_identity
            .map(|identity| identity.process.pid),
        Some(child.pid),
        "only the accepted reports may reach the journal"
    );

    drop(controller);
    server_task.abort();
}

// Linux keeps the session's terminal usable for descendants after the
// session leader exits; XNU revokes it (`proc_exit`), so this drain
// behavior exists only on Linux. The worker's Darwin counterpart is
// `root_exit_revokes_the_terminal_and_stop_still_ends_the_group`.
#[cfg(target_os = "linux")]
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "draining restart test owns the worker, durable identity, and output barriers"
)]
async fn replacement_registry_adopts_native_identity_while_worker_drains_pty() {
    let root = temp_root();
    let runtime_root = root.join("runtime/workers");
    let session_id = "s-210";
    let worker_id = "worker-draining-restart";
    let root_release = root.join("root-release");
    let root_exited = root.join("root-exited");
    let descendant_release = root.join("descendant-release");
    let _release_files = ReleaseFiles(vec![root_release.clone(), descendant_release.clone()]);
    let (script, mut reporters) = identity_reporters(&root, &["agent"]);
    let reporter = reporters.pop().expect("one reporter");
    let command = format!(
            concat!(
                "trap '' HUP; root_pid=$$; {} (",
                "while [ \"$(sed -n 's/^.*) \\([^ ]\\).*/\\1/p' \"/proc/$root_pid/stat\" 2>/dev/null)\" != Z ]; do sleep 0.01; done; ",
                "printf exited > '{}'; ",
                "while [ ! -e '{}' ]; do sleep 0.01; done; ",
                "printf 'late-restart-output\\n') & ",
                "while [ ! -e '{}' ]; do sleep 0.01; done"
            ),
            reporter.launch(&script),
            root_exited.display(),
            descendant_release.display(),
            root_release.display(),
        );
    let (controller, worker_instance_id, child_pid, server_task) =
        spawn_initialized_worker_with_command(&root, &runtime_root, session_id, worker_id, command)
            .await;
    wait_for_directory(&reporter.inbox).await;
    let child = controller
        .inspect()
        .await
        .expect("inspect initialized worker")
        .child_process
        .expect("worker child identity");
    let expires_at = (OffsetDateTime::now_utc() + time::Duration::seconds(30))
        .format(&Rfc3339)
        .expect("format identity expiry");
    assert!(
        send_identity_hook_from(
            &reporter,
            serde_json::json!({
                "type": "identity_report",
                "runtime_id": worker_instance_id.as_str(),
                "provider": "codex",
                "pid": child.pid,
                "start_identity": child.start_identity,
                "sequence": 1,
                "expires_at": expires_at,
                "reference_kind": "id",
                "native_reference": "native-before-drain"
            }),
        )
        .await,
        "worker accepts the durable native identity fixture from inside the PTY"
    );

    let mut record = identity_record();
    record.session_id = session_id.to_owned();
    record.info.id = SessionId(session_id.to_owned());
    record.info.agent = "shell".to_owned();
    record.info.agent_base = RuntimeRef::shell();
    record.info.cwd = root.clone();
    record.info.pid = child_pid;
    record.info.active_agent = Some("codex".to_owned());
    record.info.active_agent_base = Some(RuntimeRef::codex());
    record.info.active_agent_pid = Some(child_pid);
    record.info.active_agent_session_id = Some("native-before-drain".to_owned());
    record.info.native_session_id = Some("native-before-drain".to_owned());
    let info_runtime = record.info.runtime.as_mut().expect("runtime info");
    info_runtime.worker_id = Some(worker_id.to_owned());
    info_runtime.worker_instance_id = Some(worker_instance_id.to_string());
    record.runtime.worker_id = Some(worker_id.to_owned());
    record.runtime.worker_instance_id = Some(worker_instance_id.to_string());
    record.native_identity_ordering = Some(NativeIdentityOrdering {
        worker_instance_id: worker_instance_id.to_string(),
        pid: child.pid,
        pid_start_identity: child.start_identity,
        sequence: Some(1),
        worker_sequence: None,
    });
    let recovery = record.recovery.as_mut().expect("recovery binding");
    recovery.session_id = session_id.to_owned();
    recovery.agent = "shell".to_owned();
    recovery.agent_base = RuntimeRef::shell();
    recovery.cwd = root.clone();
    recovery.program = "/bin/sh".to_owned();
    recovery.args = vec!["-c".to_owned(), "draining fixture".to_owned()];
    recovery.native_session_id = Some("native-before-drain".to_owned());
    let store_path = root.join("data/metadata.jsonl");
    bind_test_generation(&mut record);
    Store::new(store_path.clone())
        .record_session(&record)
        .expect("persist draining logical record");

    std::fs::write(&root_release, b"release").expect("release root process");
    wait_until("identity-safe root exit", || async {
        root_exited.exists().then_some(())
    })
    .await;
    drop(controller);

    let replacement = SessionRegistry::new(SessionRegistryConfig {
        shell_command: hermetic_shell(),
        store_path: Some(store_path),
        worker_runtime_root: Some(runtime_root),
        worker_state_root: Some(root.join("state/workers")),
        procwatch_poll: Duration::from_secs(60),
        ..SessionRegistryConfig::default()
    });
    Box::pin(replacement.reconcile_workers())
        .await
        .expect("adopt worker while PTY drains");
    let adopted = replacement
        .inspect(&SessionId(session_id.to_owned()))
        .await
        .expect("draining worker remains public");
    assert_eq!(adopted.state, SessionState::Running);
    assert!(
        adopted.active_agent.is_none(),
        "a dead root cannot retain an active process claim"
    );
    assert_eq!(
        adopted.native_session_id.as_deref(),
        Some("native-before-drain"),
        "restart must preserve immutable durable native recovery metadata"
    );

    let output_params = protocol::SessionOutputParams::new(
        SessionId(session_id.to_owned()),
        Some(
            protocol::SessionRuntimeIdentity::new(
                worker_instance_id.as_str(),
                protocol::RuntimeGeneration::new(1),
            )
            .expect("runtime identity"),
        ),
        Some(protocol::OutputOffset::new(0)),
        4_096,
        Some(1_000),
    )
    .expect("output params");
    let output = replacement.output(&output_params);
    tokio::pin!(output);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut output)
            .await
            .is_err(),
        "output wait must be registered before descendant release"
    );
    std::fs::write(&descendant_release, b"release").expect("release descendant");
    let page = pohunek_test_support::wait::guard("the late output page", &mut output)
        .await
        .expect("late output page");
    let decoded = base64::prelude::BASE64_STANDARD
        .decode(page.data_base64())
        .expect("valid output base64");
    assert!(decoded
        .windows(19)
        .any(|window| window == b"late-restart-output"));

    wait_until("terminal worker state after PTY EOF", || async {
        let state = replacement
            .inspect(&SessionId(session_id.to_owned()))
            .await
            .expect("inspect completed draining runtime")
            .state;
        (state != SessionState::Running).then_some(())
    })
    .await;

    server_task.abort();
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "restart continuity test keeps original and replacement registry assertions together"
)]
async fn replacement_registry_preserves_native_recovery_binding() {
    let root = temp_root();
    // The Claude recovery binding this fixture resumes clears the transcript
    // preflight against a fixture config home: it declares it through the
    // registry's launch environment, which its relaunch reads.
    let claude_home = root.join("claude-home");
    let fixture_project = claude_home.join("projects/fixture");
    std::fs::create_dir_all(&fixture_project).expect("create fixture Claude config home");
    std::fs::write(fixture_project.join("native-restart-test.jsonl"), "{}\n")
        .expect("write fixture Claude transcript");
    let runtime_root = root.join("runtime/workers");
    let session_id = "s-91";
    let worker_id = "worker-restart-test";
    let socket = runtime_root
        .join(session_id)
        .join(pohunek_paths::WORKER_SOCKET_NAME);
    let journal = root.join("state/workers/s-91/worker-restart-test.json");
    let mut worker_config = WorkerConfig::new();
    worker_config.initialize_deadline = Duration::from_secs(5);
    worker_config.terminal_retention = Duration::from_secs(1);
    let server = Server::bind(ServerArgs {
        session_id: session_id.to_owned(),
        worker_id: worker_id.to_owned(),
        generation: "abcd2345".to_owned(),
        socket_path: socket.clone(),
        journal_path: journal,
        daemon_socket_path: root.join("runtime/daemon.sock"),
        hook_trace_path: root.join(pohunek_logging::config::HOOK_TRACE_FILE_NAME),
        config: worker_config,
    })
    .await
    .expect("bind worker");
    std::fs::set_permissions(&runtime_root, std::fs::Permissions::from_mode(0o700))
        .expect("private worker runtime root");
    let server_task = tokio::spawn(server.serve());

    let first_controller = crate::runtime::Worker::connect(&socket, session_id, "daemon-old")
        .await
        .expect("first controller");
    let wire_worker_id = first_controller.worker_id().await;
    let wire_session_id = WorkerSessionId::new(session_id).expect("session id");
    // The nested agents report their own identity, exactly as a real nested
    // agent's in-process hook would, so each one is its own reporter rather
    // than a `sleep` that could never have spoken for itself.
    let (reporter_script, reporters) = identity_reporters(&root, &["released", "reassert"]);
    let released = reporters[0].clone();
    let reassert = reporters[1].clone();
    let nested_command = format!(
        "{} {} printf ready; while :; do sleep 1; done",
        released.launch(&reporter_script),
        reassert.launch(&reporter_script),
    );
    let released_pid_path = released.pid_path.clone();
    let reassert_pid_path = reassert.pid_path.clone();
    let worker_instance_id = first_controller
        .initialize(Initialize {
            session_id: wire_session_id,
            daemon_instance_id: Some(
                pohunek_worker_protocol::DaemonId::new("daemon-restart-test").expect("daemon id"),
            ),
            transaction_id: TransactionId::new("create-restart-test").expect("transaction id"),
            expected_worker_id: wire_worker_id.clone(),
            launch: LaunchIdentity {
                agent: "claude".to_owned(),
                agent_base: "claude".to_owned(),
                reference_kind: Some("id".to_owned()),
            },
            executable: PathBuf::from("/bin/sh"),
            arguments: vec!["-c".to_owned(), nested_command.clone()],
            cwd: root.clone(),
            dimensions: Dimensions::new(80, 24).expect("dimensions"),
            environment: SecretEnv::new(BTreeMap::new()).expect("environment"),
            base_environment: crate::runtime::environment::base_environment(
                pohunek_worker_protocol::DEFAULT_ENVIRONMENT_ALLOWLIST,
                &crate::test_support::thread_environment_source(),
            )
            .expect("base environment"),
            limits: InitializeLimits::new(1_000_000, 100_000, 128, 60_000).expect("limits"),
            stop_policy: StopPolicy::new(100).expect("stop policy"),
            input_policy: InputPolicy::new(100).expect("input policy"),
            hook_protocol_version: Version::new(1).expect("version"),
            public_protocol_version: protocol::PROTOCOL_VERSION.get(),
            hook_schema: Some("identity-subagent-v1".to_owned()),
            answers_program_status_probe: false,
            probe_foreground_programs: Vec::new(),
            placement_check_interval_ms: None,
            placement_owned_helpers: Vec::new(),
            handshake_file: None,
        })
        .await
        .expect("initialize worker");
    let before = first_controller.inspect().await.expect("inspect before");
    let child = before.child_process.expect("child identity");
    let child_pid = child.pid;
    let released_pid = wait_for_pid_file(&released_pid_path).await;
    let released_start = process_start_identity(released_pid);
    let reassert_pid = wait_for_pid_file(&reassert_pid_path).await;
    let reassert_start = process_start_identity(reassert_pid);
    let claim_expiry = (OffsetDateTime::now_utc() + time::Duration::seconds(30))
        .format(&Rfc3339)
        .expect("format private claim expiry");
    assert!(
        send_identity_hook_from(
            &released,
            serde_json::json!({
                "type": "identity_report",
                "runtime_id": worker_instance_id.as_str(),
                "provider": "claude",
                "pid": released_pid,
                "start_identity": released_start,
                "sequence": 7,
                "expires_at": claim_expiry,
                "reference_kind": "id",
                "native_reference": "nested-before-release"
            }),
        )
        .await
    );
    assert!(
        send_identity_hook_from(
            &released,
            serde_json::json!({
                "type": "identity_release",
                "runtime_id": worker_instance_id.as_str(),
                "provider": "claude",
                "pid": released_pid,
                "start_identity": released_start,
                "sequence": 8
            }),
        )
        .await
    );
    assert!(pohunek_test_support::process_env::command("kill")
        .args(["-KILL", &released_pid.to_string()])
        .status()
        .expect("kill released child")
        .success());

    let created_at = "2026-07-23T00:00:00Z".to_owned();
    let info = SessionInfo {
        blocked_kind: None,
        agent_error: None,
        activity_epoch: None,
        activity_revision: None,
        spawned_by: None,
        attention_isolated_by: None,
        initial_input: None,
        id: SessionId(session_id.to_owned()),
        external: Some(false),
        name: Some("restart continuity".to_owned()),
        agent: "claude".to_owned(),
        agent_base: RuntimeRef::claude(),
        agent_display_name: None,
        cwd: root.clone(),
        cwd_source: Some(CwdSource::Launch),
        pid: child_pid,
        runtime: Some(SessionRuntime {
            state: RuntimeState::Live,
            runtime_generation: protocol::RuntimeGeneration::new(1),
            worker_id: Some(worker_id.to_owned()),
            worker_instance_id: Some(worker_instance_id.to_string()),
            started_at: Some(created_at.clone()),
            last_connected_at: Some(created_at.clone()),
            loss_reason: None,
            exit: None,
            loss_cause: None,
            generation_recorded: None,
        }),
        cols: 80,
        rows: 24,
        state: SessionState::Running,
        state_source: StateSource::Process,
        activity: None,
        subagents: Vec::new(),
        background: None,
        active_agent: Some("claude".to_owned()),
        active_agent_base: Some(RuntimeRef::claude()),
        active_agent_pid: Some(released_pid),
        active_agent_session_id: Some("nested-before-release".to_owned()),
        active_agent_session_path: None,
        native_session_id: None,
        native_session_path: None,
        native_last_activity_at: None,
        project_id: None,
        project_label: None,
        is_linked_worktree: None,
        repo: None,
        branch: None,
        worktree_path: None,
        warnings: Vec::new(),
        capability_refusals: None,
        children: None,
        placement: None,
        output_force_closed: false,
        metadata: BTreeMap::new(),
        created_at: created_at.clone(),
        updated_at: created_at,
        ended_at: None,
        exit_code: None,
        capabilities: protocol::SessionCapabilities {
            resume: true,
            fork: false,
            ..Default::default()
        },
        agent_options: std::collections::BTreeMap::new(),
        skip_repo_hooks: false,
        attach_ownership: None,
    };
    let store_path = root.join("data/metadata.jsonl");
    let store = Store::new(store_path.clone());
    let stale_recovery = ResumeBinding {
        spawned_by: None,
        session_id: session_id.to_owned(),
        name: Some("restart continuity".to_owned()),
        agent: "claude".to_owned(),
        agent_base: RuntimeRef::claude(),
        cwd: root.clone(),
        cols: 80,
        rows: 24,
        native_session_id: None,
        native_session_path: None,
        project_id: None,
        is_linked_worktree: None,
        metadata: BTreeMap::new(),
        program: "/bin/sh".to_owned(),
        args: vec!["-c".to_owned(), "printf ready; sleep 30".to_owned()],
        input_rules: StoredInputRules::from(InputRules::unrestricted(false, Duration::ZERO)),
        native_launch: Some(test_native_launch(SessionRefKind::Id)),
        launch_binding: crate::agent::host::fixture::official_launch_pin(
            protocol::RuntimeId::CLAUDE,
        ),
        native_reference_provenance: crate::agent::NativeReferenceProvenance::default(),
        profile_revision: None,
        native_launch_unresolved: false,
        launch_checkout: None,
        context_pin: None,
        agent_options: std::collections::BTreeMap::new(),
        skip_repo_hooks: false,
    };
    store
        .record_session(&SessionRecord {
            create_request: None,
            launch_rights: None,
            worker_process: None,
            schema_version: 1,
            session_id: session_id.to_owned(),
            desired_state: DesiredState::Running,
            transaction: Some(crate::store::SessionTransaction {
                id: "create-restart-test".to_owned(),
                kind: crate::store::TransactionKind::Create,
                phase: "preparing".to_owned(),
                previous_worker_id: None,
                previous_worker_instance_id: None,
                daemon_instance_id: None,
            }),
            active_agent_origin: None,
            native_identity_ordering: Some(NativeIdentityOrdering {
                worker_instance_id: worker_instance_id.to_string(),
                pid: child.pid,
                pid_start_identity: child.start_identity,
                sequence: Some(100),
                worker_sequence: None,
            }),
            info: SessionInfo {
                pid: 0,
                state: SessionState::Starting,
                runtime: Some(SessionRuntime {
                    state: RuntimeState::Starting,
                    runtime_generation: protocol::RuntimeGeneration::new(1),
                    worker_id: None,
                    worker_instance_id: None,
                    started_at: None,
                    last_connected_at: None,
                    loss_reason: None,
                    exit: None,
                    loss_cause: None,
                    generation_recorded: None,
                }),
                ..info
            },
            recovery: Some(stale_recovery.clone()),
            runtime: RuntimeRecord {
                state: RuntimeState::Starting,
                worker_id: None,
                worker_instance_id: None,
                service_id: Some(format!("{session_id}.{TEST_GENERATION}")),
                generation: Some(TEST_GENERATION.to_owned()),
                executable: Some(PathBuf::from(TEST_WORKER_EXECUTABLE)),
                reason: None,
            },
        })
        .expect("persist logical record");
    let mut reported_recovery = stale_recovery;
    reported_recovery.native_session_id = Some("native-restart-test".to_owned());
    store
        .record_resume(&reported_recovery)
        .expect("persist native recovery binding");
    drop(first_controller);
    tokio::time::sleep(Duration::from_millis(50)).await;

    let replacement = replacement_registry_with_claude_fixture(
        SessionRegistryConfig {
            shell_command: hermetic_shell(),
            store_path: Some(store_path),
            worker_runtime_root: Some(runtime_root),
            worker_state_root: Some(root.join("state/workers")),
            ..SessionRegistryConfig::default()
        },
        &claude_home,
    );
    Box::pin(replacement.reconcile_workers())
        .await
        .expect("reconcile replacement daemon");
    let adopted = replacement
        .inspect(&SessionId(session_id.to_owned()))
        .await
        .expect("inspect adopted session");
    assert_eq!(adopted.pid, child_pid);
    assert!(
        adopted.active_agent.is_none(),
        "restart must apply a durable release after the released process exits"
    );
    assert_eq!(
        adopted
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.worker_instance_id.as_deref()),
        Some(worker_instance_id.as_str())
    );
    assert_eq!(
        adopted.native_session_id.as_deref(),
        Some("native-restart-test"),
        "replacement daemon must merge the latest persisted native binding"
    );
    let reassert_expiry = (OffsetDateTime::now_utc() + time::Duration::seconds(30))
        .format(&Rfc3339)
        .expect("format reassert expiry");
    let reassert_request = |sequence: u64| {
        serde_json::json!({
            "type": "identity_report",
            "runtime_id": worker_instance_id.as_str(),
            "provider": "claude",
            "pid": reassert_pid,
            "start_identity": reassert_start,
            "sequence": sequence,
            "expires_at": reassert_expiry,
            "reference_kind": "id",
            "native_reference": "nested-after-restart"
        })
    };
    // The worker orders identity reports per process, so the released
    // process's sequence never orders another process's report, and the
    // worker's own order of a process outlives the daemon replacement.
    assert!(
        send_identity_hook_from(&reassert, reassert_request(8)).await,
        "another process's release must not make a report stale after restart"
    );
    assert!(
        !send_identity_hook_from(&reassert, reassert_request(8)).await,
        "a report not newer than the process's own must be rejected after restart"
    );
    assert!(
        send_identity_hook_from(&reassert, reassert_request(9)).await,
        "higher sequence may reassert after restart"
    );
    let stale_native_report = SessionReportNativeIdParams::new(
        SessionId(session_id.to_owned()),
        worker_instance_id.as_str(),
        "claude",
        child.pid,
        ProcessStartIdentity::new(child.start_identity),
        ReportSequence::new(99),
        (OffsetDateTime::now_utc() + time::Duration::seconds(30))
            .format(&Rfc3339)
            .expect("format claim expiry"),
        "native-stale-after-restart",
        None,
    )
    .expect("valid stale native report");
    assert!(
        !replacement
            .report_as_root(stale_native_report)
            .await
            .recorded,
        "replacement daemon must reject a sequence below the persisted ordering tombstone"
    );
    assert_eq!(
        replacement
            .inspect(&SessionId(session_id.to_owned()))
            .await
            .expect("inspect after stale report")
            .native_session_id
            .as_deref(),
        Some("native-restart-test")
    );
    let committed = Store::new(root.join("data/metadata.jsonl"))
        .load_sessions()
        .expect("load committed record")
        .into_iter()
        .find(|record| record.session_id == session_id)
        .expect("committed logical record");
    assert_eq!(committed.transaction, None);
    assert_eq!(committed.runtime.state, RuntimeState::Live);
    assert_eq!(
        committed
            .recovery
            .as_ref()
            .and_then(|binding| binding.native_session_id.as_deref()),
        Some("native-restart-test"),
        "reconciliation must commit the merged native binding"
    );
    let self_attach = replacement
        .attach(&protocol::SessionAttachParams {
            session_id: SessionId(session_id.to_owned()),
            initial_dimensions: None,
            origin_session_id: Some(SessionId(session_id.to_owned())),
            origin_daemon_id: Some("daemon-old".to_owned()),
            origin_worker_id: Some(worker_id.to_owned()),
            ownership: None,
            client_label: None,
            stream_format: None,
            resume: None,
        })
        .await
        .expect_err("stable worker origin must reject self-attach after daemon replacement");
    assert_eq!(self_attach.code, "attach_self_feedback");
    replacement
        .attach(&protocol::SessionAttachParams {
            session_id: SessionId(session_id.to_owned()),
            initial_dimensions: None,
            origin_session_id: Some(SessionId(session_id.to_owned())),
            origin_daemon_id: Some("daemon-old".to_owned()),
            origin_worker_id: Some("different-worker".to_owned()),
            ownership: None,
            client_label: None,
            stream_format: None,
            resume: None,
        })
        .await
        .expect("stale daemon id alone must not reject a worker-backed attach");
    replacement
        .resize(&SessionId(session_id.to_owned()), 100, 30)
        .await
        .expect("worker-backed resize after adoption");
    replacement
        .stop(&SessionId(session_id.to_owned()))
        .await
        .expect("stop adopted worker");
    server_task.abort();
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "restart adoption test keeps worker setup, durable state, and continuity assertions together"
)]
async fn replacement_registry_adopts_same_live_hermes_worker() {
    let root = temp_root();
    let runtime_root = root.join("runtime/workers");
    let session_id = "s-92";
    let worker_id = "worker-hermes-restart";
    let socket = runtime_root
        .join(session_id)
        .join(pohunek_paths::WORKER_SOCKET_NAME);
    let journal = root.join("state/workers/s-92/worker-hermes-restart.json");
    let mut worker_config = WorkerConfig::new();
    worker_config.initialize_deadline = Duration::from_secs(5);
    worker_config.terminal_retention = Duration::from_secs(1);
    let server = Server::bind(ServerArgs {
        session_id: session_id.to_owned(),
        worker_id: worker_id.to_owned(),
        generation: "abcd2345".to_owned(),
        socket_path: socket.clone(),
        journal_path: journal,
        daemon_socket_path: root.join("runtime/daemon.sock"),
        hook_trace_path: root.join(pohunek_logging::config::HOOK_TRACE_FILE_NAME),
        config: worker_config,
    })
    .await
    .expect("bind Hermes worker");
    std::fs::set_permissions(&runtime_root, std::fs::Permissions::from_mode(0o700))
        .expect("private worker runtime root");
    let server_task = tokio::spawn(server.serve());

    let first_controller = crate::runtime::Worker::connect(&socket, session_id, "daemon-old")
        .await
        .expect("first controller");
    let wire_worker_id = first_controller.worker_id().await;
    let worker_instance_id = first_controller
        .initialize(Initialize {
            session_id: WorkerSessionId::new(session_id).expect("session id"),
            daemon_instance_id: Some(
                pohunek_worker_protocol::DaemonId::new("daemon-hermes-test").expect("daemon id"),
            ),
            transaction_id: TransactionId::new("create-hermes-restart").expect("transaction id"),
            expected_worker_id: wire_worker_id,
            launch: LaunchIdentity {
                agent: "hermes".to_owned(),
                agent_base: "hermes".to_owned(),
                reference_kind: Some("id".to_owned()),
            },
            executable: PathBuf::from("/bin/sh"),
            arguments: vec![
                "-c".to_owned(),
                "printf ready; while :; do sleep 1; done".to_owned(),
            ],
            cwd: root.clone(),
            dimensions: Dimensions::new(80, 24).expect("dimensions"),
            environment: SecretEnv::new(BTreeMap::new()).expect("environment"),
            base_environment: crate::runtime::environment::base_environment(
                pohunek_worker_protocol::DEFAULT_ENVIRONMENT_ALLOWLIST,
                &crate::test_support::thread_environment_source(),
            )
            .expect("base environment"),
            limits: InitializeLimits::new(1_000_000, 100_000, 128, 60_000).expect("limits"),
            stop_policy: StopPolicy::new(100).expect("stop policy"),
            input_policy: InputPolicy::new(100).expect("input policy"),
            hook_protocol_version: Version::new(1).expect("version"),
            public_protocol_version: protocol::PROTOCOL_VERSION.get(),
            hook_schema: Some("identity-v1".to_owned()),
            answers_program_status_probe: false,
            probe_foreground_programs: Vec::new(),
            placement_check_interval_ms: None,
            placement_owned_helpers: Vec::new(),
            handshake_file: None,
        })
        .await
        .expect("initialize Hermes worker");
    let child_pid = first_controller
        .inspect()
        .await
        .expect("inspect Hermes worker")
        .child_process
        .expect("child identity")
        .pid;

    let mut record = identity_record();
    record.session_id = session_id.to_owned();
    record.info.id = SessionId(session_id.to_owned());
    record.info.agent = "hermes".to_owned();
    record.info.agent_base = RuntimeRef::hermes();
    record.info.cwd = root.clone();
    record.info.pid = child_pid;
    record.info.capabilities = protocol::SessionCapabilities {
        resume: true,
        fork: false,
        ..Default::default()
    };
    let info_runtime = record.info.runtime.as_mut().expect("runtime info");
    info_runtime.worker_id = Some(worker_id.to_owned());
    info_runtime.worker_instance_id = Some(worker_instance_id.to_string());
    let recovery = record.recovery.as_mut().expect("recovery binding");
    recovery.session_id = session_id.to_owned();
    recovery.agent = "hermes".to_owned();
    recovery.agent_base = RuntimeRef::hermes();
    recovery.cwd = root.clone();
    recovery.program = "hermes".to_owned();
    recovery.args = vec!["chat".to_owned()];
    recovery.input_rules =
        StoredInputRules::from(InputRules::hermes(true, Duration::from_millis(150)));
    recovery.native_launch = Some(test_native_launch(SessionRefKind::Id));
    record.runtime.worker_id = Some(worker_id.to_owned());
    record.runtime.worker_instance_id = Some(worker_instance_id.to_string());

    let store_path = root.join("data/metadata.jsonl");
    bind_test_generation(&mut record);
    Store::new(store_path.clone())
        .record_session(&record)
        .expect("persist Hermes logical record");
    drop(first_controller);
    tokio::time::sleep(Duration::from_millis(50)).await;

    let replacement = SessionRegistry::new(SessionRegistryConfig {
        shell_command: hermetic_shell(),
        store_path: Some(store_path),
        worker_runtime_root: Some(runtime_root),
        worker_state_root: Some(root.join("state/workers")),
        ..SessionRegistryConfig::default()
    });
    Box::pin(replacement.reconcile_workers())
        .await
        .expect("replacement daemon adopts Hermes worker");
    let adopted = replacement
        .inspect(&SessionId(session_id.to_owned()))
        .await
        .expect("inspect adopted Hermes session");
    assert_eq!(adopted.id, SessionId(session_id.to_owned()));
    assert_eq!(adopted.agent, "hermes");
    assert_eq!(adopted.agent_base, RuntimeRef::hermes());
    assert_eq!(adopted.pid, child_pid);
    assert_eq!(
        adopted
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.worker_instance_id.as_deref()),
        Some(worker_instance_id.as_str())
    );
    assert_eq!(
        adopted.capabilities,
        protocol::SessionCapabilities {
            resume: true,
            fork: false,
            ..Default::default()
        }
    );

    let fence = replacement
        .inner
        .sessions
        .lock()
        .await
        .get(&SessionId(session_id.to_owned()))
        .and_then(|entry| entry.identity_fence.clone());
    assert_eq!(
        fence.map(|fence| fence.worker_instance_id),
        Some(worker_instance_id.to_string()),
        "the adopted entry starts from the revision of the snapshot it applied"
    );

    replacement
        .resize(&SessionId(session_id.to_owned()), 100, 30)
        .await
        .expect("resize adopted Hermes worker");
    replacement
        .stop(&SessionId(session_id.to_owned()))
        .await
        .expect("stop adopted Hermes worker");
    server_task.abort();
}

#[tokio::test]
async fn replacement_registry_allocates_a_new_ulid_session_id() {
    let root = temp_root();
    let store_path = root.join("data/metadata.jsonl");
    let mut record = identity_record();
    record.session_id = "s-91".to_owned();
    record.info.id = SessionId("s-91".to_owned());
    record.runtime.state = RuntimeState::Lost;
    if let Some(binding) = record.recovery.as_mut() {
        binding.session_id = "s-91".to_owned();
    }
    Store::new(store_path.clone())
        .record_session(&record)
        .expect("persist previous daemon session");

    let replacement = SessionRegistry::new(SessionRegistryConfig {
        shell_command: hermetic_shell(),
        store_path: Some(store_path),
        ..SessionRegistryConfig::default()
    });
    Box::pin(replacement.reconcile_workers())
        .await
        .expect("replacement daemon reconciles store");
    let created = replacement
        .create(SessionNewParams {
            client_request_id: None,
            name: None,
            agent: "shell".to_owned(),
            cwd: Some(root.to_path_buf()),
            cols: 80,
            rows: 24,
            project: None,
            repo: None,
            branch: None,
            base_branch: None,
            input: None,
            extended_input_ready_wait: None,
            branch_source: None,
            on_diverged: None,
            input_ack_timeout_ms: None,
            metadata: BTreeMap::new(),
            secret_env: protocol::SessionSecretEnv::default(),
            context_package_digest: None,
            fetch_ref: None,
            agent_options: std::collections::BTreeMap::new(),
            skip_repo_hooks: false,
        })
        .await
        .expect("create after daemon replacement");

    assert_ne!(created.id, SessionId("s-91".to_owned()));
    assert!(
        created.id.0.starts_with("s-"),
        "session id must retain its public prefix: {}",
        created.id.0
    );
    assert!(
        ulid::Ulid::from_string(&created.id.0[2..]).is_ok(),
        "session id must have a valid ULID suffix: {}",
        created.id.0
    );
    replacement
        .stop(&created.id)
        .await
        .expect("stop fresh session");
}

#[tokio::test]
async fn reconciliation_compensates_preparing_record_without_runtime_evidence() {
    let root = temp_root();
    let store_path = root.join("data/metadata.jsonl");
    let mut record = identity_record();
    record.session_id = "s-204".to_owned();
    record.info.id = SessionId("s-204".to_owned());
    record.info.state = SessionState::Starting;
    record.info.pid = 0;
    record.runtime.state = RuntimeState::Starting;
    record.runtime.worker_id = None;
    record.runtime.worker_instance_id = None;
    record.transaction = Some(crate::store::SessionTransaction {
        id: "create-s-204".to_owned(),
        kind: crate::store::TransactionKind::Create,
        phase: "preparing".to_owned(),
        previous_worker_id: None,
        previous_worker_instance_id: None,
        daemon_instance_id: None,
    });
    record.recovery.as_mut().expect("recovery").session_id = "s-204".to_owned();
    Store::new(store_path.clone())
        .record_session(&record)
        .expect("persist preparing record");
    let registry = SessionRegistry::new(SessionRegistryConfig {
        shell_command: hermetic_shell(),
        store_path: Some(store_path.clone()),
        worker_runtime_root: Some(root.join("runtime/workers")),
        worker_state_root: Some(root.join("state/workers")),
        ..SessionRegistryConfig::default()
    });

    Box::pin(registry.reconcile_workers())
        .await
        .expect("compensate abandoned create");

    registry
        .inspect(&SessionId("s-204".to_owned()))
        .await
        .expect_err("compensated create must leave no adoptable session record");
    assert!(Store::new(store_path)
        .load_sessions()
        .expect("load compensated store")
        .is_empty());
}

#[tokio::test]
async fn corrupted_expected_worker_journal_conflicts_and_blocks_resume() {
    let root = temp_root();
    let store_path = root.join("data/metadata.jsonl");
    let state_root = root.join("state/workers");
    let mut record = identity_record();
    pin_official_codex(&mut record);
    record.session_id = "s-206".to_owned();
    record.info.id = SessionId("s-206".to_owned());
    record.runtime.worker_id = Some("worker-corrupt".to_owned());
    record.info.runtime.as_mut().expect("runtime").worker_id = Some("worker-corrupt".to_owned());
    record.recovery.as_mut().expect("recovery").session_id = "s-206".to_owned();
    Store::new(store_path.clone())
        .record_session(&record)
        .expect("persist logical record");
    let session_dir = state_root.join("s-206");
    std::fs::create_dir_all(&session_dir).expect("create worker journal directory");
    for path in [
        state_root.parent().expect("state parent"),
        state_root.as_path(),
        session_dir.as_path(),
    ] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .expect("set private journal directory mode");
    }
    let journal_path = session_dir.join("worker-corrupt.json");
    std::fs::write(&journal_path, b"not json").expect("write corrupt worker journal");
    std::fs::set_permissions(&journal_path, std::fs::Permissions::from_mode(0o600))
        .expect("set private journal mode");
    let registry = SessionRegistry::new(SessionRegistryConfig {
        shell_command: hermetic_shell(),
        store_path: Some(store_path),
        worker_runtime_root: Some(root.join("runtime/workers")),
        worker_state_root: Some(state_root),
        ..SessionRegistryConfig::default()
    });

    Box::pin(registry.reconcile_workers())
        .await
        .expect("reconcile corrupt journal");
    let conflicted = registry
        .inspect(&SessionId("s-206".to_owned()))
        .await
        .expect("inspect conflicted session");
    assert_eq!(
        conflicted.runtime.expect("runtime").state,
        RuntimeState::Conflict
    );
    let error = registry
        .resume(&SessionId("s-206".to_owned()))
        .await
        .expect_err("conflicted session cannot resume");
    assert_eq!(error.code, "session_runtime_not_recoverable");
}

#[tokio::test]
async fn reconciliation_imports_terminal_journal_after_worker_retention_exit() {
    let root = temp_root();
    let store_path = root.join("data/metadata.jsonl");
    let state_root = root.join("state/workers");
    let mut logical = identity_record();
    pin_official_codex(&mut logical);
    logical.session_id = "s-205".to_owned();
    logical.info.id = SessionId("s-205".to_owned());
    logical.runtime.worker_id = Some("worker-terminal".to_owned());
    logical.runtime.worker_instance_id = Some("runtime-terminal".to_owned());
    logical.recovery.as_mut().expect("recovery").session_id = "s-205".to_owned();
    Store::new(store_path.clone())
        .record_session(&logical)
        .expect("persist running logical record");

    std::fs::create_dir_all(&state_root).expect("create state root");
    std::fs::set_permissions(
        state_root.parent().expect("state parent"),
        std::fs::Permissions::from_mode(0o700),
    )
    .expect("private state parent");
    std::fs::set_permissions(&state_root, std::fs::Permissions::from_mode(0o700))
        .expect("private state root");
    let mut journal = JournalRecord::bootstrap(
        "s-205".to_owned(),
        "worker-terminal".to_owned(),
        pohunek_session_worker::WorkerOrigin {
            executable: PathBuf::from("/usr/libexec/pohunek-sessiond"),
            version: "0.0.0-test".to_owned(),
            generation: "abcd2345".to_owned(),
        },
        41,
        "410".to_owned(),
        "boot-test".to_owned(),
        (1, 2),
        "2026-07-23T00:00:00Z".to_owned(),
    );
    journal.worker_instance_id = Some("runtime-terminal".to_owned());
    journal.child = Some(JournalChildIdentity {
        pid: 51,
        process_group: 51,
        start_identity: "510".to_owned(),
    });
    journal.cols = Some(100);
    journal.rows = Some(30);
    journal.phase = JournalRuntimePhase::Terminal;
    journal.outcome = Some(JournalRuntimeOutcome {
        exit_code: Some(0),
        signal: None,
        success: true,
        exited_at: "2026-07-23T00:01:00Z".to_owned(),
        reason: "natural_exit".to_owned(),
        output_forced_closed: false,
    });
    let mut journal_value = serde_json::to_value(&journal).expect("serialize journal fixture");
    journal_value["subagent_revision"] = serde_json::json!(4);
    journal_value["subagents"] = serde_json::json!([{
        "id": "child-terminal",
        "parent_id": null,
        "provider": "codex",
        "agent_type": "worker",
        "phase": "running",
        "sequence": 1,
        "revision": 4,
        "started_at_ms": 1,
        "updated_at_ms": 1,
        "finished_at_ms": null
    }]);
    journal = serde_json::from_value(journal_value).expect("deserialize journal fixture");
    Journal::new(state_root.join("s-205/worker-terminal.json"))
        .write(&journal)
        .expect("persist terminal journal");
    let registry = SessionRegistry::new(SessionRegistryConfig {
        shell_command: hermetic_shell(),
        store_path: Some(store_path),
        worker_runtime_root: Some(root.join("runtime/workers")),
        worker_state_root: Some(state_root),
        ..SessionRegistryConfig::default()
    });

    Box::pin(registry.reconcile_workers())
        .await
        .expect("import terminal journal");

    let imported = registry
        .inspect(&SessionId("s-205".to_owned()))
        .await
        .expect("terminal logical record remains visible");
    assert_eq!(imported.state, SessionState::Done);
    assert!(
        imported.ended_at.is_some(),
        "a worker that ended while the daemon was down ends the session at import"
    );
    assert_eq!(imported.exit_code, Some(0));
    assert_eq!((imported.cols, imported.rows), (100, 30));
    assert_eq!(
        imported.runtime.expect("runtime").state,
        RuntimeState::Terminal
    );
    let subagent = imported.subagents.first().expect("terminal subagent");
    assert_eq!(subagent.lifecycle, protocol::SubagentLifecycle::Lost);
    assert!(subagent.revision.get() > 4);
}

#[tokio::test]
async fn discovery_quarantines_orphan_without_stopping_worker() {
    let root = temp_root();
    let runtime_root = root.join("runtime/workers");
    let (socket, server_task) =
        spawn_uninitialized_worker(&root, &runtime_root, "s-201", "s-201", "worker-o").await;
    // The orphan worker's agent keeps using its TMPDIR; a directory no
    // evidence names is orphaned.
    let tmp_root = root.join("cache/session-tmp");
    let orphan_worker_data = session_tmpdir_with_data(&tmp_root, "s-201");
    let unowned_data = session_tmpdir_with_data(&tmp_root, "s-gone");
    let registry = SessionRegistry::new(SessionRegistryConfig {
        session_tmp_root: Some(tmp_root.clone()),
        ..registry_config(&root, &runtime_root, DISCOVERY_CONNECT_DEADLINE)
    });
    let mut events = registry.subscribe();

    Box::pin(registry.reconcile_workers())
        .await
        .expect("discover orphan");
    assert!(
        orphan_worker_data.exists(),
        "the TMPDIR of a worker that survives without a record is kept"
    );
    assert!(
        !unowned_data.exists(),
        "a TMPDIR no startup evidence names is deleted"
    );

    let event = events.recv().await.expect("orphan discovery event");
    assert_eq!(event.event(), protocol::event::SESSION_RUNTIME_DISCOVERED);
    let inventory = registry.runtime_inventory().await;
    assert_eq!(inventory.entries.len(), 1);
    assert_eq!(
        inventory.entries[0].status,
        RuntimeInventoryStatus::Orphaned
    );
    crate::runtime::Worker::connect(&socket, "s-201", "orphan-probe")
        .await
        .expect("quarantine releases controller lease and leaves worker alive");
    server_task.abort();
}

/// A store line the loaders reject still names its session, whose TMPDIR
/// startup keeps; a rejected line that names no session leaves every
/// TMPDIR in place, since no one can tell which are orphaned.
#[tokio::test]
async fn startup_keeps_the_tmpdirs_of_sessions_a_rejected_store_line_may_own() {
    let root = temp_root();
    let runtime_root = root.join("runtime/workers");
    create_private_dir(&root.join("data"));
    let store_path = root.join("data/metadata.jsonl");
    let damaged = format!(
        "{{\"kind\":\"session\",\"schema_version\":{},\"session_id\":\"s-damaged\"}}\n",
        crate::store::STORE_SCHEMA_VERSION
    );
    write_private_store(&store_path, &damaged);
    let tmp_root = root.join("cache/session-tmp");
    let damaged_data = session_tmpdir_with_data(&tmp_root, "s-damaged");
    let unowned_data = session_tmpdir_with_data(&tmp_root, "s-gone");
    let config = || SessionRegistryConfig {
        session_tmp_root: Some(tmp_root.clone()),
        ..registry_config(&root, &runtime_root, DISCOVERY_CONNECT_DEADLINE)
    };

    Box::pin(SessionRegistry::new(config()).reconcile_workers())
        .await
        .expect("reconcile a store with a rejected session line");
    assert!(
        damaged_data.exists(),
        "the TMPDIR of a session whose record was rejected is kept"
    );
    assert!(!unowned_data.exists(), "an unowned TMPDIR is deleted");

    write_private_store(&store_path, &format!("{damaged}not a record\n"));
    let unowned_data = session_tmpdir_with_data(&tmp_root, "s-gone");
    Box::pin(SessionRegistry::new(config()).reconcile_workers())
        .await
        .expect("reconcile a store with a corrupt line");
    assert!(
        unowned_data.exists(),
        "a rejected line that names no session keeps every TMPDIR"
    );
    assert!(damaged_data.exists());
}

/// A plain file or a symlink in a session TMPDIR root is not a session
/// directory: it is left where it is instead of failing a deletion of it.
#[tokio::test]
async fn startup_leaves_entries_that_are_not_session_directories() {
    let root = temp_root();
    let runtime_root = root.join("runtime/workers");
    create_private_dir(&root.join("data"));
    write_private_store(&root.join("data/metadata.jsonl"), "");
    let tmp_root = root.join("cache/session-tmp");
    let unowned_data = session_tmpdir_with_data(&tmp_root, "s-gone");
    let plain = tmp_root.join("notes.txt");
    std::fs::write(&plain, b"infra left a file here").expect("write a plain file into the root");
    let link = tmp_root.join("s-link");
    std::os::unix::fs::symlink(&plain, &link).expect("link a plain file into the root");
    let config = SessionRegistryConfig {
        session_tmp_root: Some(tmp_root.clone()),
        ..registry_config(&root, &runtime_root, DISCOVERY_CONNECT_DEADLINE)
    };

    Box::pin(SessionRegistry::new(config).reconcile_workers())
        .await
        .expect("reconcile a root that holds entries other than session directories");
    assert!(
        !unowned_data.exists(),
        "an unowned session directory is deleted"
    );
    assert!(plain.exists(), "a plain file in the root is left alone");
    assert!(
        std::fs::symlink_metadata(&link).is_ok_and(|meta| meta.file_type().is_symlink()),
        "a symlink in the root is neither followed nor deleted"
    );
}

/// Daemons with different stores that share a cache directory get separate
/// TMPDIR roots, and each startup sweep leaves the other's directories in
/// place.
#[tokio::test]
async fn stores_sharing_a_cache_sweep_only_their_own_tmpdir_roots() {
    let root = temp_root();
    let cache = root.join("cache/session-tmp");
    let store_root = |name: &str| {
        let dir = root.join(name);
        create_private_dir(&dir.join("data"));
        dir
    };
    let (a, b) = (store_root("a"), store_root("b"));
    let tmp_root = |dir: &Path| {
        super::super::store_session_tmp_root(&cache, &dir.join("data/metadata.jsonl"))
            .expect("the store's TMPDIR root")
    };
    let (a_tmp, b_tmp) = (tmp_root(&a), tmp_root(&b));
    assert_ne!(a_tmp, b_tmp, "each store gets its own TMPDIR root");
    assert_eq!(a_tmp.parent(), Some(cache.as_path()));
    assert_eq!(b_tmp.parent(), Some(cache.as_path()));
    let a_data = session_tmpdir_with_data(&a_tmp, "s-a");
    let b_data = session_tmpdir_with_data(&b_tmp, "s-b");
    let reconcile = |dir: &Path, tmp: &Path| {
        SessionRegistry::new(SessionRegistryConfig {
            session_tmp_root: Some(tmp.to_path_buf()),
            ..registry_config(
                dir,
                &dir.join("runtime/workers"),
                DISCOVERY_CONNECT_DEADLINE,
            )
        })
    };

    Box::pin(reconcile(&a, &a_tmp).reconcile_workers())
        .await
        .expect("reconcile store a");
    assert!(!a_data.exists(), "store a deletes its own orphaned TMPDIR");
    assert!(b_data.exists(), "store a never touches store b's TMPDIRs");

    let a_data = session_tmpdir_with_data(&a_tmp, "s-a");
    Box::pin(reconcile(&b, &b_tmp).reconcile_workers())
        .await
        .expect("reconcile store b");
    assert!(!b_data.exists(), "store b deletes its own orphaned TMPDIR");
    assert!(a_data.exists(), "store b never touches store a's TMPDIRs");
}

fn write_private_store(path: &Path, content: &str) {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .expect("open the private store")
        .write_all(content.as_bytes())
        .expect("write the store");
}

#[tokio::test]
async fn discovery_fails_closed_on_runtime_slot_identity_mismatch() {
    let root = temp_root();
    let runtime_root = root.join("runtime/workers");
    let (socket, server_task) = spawn_uninitialized_worker(
        &root,
        &runtime_root,
        "mismatched-slot",
        "s-202",
        "worker-mismatch",
    )
    .await;
    persist_identity_record(&root, "s-202", "worker-mismatch");
    let registry = empty_registry(&root, &runtime_root);

    Box::pin(registry.reconcile_workers())
        .await
        .expect("discover mismatch");

    let inventory = registry.runtime_inventory().await;
    assert_eq!(
        inventory.entries[0].status,
        RuntimeInventoryStatus::IdentityMismatch
    );
    let session = registry
        .inspect(&SessionId("s-202".to_owned()))
        .await
        .expect("logical record remains visible");
    assert_eq!(
        session.runtime.expect("runtime").state,
        RuntimeState::Conflict
    );
    crate::runtime::Worker::connect(&socket, "s-202", "mismatch-probe")
        .await
        .expect("identity mismatch is quarantined without stopping worker");
    server_task.abort();
}

#[tokio::test]
async fn discovery_fails_closed_on_duplicate_claims_without_stopping_workers() {
    let root = temp_root();
    let runtime_root = root.join("runtime/workers");
    let (canonical_socket, canonical_task) =
        spawn_uninitialized_worker(&root, &runtime_root, "s-203", "s-203", "worker-duplicate-a")
            .await;
    let (shadow_socket, shadow_task) = spawn_uninitialized_worker(
        &root,
        &runtime_root,
        "duplicate-shadow",
        "s-203",
        "worker-duplicate-b",
    )
    .await;
    persist_identity_record(&root, "s-203", "worker-duplicate-a");
    let registry = empty_registry(&root, &runtime_root);

    Box::pin(registry.reconcile_workers())
        .await
        .expect("discover duplicate");

    let inventory = registry.runtime_inventory().await;
    assert_eq!(inventory.entries.len(), 2);
    assert!(inventory
        .entries
        .iter()
        .any(|entry| entry.status == RuntimeInventoryStatus::Conflict));
    let session = registry
        .inspect(&SessionId("s-203".to_owned()))
        .await
        .expect("logical record remains visible");
    assert_eq!(
        session.runtime.expect("runtime").state,
        RuntimeState::Conflict
    );
    crate::runtime::Worker::connect(&canonical_socket, "s-203", "duplicate-probe-a")
        .await
        .expect("canonical duplicate remains alive");
    crate::runtime::Worker::connect(&shadow_socket, "s-203", "duplicate-probe-b")
        .await
        .expect("shadow duplicate remains alive");
    canonical_task.abort();
    shadow_task.abort();
}

#[tokio::test]
async fn discovery_exposes_incompatible_endpoint() {
    let root = temp_root();
    let runtime_root = root.join("runtime/workers");
    let fake_task = spawn_incompatible_worker(&runtime_root, "s-incompatible");
    let registry = empty_registry(&root, &runtime_root);

    Box::pin(registry.reconcile_workers())
        .await
        .expect("discover incompatible endpoint");

    let inventory = registry.runtime_inventory().await;
    assert_eq!(inventory.entries.len(), 1);
    assert_eq!(
        inventory.entries[0].status,
        RuntimeInventoryStatus::Incompatible
    );
    assert_eq!(
        inventory.entries[0].reason.as_deref(),
        Some("worker_protocol_incompatible")
    );
    fake_task.abort();
}

#[tokio::test]
async fn reconciliation_replays_durable_stop_intent() {
    let root = temp_root();
    let runtime_root = root.join("runtime/workers");
    let (controller, worker_instance_id, child_pid, server_task) =
        spawn_initialized_worker(&root, &runtime_root, "s-206", "worker-stop-replay").await;
    persist_live_record(
        &root,
        "s-206",
        "worker-stop-replay",
        worker_instance_id.as_str(),
        child_pid,
        DesiredState::Stopped,
        crate::store::TransactionKind::Stop,
    );
    drop(controller);
    let registry = empty_registry(&root, &runtime_root);

    Box::pin(registry.reconcile_workers())
        .await
        .expect("replay stop");

    let stopped = registry
        .inspect(&SessionId("s-206".to_owned()))
        .await
        .expect("stopped session remains visible");
    assert_eq!(stopped.state, SessionState::Stopped);
    assert_eq!(
        stopped.runtime.expect("runtime").state,
        RuntimeState::Terminal
    );
    let persisted = Store::new(root.join("data/metadata.jsonl"))
        .load_sessions()
        .expect("load stopped record")
        .pop()
        .expect("stopped record");
    assert_eq!(persisted.transaction, None);
    server_task.abort();
}

#[tokio::test]
async fn reconciliation_finishes_durable_remove_intent() {
    let root = temp_root();
    let runtime_root = root.join("runtime/workers");
    let (controller, worker_instance_id, child_pid, server_task) =
        spawn_initialized_worker(&root, &runtime_root, "s-207", "worker-remove-replay").await;
    persist_live_record(
        &root,
        "s-207",
        "worker-remove-replay",
        worker_instance_id.as_str(),
        child_pid,
        DesiredState::Removed,
        crate::store::TransactionKind::Remove,
    );
    drop(controller);
    let registry = empty_registry(&root, &runtime_root);

    Box::pin(registry.reconcile_workers())
        .await
        .expect("replay removal");

    registry
        .inspect(&SessionId("s-207".to_owned()))
        .await
        .expect_err("replayed removal must leave no adoptable session record");
    assert!(Store::new(root.join("data/metadata.jsonl"))
        .load_sessions()
        .expect("load removed store")
        .is_empty());
    server_task.abort();
}

#[tokio::test]
async fn worker_protocol_upgrade_and_rollback_preserve_runtime_generation() {
    let root = temp_root();
    let runtime_root = root.join("runtime/workers");
    let (initial, worker_instance_id, child_pid, server_task) =
        spawn_initialized_worker(&root, &runtime_root, "s-208", "worker-version-fixture").await;
    let socket = initial.socket_path().to_path_buf();
    drop(initial);

    for (daemon_id, minimum, maximum) in [
        (
            "daemon-n-minus-one",
            pohunek_worker_protocol::PREVIOUS_VERSION,
            pohunek_worker_protocol::PREVIOUS_VERSION,
        ),
        (
            "daemon-n",
            pohunek_worker_protocol::PREVIOUS_VERSION,
            pohunek_worker_protocol::CURRENT_VERSION,
        ),
        (
            "daemon-rollback",
            pohunek_worker_protocol::PREVIOUS_VERSION,
            pohunek_worker_protocol::PREVIOUS_VERSION,
        ),
    ] {
        let controller = crate::runtime::Worker::connect_with_range(
            &socket, "s-208", daemon_id, minimum, maximum,
        )
        .await
        .expect("negotiate release fixture");
        let snapshot = controller.inspect().await.expect("inspect release fixture");
        assert_eq!(
            snapshot.worker_instance_id.as_ref(),
            Some(&worker_instance_id)
        );
        assert_eq!(
            snapshot.child_process.expect("child process").pid,
            child_pid
        );
        drop(controller);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    server_task.abort();
}

#[test]
fn discovery_scan_rejects_symlink_non_socket_and_unsafe_permissions() {
    let root = temp_root();
    std::fs::create_dir_all(&root).expect("create root");
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).expect("private root");
    let unsafe_dir = root.join("unsafe");
    std::fs::create_dir_all(&unsafe_dir).expect("create unsafe");
    std::fs::set_permissions(&unsafe_dir, std::fs::Permissions::from_mode(0o755))
        .expect("unsafe mode");
    std::fs::write(
        unsafe_dir.join(pohunek_paths::WORKER_SOCKET_NAME),
        b"not a socket",
    )
    .expect("plain file");
    std::os::unix::fs::symlink(&unsafe_dir, root.join("symlink")).expect("symlink");

    let slots = super::discover_runtime_slots(&root).expect("safe scan");

    assert!(slots.is_empty());
}

/// Connect deadline of the discovery fixtures; short so a probe of a
/// socket that never answers settles quickly. It also bounds every
/// launch, so a fixture that creates a healthy session uses
/// [`launching_registry`] instead.
const DISCOVERY_CONNECT_DEADLINE: Duration = Duration::from_millis(300);

fn empty_registry(root: &std::path::Path, runtime_root: &std::path::Path) -> SessionRegistry {
    registry_within(root, runtime_root, DISCOVERY_CONNECT_DEADLINE)
}

/// An [`empty_registry`] that launches healthy in-process workers within
/// the dev/test connect contract, which covers their durable startup I/O.
fn launching_registry(root: &std::path::Path, runtime_root: &std::path::Path) -> SessionRegistry {
    registry_within(root, runtime_root, DEV_WORKER_CONNECT)
}

fn registry_within(
    root: &std::path::Path,
    runtime_root: &std::path::Path,
    worker_connect_deadline: Duration,
) -> SessionRegistry {
    SessionRegistry::new(registry_config(root, runtime_root, worker_connect_deadline))
}

fn registry_config(
    root: &std::path::Path,
    runtime_root: &std::path::Path,
    worker_connect_deadline: Duration,
) -> SessionRegistryConfig {
    SessionRegistryConfig {
        // A fixed shell keeps the sessions independent of the host user's
        // `$SHELL` and its startup files, whose background helpers can
        // hold the PTY open past the stop deadline.
        shell_command: crate::session::ShellCommand::new("/bin/sh", ["-c", "sleep 30"]),
        store_path: Some(root.join("data/metadata.jsonl")),
        worker_runtime_root: Some(runtime_root.to_path_buf()),
        worker_state_root: Some(root.join("state/workers")),
        worker_connect_deadline,
        ..SessionRegistryConfig::default()
    }
}

/// Creates the private temporary directory of session `id` below
/// `tmp_root`, holding one file, and returns that file.
fn session_tmpdir_with_data(tmp_root: &Path, id: &str) -> PathBuf {
    let dir = tmp_root.join(id);
    create_private_dir(&dir);
    std::fs::set_permissions(tmp_root, std::fs::Permissions::from_mode(0o700))
        .expect("secure the TMPDIR root");
    let data = dir.join("data");
    std::fs::write(&data, b"agent data").expect("write the session's temporary data");
    data
}

/// An in-process worker server: the task serving it and the handle that
/// ends the connection handlers and runtime monitors it spawned.
struct WorkerTask {
    task: tokio::task::JoinHandle<()>,
    server: pohunek_session_worker::ServerHandle,
}

impl WorkerTask {
    /// Stops serving new connections; handlers already running keep going
    /// until [`WorkerTask::finish`].
    fn abort(&self) {
        self.task.abort();
    }

    /// Ends the server the way the death of its process would: when this
    /// returns, the worker writes no journal and answers no request.
    async fn finish(self) {
        self.task.abort();
        let _ = self.task.await;
        self.server.terminate().await;
    }
}

async fn spawn_uninitialized_worker(
    root: &std::path::Path,
    runtime_root: &std::path::Path,
    slot: &str,
    claimed_session: &str,
    worker_id: &str,
) -> (PathBuf, WorkerTask) {
    let socket = runtime_root
        .join(slot)
        .join(pohunek_paths::WORKER_SOCKET_NAME);
    let server = Server::bind(ServerArgs {
        session_id: claimed_session.to_owned(),
        worker_id: worker_id.to_owned(),
        generation: "abcd2345".to_owned(),
        socket_path: socket.clone(),
        journal_path: root
            .join("state/workers")
            .join(claimed_session)
            .join(format!("{worker_id}.json")),
        daemon_socket_path: root.join("runtime/daemon.sock"),
        hook_trace_path: root.join(pohunek_logging::config::HOOK_TRACE_FILE_NAME),
        config: WorkerConfig::new(),
    })
    .await
    .expect("bind worker");
    std::fs::set_permissions(runtime_root, std::fs::Permissions::from_mode(0o700))
        .expect("private runtime root");
    let handle = server.handle();
    let task = tokio::spawn(async move {
        let _ = server.serve().await;
    });
    (
        socket,
        WorkerTask {
            task,
            server: handle,
        },
    )
}

async fn spawn_initialized_worker(
    root: &std::path::Path,
    runtime_root: &std::path::Path,
    session_id: &str,
    worker_id: &str,
) -> (crate::runtime::Worker, WorkerInstanceId, u32, WorkerTask) {
    spawn_initialized_worker_with_command(
        root,
        runtime_root,
        session_id,
        worker_id,
        "sleep 30".to_owned(),
    )
    .await
}

/// Starts a worker whose PTY also runs an in-tree identity reporter.
///
/// The PTY command is compound on purpose: `sh` execs a single simple
/// command, so `sh -c "sleep 30"` leaves a PTY root that can never spawn a
/// hook client. Keeping the shell alive makes the reporter a descendant of
/// the root, which is what lets it report the root's identity.
async fn spawn_initialized_worker_with_reporter(
    root: &std::path::Path,
    runtime_root: &std::path::Path,
    session_id: &str,
    worker_id: &str,
) -> (
    crate::runtime::Worker,
    WorkerInstanceId,
    u32,
    WorkerTask,
    Reporter,
) {
    let (controller, worker_instance_id, child_pid, task, mut reporters) =
        spawn_initialized_worker_with_reporters(
            root,
            runtime_root,
            session_id,
            worker_id,
            &["agent"],
        )
        .await;
    let reporter = reporters.pop().expect("one reporter");
    (controller, worker_instance_id, child_pid, task, reporter)
}

/// Starts a worker whose PTY runs one in-tree reporter per requested name.
async fn spawn_initialized_worker_with_reporters(
    root: &std::path::Path,
    runtime_root: &std::path::Path,
    session_id: &str,
    worker_id: &str,
    names: &[&str],
) -> (
    crate::runtime::Worker,
    WorkerInstanceId,
    u32,
    WorkerTask,
    Vec<Reporter>,
) {
    let (script, reporters) = identity_reporters(root, names);
    let mut command = String::new();
    for reporter in &reporters {
        command.push_str(&reporter.launch(&script));
        command.push(' ');
    }
    command.push_str("printf ready; while :; do sleep 1; done");
    let (controller, worker_instance_id, child_pid, task) =
        spawn_initialized_worker_with_command(root, runtime_root, session_id, worker_id, command)
            .await;
    for reporter in &reporters {
        wait_for_directory(&reporter.inbox).await;
    }
    (controller, worker_instance_id, child_pid, task, reporters)
}

async fn spawn_initialized_worker_with_command(
    root: &std::path::Path,
    runtime_root: &std::path::Path,
    session_id: &str,
    worker_id: &str,
    command: String,
) -> (crate::runtime::Worker, WorkerInstanceId, u32, WorkerTask) {
    spawn_initialized_worker_with_launch(
        root,
        runtime_root,
        session_id,
        worker_id,
        LaunchIdentity {
            agent: "shell".to_owned(),
            agent_base: "shell".to_owned(),
            reference_kind: None,
        },
        PathBuf::from("/bin/sh"),
        command,
    )
    .await
}

/// Starts a worker whose PTY runs `executable -c command` and whose launch
/// claims are matched against `launch`.
async fn spawn_initialized_worker_with_launch(
    root: &std::path::Path,
    runtime_root: &std::path::Path,
    session_id: &str,
    worker_id: &str,
    launch: LaunchIdentity,
    executable: PathBuf,
    command: String,
) -> (crate::runtime::Worker, WorkerInstanceId, u32, WorkerTask) {
    let (socket, task) =
        spawn_uninitialized_worker(root, runtime_root, session_id, session_id, worker_id).await;
    let controller = crate::runtime::Worker::connect(&socket, session_id, "crash-replay-setup")
        .await
        .expect("connect setup controller");
    let worker_instance_id = controller
        .initialize(Initialize {
            session_id: WorkerSessionId::new(session_id).expect("session id"),
            daemon_instance_id: Some(
                pohunek_worker_protocol::DaemonId::new("daemon-reconcile-test").expect("daemon id"),
            ),
            transaction_id: TransactionId::new(format!("create-{session_id}"))
                .expect("transaction id"),
            expected_worker_id: controller.worker_id().await,
            launch,
            executable,
            arguments: vec!["-c".to_owned(), command],
            cwd: root.to_path_buf(),
            dimensions: Dimensions::new(80, 24).expect("dimensions"),
            environment: SecretEnv::new(BTreeMap::new()).expect("environment"),
            base_environment: crate::runtime::environment::base_environment(
                pohunek_worker_protocol::DEFAULT_ENVIRONMENT_ALLOWLIST,
                &crate::test_support::thread_environment_source(),
            )
            .expect("base environment"),
            limits: InitializeLimits::new(1_000_000, 100_000, 128, 60_000).expect("limits"),
            stop_policy: StopPolicy::new(100).expect("stop policy"),
            input_policy: InputPolicy::new(100).expect("input policy"),
            hook_protocol_version: Version::new(1).expect("version"),
            public_protocol_version: protocol::PROTOCOL_VERSION.get(),
            hook_schema: Some("identity-subagent-v1".to_owned()),
            answers_program_status_probe: false,
            probe_foreground_programs: Vec::new(),
            placement_check_interval_ms: None,
            placement_owned_helpers: Vec::new(),
            handshake_file: None,
        })
        .await
        .expect("initialize worker");
    let child_pid = controller
        .inspect()
        .await
        .expect("inspect initialized worker")
        .child_process
        .expect("child process")
        .pid;
    (controller, worker_instance_id, child_pid, task)
}

fn spawn_incompatible_worker(
    runtime_root: &std::path::Path,
    slot: &str,
) -> tokio::task::JoinHandle<()> {
    let directory = runtime_root.join(slot);
    std::fs::create_dir_all(&directory).expect("create incompatible runtime directory");
    std::fs::set_permissions(runtime_root, std::fs::Permissions::from_mode(0o700))
        .expect("private runtime root");
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))
        .expect("private runtime directory");
    let socket = directory.join(pohunek_paths::WORKER_SOCKET_NAME);
    let listener = UnixListener::bind(&socket).expect("bind incompatible endpoint");
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))
        .expect("private incompatible socket");
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept discovery");
        let (read, write) = stream.into_split();
        let mut reader = ControlReader::new(read);
        let mut writer = ControlWriter::new(write);
        let Some(ControlMessage::Request(request)) = reader
            .read::<ControlMessage>()
            .await
            .expect("read negotiation")
        else {
            return;
        };
        writer
            .write(&ControlMessage::Response(ControlResponse {
                request_id: request.request_id,
                kind: ResponseKind::Error {
                    error: ControlError {
                        code: ControlCode::WorkerProtocolIncompatible,
                        message: "no compatible worker protocol version".to_owned(),
                        retryable: false,
                    },
                },
            }))
            .await
            .expect("write incompatibility");
        writer.flush().await.expect("flush incompatibility");
    })
}

fn persist_identity_record(root: &std::path::Path, id: &str, worker_id: &str) {
    let mut record = identity_record();
    record.session_id = id.to_owned();
    record.info.id = SessionId(id.to_owned());
    record.runtime.worker_id = Some(worker_id.to_owned());
    record.runtime.worker_instance_id = None;
    record.info.runtime.as_mut().expect("runtime").worker_id = Some(worker_id.to_owned());
    record
        .info
        .runtime
        .as_mut()
        .expect("runtime")
        .worker_instance_id = None;
    record.recovery.as_mut().expect("recovery").session_id = id.to_owned();
    bind_test_generation(&mut record);
    Store::new(root.join("data/metadata.jsonl"))
        .record_session(&record)
        .expect("persist logical record");
}

fn persist_live_record(
    root: &std::path::Path,
    id: &str,
    worker_id: &str,
    worker_instance_id: &str,
    child_pid: u32,
    desired_state: DesiredState,
    transaction_kind: crate::store::TransactionKind,
) {
    let mut record = identity_record();
    record.session_id = id.to_owned();
    record.info.id = SessionId(id.to_owned());
    record.info.pid = child_pid;
    record.info.agent = "shell".to_owned();
    record.info.agent_base = RuntimeRef::shell();
    record.info.runtime.as_mut().expect("runtime").worker_id = Some(worker_id.to_owned());
    record
        .info
        .runtime
        .as_mut()
        .expect("runtime")
        .worker_instance_id = Some(worker_instance_id.to_owned());
    record.runtime.worker_id = Some(worker_id.to_owned());
    record.runtime.worker_instance_id = Some(worker_instance_id.to_owned());
    record.desired_state = desired_state;
    let transaction_label = match transaction_kind {
        crate::store::TransactionKind::Create => "create",
        crate::store::TransactionKind::Stop => "stop",
        crate::store::TransactionKind::Recover => "recover",
        crate::store::TransactionKind::Remove => "remove",
    };
    record.transaction = Some(crate::store::SessionTransaction {
        id: format!("{transaction_label}-{id}"),
        kind: transaction_kind,
        phase: "requested".to_owned(),
        previous_worker_id: None,
        previous_worker_instance_id: None,
        daemon_instance_id: None,
    });
    let recovery = record.recovery.as_mut().expect("recovery");
    recovery.session_id = id.to_owned();
    recovery.agent = "shell".to_owned();
    recovery.agent_base = RuntimeRef::shell();
    recovery.program = "/bin/sh".to_owned();
    recovery.args = vec!["-c".to_owned(), "sleep 30".to_owned()];
    bind_test_generation(&mut record);
    Store::new(root.join("data/metadata.jsonl"))
        .record_session(&record)
        .expect("persist live intent record");
}

/// Generation every hand-spawned test worker serves.
const TEST_GENERATION: &str = "abcd2345";

/// Executable recorded for hand-built test generations.
const TEST_WORKER_EXECUTABLE: &str = "/opt/pohunek/libexec/pohunek/1.0.0/pohunek-sessiond";

/// Names [`TEST_GENERATION`] of the record's session as its current job.
fn bind_test_generation(record: &mut SessionRecord) {
    record.runtime.service_id = Some(format!("{}.{TEST_GENERATION}", record.session_id));
    record.runtime.generation = Some(TEST_GENERATION.to_owned());
    record.runtime.executable = Some(PathBuf::from(TEST_WORKER_EXECUTABLE));
}

fn test_native_launch(kind: SessionRefKind) -> NativeSessionLaunch {
    NativeSessionLaunch::from_templates(kind, &["--resume", "{reference}"])
        .expect("valid test templates")
}

#[expect(
    clippy::too_many_lines,
    reason = "one full literal of the persisted record"
)]
fn identity_record() -> SessionRecord {
    let created_at = "2026-07-23T00:00:00Z".to_owned();
    SessionRecord {
        create_request: None,
        launch_rights: None,
        worker_process: None,
        schema_version: 1,
        session_id: "s-identity".to_owned(),
        desired_state: DesiredState::Running,
        transaction: None,
        active_agent_origin: None,
        native_identity_ordering: None,
        info: SessionInfo {
            blocked_kind: None,
            agent_error: None,
            activity_epoch: None,
            activity_revision: None,
            spawned_by: None,
            attention_isolated_by: None,
            initial_input: None,
            id: SessionId("s-identity".to_owned()),
            external: Some(false),
            name: None,
            agent: "codex".to_owned(),
            agent_base: RuntimeRef::codex(),
            agent_display_name: None,
            cwd: PathBuf::from("/repo"),
            cwd_source: Some(CwdSource::Launch),
            pid: 50,
            runtime: Some(SessionRuntime {
                state: RuntimeState::Live,
                runtime_generation: protocol::RuntimeGeneration::new(1),
                worker_id: Some("worker-identity".to_owned()),
                worker_instance_id: Some("runtime-identity".to_owned()),
                started_at: Some(created_at.clone()),
                last_connected_at: Some(created_at.clone()),
                loss_reason: None,
                exit: None,
                loss_cause: None,
                generation_recorded: None,
            }),
            cols: 80,
            rows: 24,
            state: SessionState::Running,
            state_source: StateSource::Process,
            activity: None,
            subagents: Vec::new(),
            background: None,
            active_agent: None,
            active_agent_base: None,
            active_agent_pid: None,
            active_agent_session_id: None,
            active_agent_session_path: None,
            native_session_id: None,
            native_session_path: None,
            native_last_activity_at: None,
            project_id: None,
            project_label: None,
            is_linked_worktree: None,
            repo: None,
            branch: None,
            worktree_path: None,
            warnings: Vec::new(),
            capability_refusals: None,
            children: None,
            placement: None,
            output_force_closed: false,
            metadata: BTreeMap::new(),
            created_at: created_at.clone(),
            updated_at: created_at,
            ended_at: None,
            exit_code: None,
            capabilities: protocol::SessionCapabilities {
                resume: true,
                fork: false,
                ..Default::default()
            },
            agent_options: std::collections::BTreeMap::new(),
            skip_repo_hooks: false,
            attach_ownership: None,
        },
        recovery: Some(ResumeBinding {
            spawned_by: None,
            session_id: "s-identity".to_owned(),
            name: None,
            agent: "codex".to_owned(),
            agent_base: RuntimeRef::codex(),
            cwd: PathBuf::from("/repo"),
            cols: 80,
            rows: 24,
            native_session_id: None,
            native_session_path: None,
            project_id: None,
            is_linked_worktree: None,
            metadata: BTreeMap::new(),
            program: "codex".to_owned(),
            args: Vec::new(),
            input_rules: StoredInputRules::default(),
            native_launch: Some(test_native_launch(SessionRefKind::Id)),
            launch_binding: crate::agent::host::LaunchPin::Unpinned,
            native_reference_provenance: crate::agent::NativeReferenceProvenance::default(),
            profile_revision: None,
            native_launch_unresolved: false,
            launch_checkout: None,
            context_pin: None,
            agent_options: std::collections::BTreeMap::new(),
            skip_repo_hooks: false,
        }),
        runtime: RuntimeRecord {
            state: RuntimeState::Live,
            worker_id: Some("worker-identity".to_owned()),
            worker_instance_id: Some("runtime-identity".to_owned()),
            service_id: None,
            generation: None,
            executable: None,
            reason: None,
        },
    }
}

/// Binds the recovery of `record` (a Codex session) to the official Codex
/// package the test registries serve, as a session launched from that
/// package records it.
fn pin_official_codex(record: &mut SessionRecord) {
    record
        .recovery
        .as_mut()
        .expect("recovery binding")
        .launch_binding =
        crate::agent::host::fixture::official_launch_pin(protocol::RuntimeId::CODEX);
}

/// A record whose reference core assigned at launch, naming `reference`.
fn assigned_record(reference: &str) -> SessionRecord {
    let mut record = identity_record();
    record.info.native_session_id = Some(reference.to_owned());
    let binding = record.recovery.as_mut().expect("recovery binding");
    binding.native_session_id = Some(reference.to_owned());
    binding.native_reference_provenance = NativeReferenceProvenance::Assigned;
    binding.native_launch = Some(
        test_native_launch(SessionRefKind::Id)
            .with_assigned(crate::agent::AssignedReference::new(
                crate::agent::NativeArgs::from_template(&["--session-id", "{reference}"])
                    .expect("launch template"),
                crate::agent::ReferenceExistence::Unchecked,
            ))
            .expect("an id spec accepts an assignment"),
    );
    record
}

/// A snapshot of the launch process (`codex`, pid 50) reporting `launch`
/// as its launch claim and, when given, `active` (process, sequence,
/// reference) as its active identity.
fn switch_snapshot(launch: Option<&str>, active: Option<(u32, u64, &str)>) -> InspectSnapshot {
    let mut snapshot = identity_snapshot("unused");
    snapshot.launch_identity = launch.map(|reference| ReportedLaunchIdentity {
        provider: "codex".to_owned(),
        process: ProcessIdentity {
            pid: 50,
            start_identity: 500,
        },
        reference_kind: "id".to_owned(),
        native_reference: reference.to_owned(),
    });
    snapshot.active_identity = active.map(|(pid, sequence, reference)| ActiveIdentityClaim {
        provider: "codex".to_owned(),
        process: ProcessIdentity {
            pid,
            start_identity: u64::from(pid) * 10,
        },
        sequence,
        expires_at: (OffsetDateTime::now_utc() + time::Duration::seconds(30))
            .format(&Rfc3339)
            .expect("format expiry"),
        reference_kind: Some("id".to_owned()),
        native_reference: Some(reference.to_owned()),
        agent: None,
        origin: None,
        reported_session: None,
    });
    snapshot
}

fn provenance_of(record: &SessionRecord) -> NativeReferenceProvenance {
    record
        .recovery
        .as_ref()
        .expect("recovery binding")
        .native_reference_provenance
}

#[test]
fn a_launch_claim_supersedes_an_assigned_reference_whether_or_not_the_values_agree() {
    for claimed in ["assigned-ref", "reported-ref"] {
        let mut record = assigned_record("assigned-ref");

        import_worker_identities(&mut record, &switch_snapshot(Some(claimed), None))
            .expect("a launch claim supersedes an assigned reference");

        assert_eq!(
            record.info.native_session_id.as_deref(),
            Some(claimed),
            "{claimed}: the session holds the claimed reference"
        );
        assert_eq!(
            record
                .recovery
                .as_ref()
                .and_then(|binding| binding.native_session_id.as_deref()),
            Some(claimed),
            "{claimed}: the binding holds the claimed reference"
        );
        assert_eq!(
            provenance_of(&record),
            NativeReferenceProvenance::Reported,
            "{claimed}: the claim is process-bound"
        );
        assert_eq!(
            record
                .native_identity_ordering
                .as_ref()
                .map(|ordering| (ordering.sequence, ordering.worker_sequence)),
            Some((None, None)),
            "{claimed}: a launch claim keys its generation with no report mark"
        );
    }
}

#[test]
fn a_launch_claim_supersedes_a_reference_that_predates_its_generation_only() {
    let ordered_in = |instance: &str| NativeIdentityOrdering {
        worker_instance_id: instance.to_owned(),
        pid: 50,
        pid_start_identity: 500,
        sequence: Some(4),
        worker_sequence: None,
    };

    // A reported reference of an earlier generation (a recovered
    // conversation) is what the new generation's first claim replaces.
    let mut recovered = assigned_record("first");
    import_worker_identities(&mut recovered, &switch_snapshot(Some("first"), None))
        .expect("the first claim");
    recovered.native_identity_ordering = Some(ordered_in("an-earlier-instance"));
    import_worker_identities(&mut recovered, &switch_snapshot(Some("other"), None))
        .expect("the claim of the new generation supersedes");
    assert_eq!(recovered.info.native_session_id.as_deref(), Some("other"));
    assert_eq!(
        provenance_of(&recovered),
        NativeReferenceProvenance::Reported
    );

    // A report this generation already accepted makes the claim history.
    let mut reported = assigned_record("first");
    import_worker_identities(&mut reported, &switch_snapshot(Some("first"), None))
        .expect("the first claim");
    reported.native_identity_ordering = Some(ordered_in("runtime-identity"));
    import_worker_identities(&mut reported, &switch_snapshot(Some("other"), None))
        .expect("a superseded launch claim is history");
    assert_eq!(reported.info.native_session_id.as_deref(), Some("first"));

    // An already accepted report of this hook runtime makes its launch
    // claim history too.
    let mut hooked = identity_record();
    hooked.info.native_session_id = Some("first".to_owned());
    hooked
        .recovery
        .as_mut()
        .expect("recovery binding")
        .native_session_id = Some("first".to_owned());
    hooked.native_identity_ordering = Some(ordered_in("runtime-identity"));
    import_worker_identities(&mut hooked, &switch_snapshot(Some("other"), None))
        .expect("the accepted hook report supersedes the launch claim");
    assert_eq!(hooked.info.native_session_id.as_deref(), Some("first"));

    // A same-generation key for another process cannot overrule the
    // verified launch process's first claim of a hook runtime.
    let mut foreign = hooked;
    let ordering = foreign
        .native_identity_ordering
        .as_mut()
        .expect("same-generation ordering");
    ordering.pid = 51;
    ordering.pid_start_identity = 510;
    assert_eq!(
        import_worker_identities(&mut foreign, &switch_snapshot(Some("other"), None))
            .expect_err("foreign ordering cannot supersede the hook launch claim"),
        "launch_identity_reference_mismatch"
    );
    assert_eq!(foreign.info.native_session_id.as_deref(), Some("first"));
}

#[test]
fn a_hook_active_claim_without_a_journaled_reference_needs_launch_proof_and_order() {
    let mut record = identity_record();
    let current = switch_snapshot(Some("first"), Some((50, 5, "switched")));
    import_worker_identities(&mut record, &current).expect("verified hook switch");
    assert_eq!(record.info.native_session_id.as_deref(), Some("switched"));
    assert_eq!(
        record
            .native_identity_ordering
            .as_ref()
            .and_then(|ordering| ordering.worker_sequence),
        Some(5)
    );

    let stale = switch_snapshot(Some("first"), Some((50, 4, "stale")));
    import_worker_identities(&mut record, &stale).expect("stale claim is ignored");
    assert_eq!(record.info.native_session_id.as_deref(), Some("switched"));

    let nested = switch_snapshot(Some("first"), Some((51, 6, "nested")));
    import_worker_identities(&mut record, &nested).expect("nested claim is not a native ref");
    assert_eq!(record.info.native_session_id.as_deref(), Some("switched"));
}

#[test]
fn the_active_identity_of_the_launch_process_replaces_the_reference_in_sequence_order() {
    let mut record = assigned_record("assigned-ref");
    let claim = switch_snapshot(Some("assigned-ref"), Some((50, 9, "cleared-ref")));

    import_worker_identities(&mut record, &claim).expect("import the switch");

    assert_eq!(
        record.info.native_session_id.as_deref(),
        Some("cleared-ref")
    );
    assert_eq!(
        record
            .recovery
            .as_ref()
            .and_then(|binding| binding.native_session_id.as_deref()),
        Some("cleared-ref")
    );
    assert_eq!(provenance_of(&record), NativeReferenceProvenance::Reported);
    assert_eq!(
        record.native_identity_ordering,
        Some(NativeIdentityOrdering {
            worker_instance_id: "runtime-identity".to_owned(),
            pid: 50,
            pid_start_identity: 500,
            sequence: None,
            worker_sequence: Some(9),
        })
    );

    // The worker still holds its first launch claim; re-importing the same
    // snapshot is neither a conflict nor a change.
    let before = record.clone();
    import_worker_identities(&mut record, &claim).expect("the same snapshot stays applied");
    assert_eq!(record.info.native_session_id, before.info.native_session_id);
    assert_eq!(
        record.native_identity_ordering,
        before.native_identity_ordering
    );

    let stale = switch_snapshot(Some("assigned-ref"), Some((50, 8, "older-ref")));
    import_worker_identities(&mut record, &stale).expect("import a stale claim");
    assert_eq!(
        record.info.native_session_id.as_deref(),
        Some("cleared-ref"),
        "a lower sequence never replaces a newer reference"
    );

    let newer = switch_snapshot(Some("assigned-ref"), Some((50, 10, "newest-ref")));
    import_worker_identities(&mut record, &newer).expect("import a newer claim");
    assert_eq!(record.info.native_session_id.as_deref(), Some("newest-ref"));
}

#[test]
fn a_recovered_generations_first_report_with_sequence_zero_is_admitted() {
    // A recovered runtime keeps its reported reference and holds no key of
    // the new generation: its first worker report is numbered 0.
    let mut record = assigned_record("assigned-ref");
    record
        .recovery
        .as_mut()
        .expect("recovery binding")
        .native_reference_provenance = NativeReferenceProvenance::Reported;
    let mut snapshot = switch_snapshot(Some("launch-ref"), None);
    snapshot.native_reference = Some(pohunek_worker_protocol::ReportedNativeReference {
        provider: "codex".to_owned(),
        process: ProcessIdentity {
            pid: 50,
            start_identity: 500,
        },
        sequence: 0,
        reference_kind: "id".to_owned(),
        native_reference: "first-report".to_owned(),
    });

    super::import_native_reference(&mut record, &snapshot);
    import_worker_identities(&mut record, &snapshot).expect("import the launch claim");

    assert_eq!(
        record.info.native_session_id.as_deref(),
        Some("first-report")
    );
    assert_eq!(
        record
            .native_identity_ordering
            .as_ref()
            .map(|ordering| ordering.worker_sequence),
        Some(Some(0)),
        "only the accepted report sets the worker mark"
    );
}

#[test]
fn the_verified_launch_process_below_a_wrapper_is_the_process_whose_switches_count() {
    // The worker designates the provider process below a wrapper; the
    // wrapper stays the root child.
    let wrapped = |active_pid: u32| {
        let mut snapshot =
            switch_snapshot(Some("assigned-ref"), Some((active_pid, 9, "cleared-ref")));
        snapshot
            .launch_identity
            .as_mut()
            .expect("launch claim")
            .process = ProcessIdentity {
            pid: 55,
            start_identity: 550,
        };
        snapshot
    };
    let mut record = assigned_record("assigned-ref");
    import_worker_identities(&mut record, &wrapped(55)).expect("import the switch");
    assert_eq!(
        record.info.native_session_id.as_deref(),
        Some("cleared-ref")
    );

    for (name, pid) in [("the wrapper", 50), ("another nested agent", 60)] {
        let mut record = assigned_record("assigned-ref");
        import_worker_identities(&mut record, &wrapped(pid)).expect("import the claim");
        assert_eq!(
            record.info.native_session_id.as_deref(),
            Some("assigned-ref"),
            "{name} is not the verified launch process"
        );
    }
}

#[test]
fn a_stale_writer_never_demotes_a_newer_reference_of_the_other_transport() {
    let ordered = |sequence: u64, worker_sequence: Option<u64>, reference: &str| {
        let mut record = identity_record();
        record.native_identity_ordering = Some(NativeIdentityOrdering {
            worker_instance_id: "runtime-identity".to_owned(),
            pid: 50,
            pid_start_identity: 500,
            sequence: Some(sequence),
            worker_sequence,
        });
        record.info.native_session_id = Some(reference.to_owned());
        record
            .recovery
            .as_mut()
            .expect("recovery binding")
            .native_session_id = Some(reference.to_owned());
        record
    };
    // The store accepted a worker claim after the public report the
    // writer's record was built from: the writer is behind in the worker
    // domain and not ahead in the public one.
    let durable = ordered(5, Some(900), "worker-conversation");
    let mut stale = ordered(5, None, "public-conversation");
    crate::store::preserve_newer_native_identity(&durable, &mut stale);
    assert_eq!(
        stale.info.native_session_id.as_deref(),
        Some("worker-conversation")
    );
    assert_eq!(
        stale.native_identity_ordering,
        durable.native_identity_ordering
    );

    // A writer that accepted a newer public report keeps its reference and
    // inherits the worker mark, so a late public report numbered like the
    // old one is still stale.
    let mut newer = ordered(6, None, "newer-public-conversation");
    crate::store::preserve_newer_native_identity(&durable, &mut newer);
    assert_eq!(
        newer.info.native_session_id.as_deref(),
        Some("newer-public-conversation")
    );
    let merged = newer.native_identity_ordering.expect("merged ordering");
    assert_eq!(
        (merged.sequence, merged.worker_sequence),
        (Some(6), Some(900))
    );
    assert!(!merged.admits("runtime-identity", crate::store::ReportTransport::Public, 5));
    assert!(!merged.admits(
        "runtime-identity",
        crate::store::ReportTransport::Worker,
        900
    ));
}

#[test]
fn report_sequences_are_compared_within_their_own_transport_only() {
    use crate::store::ReportTransport::{Public, Worker};
    let mut ordering = NativeIdentityOrdering::accepting(None, "gen", 1, 2, Worker, 5_000_000);
    assert!(!ordering.admits("gen", Worker, 5_000_000));
    assert!(ordering.admits("gen", Worker, 5_000_001));
    assert!(
        ordering.admits("gen", Public, 7),
        "a public sequence is not older than a worker clock"
    );
    assert!(
        ordering.admits("other-gen", Worker, 1),
        "a new generation restarts"
    );

    ordering = NativeIdentityOrdering::accepting(Some(&ordering), "gen", 1, 2, Public, 7);
    assert_eq!(
        (ordering.sequence, ordering.worker_sequence),
        (Some(7), Some(5_000_000))
    );
    assert!(!ordering.admits("gen", Public, 7));
    assert!(
        !ordering.admits("gen", Worker, 5_000_000),
        "an accepted public report keeps the worker mark: the old claim is not newer"
    );
    // A worker claim leaves the public mark absent, not at zero, so the
    // first public report of any number is admitted.
    let worker_only = NativeIdentityOrdering::accepting(None, "gen", 1, 2, Worker, 9);
    assert_eq!(worker_only.sequence, None);
    assert!(worker_only.admits("gen", Public, 0));
    let fresh = NativeIdentityOrdering::accepting(Some(&ordering), "next", 1, 2, Public, 3);
    assert_eq!((fresh.sequence, fresh.worker_sequence), (Some(3), None));
}

#[test]
fn an_active_identity_that_is_not_the_launch_process_never_replaces_the_reference() {
    // A nested process, another runtime's claim and a runtime whose
    // reference comes from a hook all leave the stored reference alone.
    let nested = switch_snapshot(None, Some((60, 9, "nested-ref")));
    let mut other_provider = switch_snapshot(None, Some((50, 9, "claude-ref")));
    other_provider
        .active_identity
        .as_mut()
        .expect("active identity")
        .provider = "claude".to_owned();
    for (name, snapshot) in [("nested", nested), ("other provider", other_provider)] {
        let mut record = assigned_record("assigned-ref");
        import_worker_identities(&mut record, &snapshot).expect("import the claim");
        assert_eq!(
            record.info.native_session_id.as_deref(),
            Some("assigned-ref"),
            "{name}"
        );
        assert_eq!(
            provenance_of(&record),
            NativeReferenceProvenance::Assigned,
            "{name}"
        );
        assert!(record.native_identity_ordering.is_none(), "{name}");
    }

    let mut hooked = identity_record();
    import_worker_identities(
        &mut hooked,
        &switch_snapshot(None, Some((50, 9, "hook-ref"))),
    )
    .expect("import the claim");
    assert_eq!(
        hooked.info.native_session_id, None,
        "a hook runtime keeps its import rules"
    );
}

#[test]
fn a_resume_projection_naming_the_assigned_value_loses_to_the_reported_record() {
    // The session record commits before the resume projection, so a crash
    // between them leaves the projection on the replaced assigned value.
    let mut record = assigned_record("assigned-ref");
    import_worker_identities(&mut record, &switch_snapshot(Some("reported-ref"), None))
        .expect("supersede the assigned reference");
    let mut stale = record.recovery.clone().expect("recovery binding");
    stale.native_session_id = Some("assigned-ref".to_owned());
    stale.native_reference_provenance = NativeReferenceProvenance::Assigned;

    merge_persisted_recovery(&mut record, stale).expect("the record wins");

    assert_eq!(
        record.info.native_session_id.as_deref(),
        Some("reported-ref")
    );
    assert_eq!(
        record
            .recovery
            .as_ref()
            .and_then(|binding| binding.native_session_id.as_deref()),
        Some("reported-ref")
    );
    assert_eq!(provenance_of(&record), NativeReferenceProvenance::Reported);

    // Without an ordering key neither side is newer, so two values that
    // disagree stay a conflict.
    record.native_identity_ordering = None;
    let mut conflicting = record.recovery.clone().expect("recovery binding");
    conflicting.native_session_id = Some("another-ref".to_owned());
    assert_eq!(
        merge_persisted_recovery(&mut record, conflicting).expect_err("reported values must agree"),
        "resume_binding_reference_mismatch"
    );
}

#[test]
fn equal_native_ordering_fills_only_missing_durable_reference() {
    let root = temp_root();
    let store = Store::new(root.join("metadata.jsonl"));
    let mut existing = identity_record();
    existing.native_identity_ordering = Some(NativeIdentityOrdering {
        worker_instance_id: "runtime-identity".to_owned(),
        pid: 50,
        pid_start_identity: 500,
        sequence: Some(7),
        worker_sequence: None,
    });
    assert_eq!(
        store.record_session(&existing).expect("seed session"),
        SessionWriteOutcome::Applied
    );

    let mut merged = existing;
    merged.info.native_session_id = Some("native-from-binding".to_owned());
    merged
        .recovery
        .as_mut()
        .expect("recovery")
        .native_session_id = Some("native-from-binding".to_owned());
    assert_eq!(
        store
            .record_session(&merged)
            .expect("fill missing native reference"),
        SessionWriteOutcome::Applied
    );
    let committed = store
        .load_sessions()
        .expect("load committed session")
        .pop()
        .expect("committed session");
    assert_eq!(
        committed.info.native_session_id.as_deref(),
        Some("native-from-binding")
    );
    assert_eq!(
        committed
            .recovery
            .and_then(|binding| binding.native_session_id),
        Some("native-from-binding".to_owned())
    );
}

#[test]
fn equal_native_ordering_preserves_conflicting_durable_reference() {
    let root = temp_root();
    let store = Store::new(root.join("metadata.jsonl"));
    let mut existing = identity_record();
    existing.native_identity_ordering = Some(NativeIdentityOrdering {
        worker_instance_id: "runtime-identity".to_owned(),
        pid: 50,
        pid_start_identity: 500,
        sequence: Some(7),
        worker_sequence: None,
    });
    existing.info.native_session_id = Some("native-authoritative".to_owned());
    existing
        .recovery
        .as_mut()
        .expect("recovery")
        .native_session_id = Some("native-authoritative".to_owned());
    store.record_session(&existing).expect("seed session");

    let mut conflicting = existing;
    conflicting.info.native_session_id = Some("native-conflict".to_owned());
    conflicting
        .recovery
        .as_mut()
        .expect("recovery")
        .native_session_id = Some("native-conflict".to_owned());
    store
        .record_session(&conflicting)
        .expect("reject equal-sequence conflict by preservation");
    let committed = store
        .load_sessions()
        .expect("load committed session")
        .pop()
        .expect("committed session");
    assert_eq!(
        committed.info.native_session_id.as_deref(),
        Some("native-authoritative")
    );
    assert_eq!(
        committed
            .recovery
            .and_then(|binding| binding.native_session_id),
        Some("native-authoritative".to_owned())
    );
}

#[test]
fn runtime_record_identity_authorizes_reconciliation_normalization() {
    let root = temp_root();
    let store = Store::new(root.join("metadata.jsonl"));
    let mut inconsistent = identity_record();
    inconsistent.runtime.worker_instance_id = Some("runtime-journal".to_owned());
    store
        .record_session(&inconsistent)
        .expect("seed denormalized runtime mismatch");

    let mut normalized = inconsistent;
    normalized
        .info
        .runtime
        .as_mut()
        .expect("runtime info")
        .worker_instance_id = Some("runtime-journal".to_owned());
    normalized.info.state = SessionState::Done;
    normalized.runtime.state = RuntimeState::Terminal;
    assert_eq!(
        store
            .record_session(&normalized)
            .expect("normalize from authoritative runtime record"),
        SessionWriteOutcome::Applied
    );
    let committed = store
        .load_sessions()
        .expect("load normalized session")
        .pop()
        .expect("normalized session");
    assert_eq!(committed.info.state, SessionState::Done);
    assert_eq!(
        committed
            .info
            .runtime
            .and_then(|runtime| runtime.worker_instance_id),
        Some("runtime-journal".to_owned())
    );
}

#[tokio::test]
async fn legacy_record_without_capabilities_stays_fail_closed_after_restart() {
    let root = temp_root();
    let store_path = root.join("data/metadata.jsonl");
    let mut record = identity_record();
    record.info.agent = "claude".to_owned();
    record.info.agent_base = RuntimeRef::claude();
    record.info.native_session_id = Some("legacy-native".to_owned());
    let recovery = record.recovery.as_mut().expect("recovery binding");
    recovery.agent = "claude".to_owned();
    recovery.agent_base = RuntimeRef::claude();
    recovery.native_session_id = Some("legacy-native".to_owned());
    recovery.program = "claude".to_owned();
    recovery.native_launch = Some(test_native_launch(SessionRefKind::Id));
    Store::new(store_path.clone())
        .record_session(&record)
        .expect("persist pre-migration record shape");

    let line = std::fs::read_to_string(&store_path).expect("read stored record");
    let mut value: serde_json::Value = serde_json::from_str(line.trim()).expect("parse record");
    let recovery = value
        .get_mut("recovery")
        .and_then(serde_json::Value::as_object_mut)
        .expect("serialized recovery object");
    recovery.remove("native_launch");
    value
        .get_mut("info")
        .and_then(serde_json::Value::as_object_mut)
        .expect("serialized session info")
        .remove("capabilities");
    let legacy = format!(
        "{}\n",
        serde_json::to_string(&value).expect("serialize legacy record")
    );
    std::fs::write(&store_path, legacy).expect("write legacy record");

    // The unpinned record is served by a built-in Claude only, as the
    // daemon that wrote it compiled one in.
    let registry = SessionRegistry::new_with_runtimes(
        SessionRegistryConfig {
            shell_command: hermetic_shell(),
            store_path: Some(store_path),
            worker_runtime_root: Some(root.join("runtime")),
            ..SessionRegistryConfig::default()
        },
        crate::agent::host::fixture::compiled_in_host(),
    );
    Box::pin(registry.reconcile_workers())
        .await
        .expect("rehydrate legacy record");

    let resume_error = registry
        .resume(&SessionId("s-identity".to_owned()))
        .await
        .expect_err("legacy session capabilities must not infer current resume support");
    assert_eq!(resume_error.code, "agent_not_resumable");
    assert_eq!(registry.list().await.len(), 1);
}

/// Store written by the v0.33.1 daemon for a session whose native launch
/// spec was lost (see `store/fixtures/v0.33.1-damaged`).
const V0_33_1_DAMAGED_STORE: &str =
    include_str!("../../store/fixtures/v0.33.1-damaged/metadata.jsonl");

/// Migrates `store` content for agent `agent`, then rehydrates it into a
/// registry whose agent profiles come from `profiles` (name, TOML body).
async fn rehydrate_damaged_store(
    agent: &str,
    profiles: &[(&str, &str)],
) -> (SessionRegistry, crate::test_support::ScopedDir) {
    let root = temp_root();
    let data = root.join("data");
    create_private_dir(&data);
    let store_path = data.join("metadata.jsonl");
    std::fs::write(
        &store_path,
        V0_33_1_DAMAGED_STORE.replace("\"agent\":\"claude\"", &format!("\"agent\":\"{agent}\"")),
    )
    .expect("write damaged store");
    std::fs::set_permissions(&store_path, std::fs::Permissions::from_mode(0o600))
        .expect("private store");
    let agents = root.join("agents");
    std::fs::create_dir_all(&agents).expect("agents dir");
    for (name, body) in profiles {
        std::fs::write(agents.join(format!("{name}.toml")), body).expect("write profile");
    }
    crate::store::migrate_at_startup(&store_path).expect("migrate the damaged store");

    // The v0.33.1 record is unpinned: it is served by a built-in Claude
    // only, as the daemon that wrote it compiled one in.
    let registry = SessionRegistry::new_with_runtimes(
        SessionRegistryConfig {
            shell_command: hermetic_shell(),
            store_path: Some(store_path),
            agents_dir: Some(agents),
            worker_runtime_root: Some(root.join("runtime")),
            ..SessionRegistryConfig::default()
        },
        crate::agent::host::fixture::compiled_in_host(),
    );
    Box::pin(registry.reconcile_workers())
        .await
        .expect("rehydrate damaged store");
    (registry, root)
}

#[tokio::test]
async fn a_damaged_built_in_session_is_listed_as_recoverable_and_stays_lost() {
    let (registry, _root) = rehydrate_damaged_store("claude", &[]).await;

    let sessions = registry.list().await;
    assert_eq!(sessions.len(), 1);
    let session = &sessions[0];
    assert!(session.capabilities.resume, "{session:?}");
    assert!(session.warnings.is_empty(), "{:?}", session.warnings);
    assert_ne!(
        session.runtime.as_ref().map(|runtime| runtime.state),
        Some(RuntimeState::Live),
        "startup never resumes a lost record"
    );
}

#[tokio::test]
async fn a_damaged_profile_session_is_repaired_through_the_registry() {
    let (registry, _root) = rehydrate_damaged_store(
        "work",
        &[("work", "base = \"claude\"\nprogram = \"claude\"\n")],
    )
    .await;

    let sessions = registry.list().await;
    assert_eq!(sessions.len(), 1);
    let session = &sessions[0];
    assert!(session.capabilities.resume, "{session:?}");
    assert!(session.warnings.is_empty(), "{:?}", session.warnings);
    assert_ne!(
        session.runtime.as_ref().map(|runtime| runtime.state),
        Some(RuntimeState::Live),
        "startup never resumes a lost record"
    );
}

#[tokio::test]
async fn an_unrepairable_damaged_session_lists_a_recovery_warning_and_is_not_resumed() {
    let cases: [(&str, &[(&str, &str)]); 2] = [
        ("deleted-profile", &[]),
        (
            "no-resume-profile",
            &[(
                "no-resume-profile",
                "base = \"claude\"\nprogram = \"claude\"\n[resume]\nresumable = false\n",
            )],
        ),
    ];
    for (agent, profiles) in cases {
        let (registry, _root) = rehydrate_damaged_store(agent, profiles).await;

        let sessions = registry.list().await;
        assert_eq!(sessions.len(), 1, "{agent}: the session stays listed");
        let session = &sessions[0];
        assert!(!session.capabilities.resume, "{agent}");
        let warning = session
            .warnings
            .iter()
            .find(|warning| warning.kind == protocol::SessionWarningKind::NativeRecovery)
            .unwrap_or_else(|| panic!("{agent}: no native recovery warning: {session:?}"));
        assert!(
            warning
                .message
                .contains("Start a new session and resume the native conversation"),
            "{agent}: {}",
            warning.message
        );
        assert_eq!(
            warning.detail.as_deref(),
            Some("native session id: native-fixture-2"),
            "{agent}"
        );
        let error = registry
            .resume(&SessionId("s-fixture-session".to_owned()))
            .await
            .expect_err("an unrepairable session is never resumed");
        assert_eq!(error.code, "agent_not_resumable", "{agent}");
    }
}

fn identity_snapshot(native_launch: &str) -> InspectSnapshot {
    InspectSnapshot {
        session_id: WorkerSessionId::new("s-identity").expect("session id"),
        worker_id: WorkerId::new("worker-identity").expect("worker id"),
        worker_instance_id: Some(WorkerInstanceId::new("runtime-identity").expect("runtime id")),
        phase: WorkerRuntimePhase::Running,
        worker_process: ProcessIdentity {
            pid: 40,
            start_identity: 400,
        },
        child_process: Some(ProcessIdentity {
            pid: 50,
            start_identity: 500,
        }),
        dimensions: Some(Dimensions::new(80, 24).expect("dimensions")),
        history_start_offset: 0,
        next_offset: 0,
        exit: None,
        launch_identity: Some(ReportedLaunchIdentity {
            provider: "codex".to_owned(),
            process: ProcessIdentity {
                pid: 50,
                start_identity: 500,
            },
            reference_kind: "id".to_owned(),
            native_reference: native_launch.to_owned(),
        }),
        active_identity: Some(ActiveIdentityClaim {
            provider: "claude".to_owned(),
            process: ProcessIdentity {
                pid: 60,
                start_identity: 600,
            },
            sequence: 7,
            expires_at: (OffsetDateTime::now_utc() + time::Duration::seconds(30))
                .format(&Rfc3339)
                .expect("format expiry"),
            reference_kind: Some("id".to_owned()),
            native_reference: Some("nested-native".to_owned()),
            agent: None,
            origin: None,
            reported_session: None,
        }),
        active_identity_release: None,
        native_reference: None,
        subagents: Vec::new(),
        hook_schema: Some("identity-subagent-v1".to_owned()),
        background: None,
        active_identity_revision: None,
        prompt_accepted_sequence: None,
        drains_streams_on_terminal_ack: false,
        placement: None,
    }
}

#[test]
fn worker_subagents_map_to_public_state_without_provider_payloads() {
    let mut snapshot = identity_snapshot("launch-native");
    snapshot.subagents.push(SubagentSnapshot {
        id: "child-finished".to_owned(),
        parent_id: None,
        provider: "codex".to_owned(),
        agent_type: None,
        phase: SubagentPhase::Completed,
        revision: 6,
        started_at_ms: 200,
        updated_at_ms: 210,
        finished_at_ms: Some(210),
    });
    snapshot.subagents.push(SubagentSnapshot {
        id: "child-1".to_owned(),
        parent_id: Some("parent-1".to_owned()),
        provider: "claude".to_owned(),
        agent_type: Some("Explore".to_owned()),
        phase: SubagentPhase::Running,
        revision: 7,
        started_at_ms: 100,
        updated_at_ms: 110,
        finished_at_ms: None,
    });

    let mapped = import_worker_subagents(&snapshot).expect("valid subagent snapshot");

    assert_eq!(mapped.len(), 2);
    assert_eq!(mapped[0].id, "child-1");
    assert_eq!(mapped[0].provider, RuntimeRef::claude());
    assert_eq!(mapped[0].activity, Some(AgentActivity::Working));
    assert_eq!(mapped[0].revision, protocol::SubagentRevision::new(7));
}

/// Installs a package whose descriptor names only `[integration] handler`
/// and returns the pin a session of it froze plus a registry serving it.
fn pre_schema_package_registry() -> (SessionRegistry, crate::agent::host::LaunchPin) {
    use package::registry::{
        InstallRequest, PackageProvenance, PackageSource as InstallSource,
        Registry as PackageRegistry,
    };
    use package::{build_archive, read_archive, ArchiveEntry, Limits};
    use protocol::{BindingProvenance, LaunchBinding, PackageId, PackageIdentity, PackageVersion};

    let descriptor = r#"schema = 1
id = "acme.agent"
version = "1.0.0"
runtime_api = 1

[runtime]
id = "acme"
name = "Acme"
program = "acme-agent"
args = []
detect_manifest = "detect.toml"

[input]
bracketed_paste = false
submit_delay_ms = 0
text_policy = "unrestricted"

[resume]
supported = true
reference_kind = "id"
args = ["--session", "{reference}"]

[fork]
supported = false

[native_reference]
strategy = "hook"

[integration]
handler = "codex-hook-v1"
"#;
    let entries = [
            ArchiveEntry {
                path: "runtime.toml".to_owned(),
                contents: descriptor.as_bytes().to_vec(),
                executable: false,
            },
            ArchiveEntry {
                path: "detect.toml".to_owned(),
                contents: b"[[rules]]\nid = \"idle\"\nstate = \"idle\"\npriority = 100\nregion = \"whole_recent\"\nany = [{ contains = \"ready\" }]\n".to_vec(),
                executable: false,
            },
        ];
    let bytes = build_archive(&entries, &Limits::DEFAULT).expect("archive");
    let digest = read_archive(&bytes, &Limits::DEFAULT)
        .expect("reads")
        .digest()
        .clone();
    let identity = PackageIdentity {
        id: PackageId::parse("acme.agent").expect("package id"),
        version: PackageVersion::parse("1.0.0").expect("version"),
    };
    let root = crate::test_support::thread_scoped_dir("pre-schema-");
    let plugins = root.join("plugins");
    PackageRegistry::open_at(&plugins, Limits::DEFAULT)
        .expect("registry")
        .install(&InstallRequest {
            archive: &bytes,
            expected: &digest,
            identity: identity.clone(),
            source: InstallSource::ExplicitDigest,
            provenance: PackageProvenance::Local,
            enabled: true,
            select: true,
            installed_at_unix_seconds: 1_700_000_000,
        })
        .expect("install");
    let host = crate::agent::host::RuntimeHost::with_packages(
        crate::agent::host::BuiltinSource::new("/bin/sh"),
        crate::agent::host::PackageSource::new(
            crate::agent::host::PackageStore::open(&plugins).expect("store"),
        ),
    )
    .expect("host");
    let registry = SessionRegistry::new_with_runtimes(
        SessionRegistryConfig {
            shell_command: hermetic_shell(),
            ..SessionRegistryConfig::default()
        },
        host,
    );
    let pin = crate::agent::host::LaunchPin::Pinned(Box::new(LaunchBinding {
        runtime_id: protocol::RuntimeId::parse("acme").expect("runtime id"),
        provenance: BindingProvenance::Package {
            package: identity,
            package_digest: digest,
        },
    }));
    (registry, pin)
}

#[tokio::test]
async fn a_schemaless_worker_of_a_pre_schema_package_pin_is_reprojected_not_refused() {
    let (registry, pin) = pre_schema_package_registry();
    let mut record = identity_record();
    record.info.agent = "acme".to_owned();
    record.info.agent_base = RuntimeRef::from_wire("acme");
    record
        .recovery
        .as_mut()
        .expect("recovery binding")
        .launch_binding = pin;
    let mut snapshot = identity_snapshot("launch-native");
    snapshot.hook_schema = None;
    snapshot.launch_identity = None;
    snapshot.subagents.push(SubagentSnapshot {
        id: "child".to_owned(),
        parent_id: None,
        provider: "codex".to_owned(),
        agent_type: None,
        phase: SubagentPhase::Running,
        revision: 1,
        started_at_ms: 1,
        updated_at_ms: 1,
        finished_at_ms: None,
    });

    let projected = InspectSnapshot {
        hook_schema: registry.effective_hook_schema_id(&record, &snapshot),
        ..snapshot
    };

    assert_eq!(
        projected.hook_schema.as_deref(),
        Some("identity-subagent-v1")
    );
    import_worker_identities(&mut record, &projected)
        .expect("the nested active identity is admitted");
    assert_eq!(record.info.active_agent.as_deref(), Some("claude"));
    assert_eq!(
        import_worker_subagents(&projected)
            .expect("the subagent is admitted")
            .len(),
        1
    );
}

#[test]
fn worker_claims_are_validated_with_the_snapshot_hook_schema() {
    let mut record = identity_record();
    let mut snapshot = identity_snapshot("launch-native");

    snapshot.hook_schema = Some("identity-v1".to_owned());
    import_worker_identities(&mut record, &snapshot)
        .expect("the identity schema admits the nested provider");

    snapshot.hook_schema = None;
    assert_eq!(
        import_worker_identities(&mut identity_record(), &snapshot)
            .expect_err("a runtime without a schema admits no claim"),
        "active_identity_provider_invalid"
    );

    snapshot.hook_schema = Some("identity-v9".to_owned());
    assert_eq!(
        import_worker_identities(&mut identity_record(), &snapshot)
            .expect_err("an unknown schema id is refused"),
        "hook_schema_unknown"
    );
}

#[test]
fn subagent_providers_follow_the_snapshot_hook_schema() {
    let subagent = |provider: &str| SubagentSnapshot {
        id: "child".to_owned(),
        parent_id: None,
        provider: provider.to_owned(),
        agent_type: None,
        phase: SubagentPhase::Running,
        revision: 1,
        started_at_ms: 1,
        updated_at_ms: 1,
        finished_at_ms: None,
    };
    let mut snapshot = identity_snapshot("launch-native");
    snapshot.subagents.push(subagent("codex"));

    snapshot.hook_schema = Some("identity-v1".to_owned());
    assert_eq!(
        import_worker_subagents(&snapshot).expect_err("identity schema has no subagents"),
        "subagent_provider_invalid"
    );
    snapshot.hook_schema = None;
    assert_eq!(
        import_worker_subagents(&snapshot).expect_err("no schema admits no subagents"),
        "subagent_provider_invalid"
    );
    snapshot.hook_schema = Some("identity-subagent-v1".to_owned());
    assert_eq!(
        import_worker_subagents(&snapshot).expect("admitted").len(),
        1
    );

    snapshot.subagents = vec![subagent("hermes")];
    assert_eq!(
        import_worker_subagents(&snapshot).expect_err("hermes reports no subagents"),
        "subagent_provider_invalid"
    );
    snapshot.subagents.clear();
    snapshot.hook_schema = None;
    assert!(import_worker_subagents(&snapshot)
        .expect("an empty collection needs no schema")
        .is_empty());
}

#[tokio::test]
async fn a_journaled_hook_schema_wins_over_the_schema_of_the_pinned_runtime() {
    let (registry, pin) = pre_schema_package_registry();
    let mut record = identity_record();
    record.info.agent = "acme".to_owned();
    record.info.agent_base = RuntimeRef::from_wire("acme");
    record
        .recovery
        .as_mut()
        .expect("recovery binding")
        .launch_binding = pin;
    let mut snapshot = identity_snapshot("launch-native");
    snapshot.launch_identity = None;
    snapshot.subagents.push(SubagentSnapshot {
        id: "child".to_owned(),
        parent_id: None,
        provider: "codex".to_owned(),
        agent_type: None,
        phase: SubagentPhase::Running,
        revision: 1,
        started_at_ms: 1,
        updated_at_ms: 1,
        finished_at_ms: None,
    });

    snapshot.hook_schema = None;
    assert_eq!(
        registry
            .effective_hook_schema_id(&record, &snapshot)
            .as_deref(),
        Some("identity-subagent-v1"),
        "the pin's schema applies to a worker that journaled none"
    );

    snapshot.hook_schema = Some("identity-v1".to_owned());
    let effective = registry.effective_hook_schema_id(&record, &snapshot);
    assert_eq!(
        effective.as_deref(),
        Some("identity-v1"),
        "the schema the worker journaled outranks the pinned one"
    );
    let projected = InspectSnapshot {
        hook_schema: effective,
        ..snapshot
    };
    assert_eq!(
        import_worker_subagents(&projected)
            .expect_err("the journaled identity schema has no subagent surface"),
        "subagent_provider_invalid"
    );
}

#[test]
fn subagent_claim_fields_and_outcomes_follow_the_snapshot_hook_schema() {
    use pohunek_worker_protocol::{HookSchema, SubagentSequence};

    static BASE: HookSchema = HookSchema {
        id: "fields-test",
        handlers: &[],
        identity_providers: &[],
        subagent_providers: &["codex"],
        prompt_providers: &[],
        actions: &[
            pohunek_worker_protocol::HookAction::SubagentStart,
            pohunek_worker_protocol::HookAction::SubagentStop,
        ],
        reference_kinds: &[],
        ancestry: AncestryMatcher::ManagedPtyDescendant,
        launch_process: pohunek_worker_protocol::LaunchProcess::NamedForProvider,
        nested_active: true,
        subagent_fields: &[],
        subagent_sequence: Some(SubagentSequence::StopAfterStart),
        stop_requires_start: &[],
        turn_stop_providers: &[],
    };
    static WITH_FIELDS: HookSchema = HookSchema {
        subagent_fields: &[SubagentField::ParentId, SubagentField::AgentType],
        ..BASE
    };
    static WITH_OUTCOME: HookSchema = HookSchema {
        subagent_fields: &[SubagentField::Outcome],
        ..BASE
    };
    static UNORDERED: HookSchema = HookSchema {
        subagent_sequence: None,
        subagent_fields: &[
            SubagentField::ParentId,
            SubagentField::AgentType,
            SubagentField::Outcome,
        ],
        ..BASE
    };
    let subagent = |parent: Option<&str>, kind: Option<&str>, phase: SubagentPhase| {
        vec![SubagentSnapshot {
            id: "child".to_owned(),
            parent_id: parent.map(str::to_owned),
            provider: "codex".to_owned(),
            agent_type: kind.map(str::to_owned),
            phase,
            revision: 1,
            started_at_ms: 1,
            updated_at_ms: 1,
            finished_at_ms: None,
        }]
    };
    let plain = subagent(None, None, SubagentPhase::Completed);
    let parented = subagent(Some("parent"), None, SubagentPhase::Running);
    let typed = subagent(None, Some("Explore"), SubagentPhase::Running);
    let failed = subagent(None, None, SubagentPhase::Failed);
    let cancelled = subagent(None, None, SubagentPhase::Cancelled);
    let lost = subagent(None, None, SubagentPhase::Lost);

    for (claims, schema, expected) in [
        (&plain, &BASE, Ok(())),
        (&lost, &BASE, Ok(())),
        (&parented, &BASE, Err("subagent_field_invalid")),
        (&typed, &BASE, Err("subagent_field_invalid")),
        (&failed, &BASE, Err("subagent_field_invalid")),
        (&cancelled, &BASE, Err("subagent_field_invalid")),
        (&parented, &WITH_FIELDS, Ok(())),
        (&typed, &WITH_FIELDS, Ok(())),
        (&failed, &WITH_FIELDS, Err("subagent_field_invalid")),
        (&failed, &WITH_OUTCOME, Ok(())),
        (&cancelled, &WITH_OUTCOME, Ok(())),
        (&parented, &WITH_OUTCOME, Err("subagent_field_invalid")),
        (&plain, &UNORDERED, Err("subagent_sequence_rule_missing")),
        (&parented, &UNORDERED, Err("subagent_sequence_rule_missing")),
    ] {
        assert_eq!(
            map_worker_subagents(claims, Some(schema)).map(|_mapped| ()),
            expected,
            "{} {claims:?}",
            schema.id
        );
    }
    let shipped = pohunek_worker_protocol::hook_schema("identity-subagent-v1");
    for claims in [&plain, &parented, &typed, &failed, &cancelled, &lost] {
        map_worker_subagents(claims, shipped).expect("the shipped schema admits every field");
    }
}

#[test]
fn a_schema_without_nested_active_pins_snapshot_identities_to_the_launch_runtime() {
    use pohunek_worker_protocol::{HookAction, HookSchema};

    static PINNED: HookSchema = HookSchema {
        id: "pinned-test",
        handlers: &[],
        identity_providers: &["codex", "claude"],
        subagent_providers: &[],
        prompt_providers: &[],
        actions: &[HookAction::IdentityReport, HookAction::IdentityRelease],
        reference_kinds: &[
            pohunek_worker_protocol::ReferenceKind::Id,
            pohunek_worker_protocol::ReferenceKind::Path,
        ],
        ancestry: AncestryMatcher::ManagedPtyDescendant,
        launch_process: pohunek_worker_protocol::LaunchProcess::NamedForProvider,
        nested_active: false,
        subagent_fields: &[],
        subagent_sequence: None,
        stop_requires_start: &[],
        turn_stop_providers: &[],
    };
    static NESTED: HookSchema = HookSchema {
        nested_active: true,
        ..PINNED
    };

    // The record launched as codex; the snapshot's active identity is claude.
    let snapshot = identity_snapshot("launch-native");
    assert_eq!(
        apply_worker_identities_with(&mut identity_record(), &snapshot, Ok(Some(&PINNED)))
            .expect_err("a nested provider is not the launch runtime"),
        "active_identity_provider_invalid"
    );
    apply_worker_identities_with(&mut identity_record(), &snapshot, Ok(Some(&NESTED)))
        .expect("the same claim is admitted when the schema enables nesting");

    let mut own = identity_snapshot("launch-native");
    own.active_identity
        .as_mut()
        .expect("active identity")
        .provider = "codex".to_owned();
    apply_worker_identities_with(&mut identity_record(), &own, Ok(Some(&PINNED)))
        .expect("the launch runtime itself is always admitted");

    let mut release = identity_snapshot("launch-native");
    let active = release.active_identity.take().expect("active identity");
    release.active_identity_release = Some(ReleasedIdentityClaim {
        provider: active.provider,
        process: active.process,
        sequence: active.sequence + 1,
    });
    assert_eq!(
        apply_worker_identities_with(&mut identity_record(), &release, Ok(Some(&PINNED)))
            .expect_err("a nested provider cannot release"),
        "active_identity_release_provider_invalid"
    );
    apply_worker_identities_with(&mut identity_record(), &release, Ok(Some(&NESTED)))
        .expect("nesting admits the release");
}

#[test]
fn an_active_identity_reference_kind_outside_the_hook_schema_is_rejected() {
    use pohunek_worker_protocol::{HookAction, HookSchema, ReferenceKind};

    // Every shipped schema admits both kinds, so only a schema narrower
    // than the registry's reaches the reference-kind filter.
    static BOTH_KINDS: HookSchema = HookSchema {
        id: "reference-kinds-test",
        handlers: &[],
        identity_providers: &["codex", "claude"],
        subagent_providers: &[],
        prompt_providers: &[],
        actions: &[HookAction::IdentityReport],
        reference_kinds: &[ReferenceKind::Id, ReferenceKind::Path],
        ancestry: AncestryMatcher::ManagedPtyDescendant,
        launch_process: pohunek_worker_protocol::LaunchProcess::NamedForProvider,
        nested_active: true,
        subagent_fields: &[],
        subagent_sequence: None,
        stop_requires_start: &[],
        turn_stop_providers: &[],
    };
    static ID_ONLY: HookSchema = HookSchema {
        reference_kinds: &[ReferenceKind::Id],
        ..BOTH_KINDS
    };
    static PATH_ONLY: HookSchema = HookSchema {
        reference_kinds: &[ReferenceKind::Path],
        ..BOTH_KINDS
    };

    for (kind, reference, excluding) in [
        ("id", "nested-native", &PATH_ONLY),
        ("path", "/home/operator/.claude/nested.jsonl", &ID_ONLY),
    ] {
        let mut snapshot = identity_snapshot("launch-native");
        // Without a launch claim the active identity is the only input
        // that can change the record.
        snapshot.launch_identity = None;
        let claim = snapshot.active_identity.as_mut().expect("active identity");
        claim.reference_kind = Some(kind.to_owned());
        claim.native_reference = Some(reference.to_owned());

        let mut record = identity_record();
        let original = record.clone();
        assert_eq!(
            apply_worker_identities_with(&mut record, &snapshot, Ok(Some(excluding)))
                .map(|_projection| ()),
            Err("active_identity_reference_kind_invalid"),
            "{kind:?} is outside {:?}",
            excluding.reference_kinds
        );
        assert_eq!(
            record, original,
            "a rejected {kind:?} claim changes nothing"
        );

        apply_worker_identities_with(&mut record, &snapshot, Ok(Some(&BOTH_KINDS)))
            .unwrap_or_else(|reason| panic!("{kind:?} is admitted by both kinds: {reason}"));
        assert_eq!(record.info.active_agent.as_deref(), Some("claude"));
    }
}

#[tokio::test]
async fn a_durable_session_of_an_uninstalled_runtime_stays_listed_and_keeps_its_binding() {
    let root = temp_root();
    let data_dir = root.join("data");
    create_private_dir(&data_dir);
    let store_path = data_dir.join("metadata.jsonl");
    let store = Store::new(store_path.clone());
    let mut record = identity_record();
    let kind = RuntimeRef::from_wire("acme");
    record.info.agent = "acme".to_owned();
    record.info.agent_base = kind.clone();
    let recovery = record.recovery.as_mut().expect("recovery binding");
    recovery.agent = "acme".to_owned();
    recovery.agent_base = kind.clone();
    recovery.native_session_id = Some("native-acme".to_owned());
    store.record_session(&record).expect("persist inert record");
    let registry = empty_registry(&root, &root.join("runtime/workers"));

    Box::pin(registry.reconcile_workers())
        .await
        .expect("reconcile");

    let id = SessionId(record.session_id.clone());
    let listed = registry
        .inspect(&id)
        .await
        .expect("the session stays listed");
    assert_eq!(listed.agent_base, kind);
    let before = std::fs::read(&store_path).expect("read store");
    let refused = registry
        .resume(&id)
        .await
        .expect_err("an uninstalled runtime cannot be resumed");
    assert_eq!(refused.code, "runtime_not_installed");
    assert_eq!(
        std::fs::read(&store_path).expect("read store"),
        before,
        "a refused resume leaves the stored binding untouched"
    );
    let kept = store.load_sessions().expect("load sessions");
    assert_eq!(kept.len(), 1, "the inert session record is not dropped");
    assert_eq!(
        kept[0]
            .recovery
            .as_ref()
            .and_then(|binding| binding.native_session_id.as_deref()),
        Some("native-acme")
    );
}

/// Persists the inert record of runtime `acme`, which no definition backs,
/// and returns the registry after startup reconciliation.
async fn inert_registry(root: &Path) -> (SessionRegistry, Store, SessionId) {
    let data_dir = root.join("data");
    create_private_dir(&data_dir);
    let store = Store::new(data_dir.join("metadata.jsonl"));
    let mut record = identity_record();
    let kind = RuntimeRef::from_wire("acme");
    record.info.agent = "acme".to_owned();
    record.info.agent_base = kind.clone();
    let recovery = record.recovery.as_mut().expect("recovery binding");
    recovery.agent = "acme".to_owned();
    recovery.agent_base = kind;
    store.record_session(&record).expect("persist inert record");
    let registry = empty_registry(root, &root.join("runtime/workers"));
    Box::pin(registry.reconcile_workers())
        .await
        .expect("reconcile");
    (registry, store, SessionId(record.session_id))
}

#[tokio::test]
async fn an_inert_session_is_removed_without_its_runtime_and_releases_its_record() {
    let root = temp_root();
    let (registry, store, id) = inert_registry(&root).await;
    registry.inspect(&id).await.expect("the session is listed");

    let removed = registry
        .remove(&id)
        .await
        .expect("an uninstalled runtime does not block removal");

    assert!(removed.removed);
    registry
        .inspect(&id)
        .await
        .expect_err("the removed session is no longer listed");
    assert!(store.load_sessions().expect("load sessions").is_empty());
    assert!(store.load_resume().expect("load resume").is_empty());
}

#[tokio::test]
async fn an_inert_session_stays_unlaunchable_and_unwritable() {
    let root = temp_root();
    let (registry, store, id) = inert_registry(&root).await;
    let before = std::fs::read(root.join("data/metadata.jsonl")).expect("read store");

    let resume = registry.resume(&id).await.expect_err("resume is refused");
    assert_eq!(resume.code, "runtime_not_installed");
    let input = registry
        .input(protocol::SessionInputParams {
            session_id: id.clone(),
            text: "x".to_owned(),
            wait: None,
        })
        .await
        .expect_err("input is refused");
    assert_eq!(input.code, "runtime_not_installed");

    assert_eq!(
        std::fs::read(root.join("data/metadata.jsonl")).expect("read store"),
        before,
        "refused operations write nothing"
    );
    assert_eq!(store.load_sessions().expect("load sessions").len(), 1);
}

#[tokio::test]
async fn a_session_with_a_live_worker_and_an_uninstalled_runtime_is_stopped_then_removed() {
    let root = temp_root();
    let data_dir = root.join("data");
    create_private_dir(&data_dir);
    let registry = launching_registry(&root, &root.join("runtime/workers"));
    let created = registry
        .create(shell_params(&root))
        .await
        .expect("create a live session");
    registry
        .set_agent_base_for_test(&created.id, RuntimeRef::from_wire("acme"))
        .await;
    registry
        .input(protocol::SessionInputParams {
            session_id: created.id.clone(),
            text: "x".to_owned(),
            wait: None,
        })
        .await
        .expect_err("input to an uninstalled runtime is refused");

    let stopped = registry
        .stop(&created.id)
        .await
        .expect("the worker is stopped without its runtime definition");
    assert!(stopped.stopped);
    let removed = registry
        .remove(&created.id)
        .await
        .expect("the stopped session is removed");
    assert!(removed.removed);
    registry
        .inspect(&created.id)
        .await
        .expect_err("the removed session is gone");
}

/// A plain-shell `session.new` launched in `cwd`.
fn shell_params(cwd: &Path) -> SessionNewParams {
    SessionNewParams {
        client_request_id: None,
        name: None,
        agent: "shell".to_owned(),
        cwd: Some(cwd.to_path_buf()),
        cols: 80,
        rows: 24,
        project: None,
        repo: None,
        branch: None,
        base_branch: None,
        input: None,
        extended_input_ready_wait: None,
        branch_source: None,
        on_diverged: None,
        input_ack_timeout_ms: None,
        metadata: BTreeMap::new(),
        secret_env: protocol::SessionSecretEnv::default(),
        context_package_digest: None,
        fetch_ref: None,
        agent_options: std::collections::BTreeMap::new(),
        skip_repo_hooks: false,
    }
}

/// The WARN lines `logs` holds for `session`.
fn warn_lines(logs: &crate::runtime::lifecycle::tests::LogCapture, session: &str) -> Vec<String> {
    logs.text()
        .lines()
        .filter(|line| line.contains(" WARN ") && line.contains(&format!("session_id={session} ")))
        .map(ToOwned::to_owned)
        .collect()
}

/// Supervisor-aware reconciliation fixtures (RFC §15 supervision rows).
mod supervision {
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use pohunek_platform::supervisor::{
        DefinitionFacts, Error as SupervisorError, JobDefinition, Operation, ServiceId,
        ServiceObservation, ServiceState, Supervisor,
    };
    use pohunek_session_worker::{Journal, JournalRecord, RuntimePhase as JournalRuntimePhase};
    use protocol::{RuntimeInventoryStatus, RuntimeState, SessionId, SessionInfo};

    use super::super::super::supervision::{
        RUNTIME_LOST, RUNTIME_LOST_CLEANUP_UNCONFIRMED, STALE_GENERATION, UNSUPERVISED_WORKER,
    };
    use super::{
        bind_test_generation, identity_record, spawn_incompatible_worker, spawn_initialized_worker,
        temp_root, warn_lines, RetryInspector, TEST_GENERATION, TEST_WORKER_EXECUTABLE,
    };
    use crate::procwatch::{HostInspector, ProcessInspector};
    use crate::runtime::lifecycle::tests::{Call, InspectStep, JobScript, ScriptedSupervisor};
    use crate::runtime::lifecycle::{
        IDENTITY_MISMATCH, SUPERVISION_AMBIGUOUS, SUPERVISION_UNAVAILABLE,
    };
    use crate::session::{SessionRegistry, SessionRegistryConfig};
    use crate::store::{DesiredState, SessionRecord, Store};
    use time::format_description::well_known::Rfc3339;
    use time::OffsetDateTime;

    /// Bound on the parked hook of the hook scenario; the scenario kills
    /// the hook long before it, so only a hung test ever reaches it.
    const HOOK_RUN_BOUND: Duration = Duration::from_secs(60);

    /// Sweep grace of the fixtures; short so a `SIGKILL` fallback stays fast.
    const SWEEP_GRACE: Duration = Duration::from_millis(300);

    /// Root of the fixtures' private session TMPDIRs, below the fixture root.
    const FIXTURE_TMP_ROOT: &str = "cache/session-tmp";
    use super::hermetic_shell;
    use pohunek_test_support::wait::{guard, HANG_GUARD};

    struct Fixture {
        root: crate::test_support::ScopedDir,
        registry: SessionRegistry,
        supervisor: Arc<ScriptedSupervisor>,
    }

    /// The fixture's view of the host: every inspection of `inner`, with the
    /// process table narrowed to the processes working in the fixture
    /// directory.
    ///
    /// The scenarios of this binary run concurrently and mark their
    /// stand-ins with the same kinds of markers, some for the same session
    /// id, so a sweep that enumerated the whole host could end or count
    /// another scenario's stand-in.
    #[derive(Debug)]
    struct FixtureProcesses {
        inner: Arc<dyn ProcessInspector>,
        /// Canonical fixture directory.
        scope: PathBuf,
    }

    impl FixtureProcesses {
        fn new(inner: Arc<dyn ProcessInspector>, directory: &Path) -> Self {
            Self {
                inner,
                scope: std::fs::canonicalize(directory).expect("canonical fixture directory"),
            }
        }

        /// Whether `pid` works in the fixture directory or below it.
        ///
        /// A process whose working directory cannot be read is not the
        /// fixture's: every stand-in proves at start that its directory
        /// reads under the fixture (see [`Marked::spawn_with`]), and the
        /// directory outlives the scenario, so only another scenario's or an
        /// unrelated process can fail the read.
        fn in_scope(&self, pid: crate::procwatch::Pid) -> bool {
            self.inner.cwd(pid).is_ok_and(|cwd| {
                std::fs::canonicalize(&cwd)
                    .unwrap_or(cwd)
                    .starts_with(&self.scope)
            })
        }
    }

    impl ProcessInspector for FixtureProcesses {
        fn identity(
            &self,
            pid: crate::procwatch::Pid,
        ) -> Result<Option<crate::procwatch::ProcessIdentity>, crate::procwatch::Error> {
            self.inner.identity(pid)
        }

        fn is_running(
            &self,
            identity: crate::procwatch::ProcessIdentity,
        ) -> Result<bool, crate::procwatch::Error> {
            self.inner.is_running(identity)
        }

        fn lineage(
            &self,
            pid: crate::procwatch::Pid,
        ) -> Result<Option<pohunek_platform::process::ProcessLineage>, crate::procwatch::Error>
        {
            self.inner.lineage(pid)
        }

        fn process_age(
            &self,
            identity: crate::procwatch::ProcessIdentity,
        ) -> Result<Option<Duration>, crate::procwatch::Error> {
            self.inner.process_age(identity)
        }

        fn coalitions(
            &self,
            pid: crate::procwatch::Pid,
        ) -> Result<Option<pohunek_platform::process::ProcessCoalitions>, crate::procwatch::Error>
        {
            self.inner.coalitions(pid)
        }

        fn parent_pid(
            &self,
            pid: crate::procwatch::Pid,
        ) -> Result<Option<crate::procwatch::Pid>, crate::procwatch::Error> {
            self.inner.parent_pid(pid)
        }

        fn process(
            &self,
            pid: crate::procwatch::Pid,
        ) -> Result<Option<crate::procwatch::ProcessFact>, crate::procwatch::Error> {
            self.inner.process(pid)
        }

        fn same_user_processes(
            &self,
        ) -> Result<Vec<crate::procwatch::ProcessFact>, crate::procwatch::Error> {
            Ok(self
                .inner
                .same_user_processes()?
                .into_iter()
                .filter(|fact| self.in_scope(fact.pid))
                .collect())
        }

        fn descendants(
            &self,
            root: crate::procwatch::Pid,
        ) -> Result<Vec<crate::procwatch::ProcessFact>, crate::procwatch::Error> {
            self.inner.descendants(root)
        }

        fn descendant_identities(
            &self,
            root: crate::procwatch::ProcessIdentity,
        ) -> Result<Vec<crate::procwatch::ProcessIdentity>, crate::procwatch::Error> {
            self.inner.descendant_identities(root)
        }

        fn cwd(&self, pid: crate::procwatch::Pid) -> Result<PathBuf, crate::procwatch::Error> {
            self.inner.cwd(pid)
        }

        fn executable(
            &self,
            pid: crate::procwatch::Pid,
        ) -> Result<Option<PathBuf>, crate::procwatch::Error> {
            self.inner.executable(pid)
        }

        fn exit_watch(
            &self,
            identity: crate::procwatch::ProcessIdentity,
        ) -> Result<crate::procwatch::ExitWatch, crate::procwatch::Error> {
            self.inner.exit_watch(identity)
        }

        fn ownership_markers(
            &self,
            pid: crate::procwatch::Pid,
        ) -> Result<crate::procwatch::OwnershipMarkers, crate::procwatch::Error> {
            self.inner.ownership_markers(pid)
        }

        fn foreground_process_group(
            &self,
            root_pid: crate::procwatch::Pid,
        ) -> Result<Option<crate::procwatch::Pid>, crate::procwatch::Error> {
            self.inner.foreground_process_group(root_pid)
        }
    }

    fn fixture(inspector: Arc<dyn ProcessInspector>) -> Fixture {
        fixture_with(inspector, None)
    }

    /// A fixture whose workers get `worker_initialize` to become ready.
    fn fixture_with(
        inspector: Arc<dyn ProcessInspector>,
        worker_initialize: Option<Duration>,
    ) -> Fixture {
        fixture_over(inspector, worker_initialize, ScriptedSupervisor::scripted())
    }

    /// A [`fixture`] whose supervision retries run on the short test
    /// delay, for scenarios that wait for a background retry pass.
    fn fixture_retrying(inspector: Arc<dyn ProcessInspector>) -> Fixture {
        fixture_over_retrying(
            inspector,
            None,
            ScriptedSupervisor::scripted(),
            crate::session::TEST_SUPERVISION_RETRY_INITIAL,
        )
    }

    /// A [`fixture_with`] whose retries run on the short test delay.
    fn fixture_with_retrying(
        inspector: Arc<dyn ProcessInspector>,
        worker_initialize: Option<Duration>,
    ) -> Fixture {
        fixture_over_retrying(
            inspector,
            worker_initialize,
            ScriptedSupervisor::scripted(),
            crate::session::TEST_SUPERVISION_RETRY_INITIAL,
        )
    }

    /// A [`fixture_with`] whose jobs are managed by `supervisor`.
    fn fixture_over(
        inspector: Arc<dyn ProcessInspector>,
        worker_initialize: Option<Duration>,
        supervisor: ScriptedSupervisor,
    ) -> Fixture {
        fixture_over_retrying(
            inspector,
            worker_initialize,
            supervisor,
            crate::session::supervision::SUPERVISION_RETRY_INITIAL,
        )
    }

    /// A [`fixture_over`] whose supervision retries start after
    /// `supervision_retry_initial`.
    fn fixture_over_retrying(
        inspector: Arc<dyn ProcessInspector>,
        worker_initialize: Option<Duration>,
        supervisor: ScriptedSupervisor,
        supervision_retry_initial: Duration,
    ) -> Fixture {
        fixture_graced(
            inspector,
            worker_initialize,
            supervisor,
            supervision_retry_initial,
            SWEEP_GRACE,
            crate::agent::host::fixture::official_host_over(
                &crate::agent::host::BuiltinSource::from_host_environment(),
            ),
        )
    }

    /// A [`fixture_over_retrying`] whose marker sweep waits `sweep_grace`
    /// and whose runtimes come from `host`.
    fn fixture_graced(
        inspector: Arc<dyn ProcessInspector>,
        worker_initialize: Option<Duration>,
        supervisor: ScriptedSupervisor,
        supervision_retry_initial: Duration,
        sweep_grace: Duration,
        host: crate::agent::host::RuntimeHost,
    ) -> Fixture {
        let root = temp_root();
        let runtime_root = root.join("runtime/workers");
        let state_root = root.join("state/workers");
        for path in [
            root.join("runtime"),
            runtime_root.clone(),
            root.join("state"),
            state_root.clone(),
            root.join("logs"),
        ] {
            std::fs::create_dir_all(&path).expect("create worker root");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
                .expect("private worker root");
        }
        let mut supervision = crate::session::test_supervision(&runtime_root, &state_root);
        supervision.sweep_grace = sweep_grace;
        if let Some(worker_initialize) = worker_initialize {
            supervision.worker_initialize = worker_initialize;
        }
        let supervisor = Arc::new(supervisor);
        let registry = SessionRegistry::new_with_runtimes_and_launcher(
            SessionRegistryConfig {
                shell_command: hermetic_shell(),
                store_path: Some(root.join("data/metadata.jsonl")),
                worker_runtime_root: Some(runtime_root),
                worker_state_root: Some(state_root),
                worker_connect_deadline: Duration::from_millis(300),
                supervision: Some(supervision),
                supervision_retry_initial,
                log_dir: Some(root.join("logs")),
                session_tmp_root: Some(root.join(FIXTURE_TMP_ROOT)),
                ..SessionRegistryConfig::default()
            },
            host,
            Arc::clone(&supervisor) as Arc<dyn crate::runtime::WorkerLauncher>,
            Arc::new(FixtureProcesses::new(inspector, &root)),
        );
        Fixture {
            root,
            registry,
            supervisor,
        }
    }

    fn service_id(session_id: &str, generation: &str) -> ServiceId {
        ServiceId::parse(format!("{session_id}.{generation}")).expect("service id")
    }

    /// Persists a running record naming [`TEST_GENERATION`] of `session_id`.
    fn persist_record(
        root: &Path,
        session_id: &str,
        worker_instance_id: Option<&str>,
    ) -> SessionRecord {
        let mut record = identity_record();
        record.session_id = session_id.to_owned();
        record.info.id = SessionId(session_id.to_owned());
        let worker_id = format!("worker-{session_id}");
        record.runtime.worker_id = Some(worker_id.clone());
        record.runtime.worker_instance_id = worker_instance_id.map(ToOwned::to_owned);
        let runtime = record.info.runtime.as_mut().expect("runtime");
        runtime.worker_id = Some(worker_id);
        runtime.worker_instance_id = worker_instance_id.map(ToOwned::to_owned);
        record.recovery.as_mut().expect("recovery").session_id = session_id.to_owned();
        bind_test_generation(&mut record);
        Store::new(root.join("data/metadata.jsonl"))
            .record_session(&record)
            .expect("persist supervised record");
        record
    }

    /// Writes the live journal of `session_id`'s [`TEST_GENERATION`] worker.
    fn write_live_journal(
        root: &Path,
        session_id: &str,
        worker: (u32, u64),
        worker_instance_id: Option<&str>,
    ) {
        write_generation_journal(
            root,
            session_id,
            TEST_GENERATION,
            worker,
            worker_instance_id,
        );
    }

    /// Writes the live journal of `session_id`'s worker naming `generation`.
    fn write_generation_journal(
        root: &Path,
        session_id: &str,
        generation: &str,
        worker: (u32, u64),
        worker_instance_id: Option<&str>,
    ) {
        let worker_id = format!("worker-{session_id}");
        write_worker_journal(
            root,
            session_id,
            &worker_id,
            generation,
            worker,
            worker_instance_id,
        );
    }

    /// Writes the live journal of `session_id`'s worker `worker_id`
    /// naming `generation`.
    fn write_worker_journal(
        root: &Path,
        session_id: &str,
        worker_id: &str,
        generation: &str,
        worker: (u32, u64),
        worker_instance_id: Option<&str>,
    ) {
        write_journal_record(
            root,
            session_id,
            worker_id,
            generation,
            worker,
            worker_instance_id,
            |_| {},
        );
    }

    /// Writes the terminal journal of `session_id`'s [`TEST_GENERATION`]
    /// worker after its child exited successfully.
    fn write_terminal_journal(root: &Path, session_id: &str, worker_instance_id: &str) {
        write_journal_record(
            root,
            session_id,
            &format!("worker-{session_id}"),
            TEST_GENERATION,
            dead_worker(),
            Some(worker_instance_id),
            |journal| {
                journal.phase = JournalRuntimePhase::Terminal;
                journal.outcome = Some(pohunek_session_worker::RuntimeOutcome {
                    exit_code: Some(0),
                    signal: None,
                    success: true,
                    exited_at: "2026-09-24T00:01:00Z".to_owned(),
                    reason: "natural_exit".to_owned(),
                    output_forced_closed: false,
                });
            },
        );
    }

    /// Writes a live journal of `session_id`'s worker `worker_id` naming
    /// `generation`, adjusted by `finish` before it is persisted.
    fn write_journal_record(
        root: &Path,
        session_id: &str,
        worker_id: &str,
        generation: &str,
        worker: (u32, u64),
        worker_instance_id: Option<&str>,
        finish: impl FnOnce(&mut JournalRecord),
    ) {
        let mut journal = JournalRecord::bootstrap(
            session_id.to_owned(),
            worker_id.to_owned(),
            pohunek_session_worker::WorkerOrigin {
                executable: PathBuf::from(TEST_WORKER_EXECUTABLE),
                version: "1.0.0".to_owned(),
                generation: generation.to_owned(),
            },
            worker.0,
            worker.1.to_string(),
            "boot-test".to_owned(),
            (1, 2),
            "2026-09-24T00:00:00Z".to_owned(),
        );
        journal.worker_instance_id = worker_instance_id.map(ToOwned::to_owned);
        journal.phase = JournalRuntimePhase::Live;
        finish(&mut journal);
        let session_dir = root.join("state/workers").join(session_id);
        std::fs::create_dir_all(&session_dir).expect("create journal directory");
        std::fs::set_permissions(&session_dir, std::fs::Permissions::from_mode(0o700))
            .expect("private journal directory");
        Journal::new(session_dir.join(format!("{worker_id}.json")))
            .write(&journal)
            .expect("write worker journal");
    }

    /// Identity of a worker process that has exited and been reaped.
    fn dead_worker() -> (u32, u64) {
        let mut child = pohunek_test_support::process_env::command("true")
            .spawn()
            .expect("spawn short-lived worker stand-in");
        let pid = child.id();
        child.wait().expect("reap worker stand-in");
        (pid, 1)
    }

    /// A dead worker journaled with a realistic start identity.
    ///
    /// The sweep classifies unreadable-marker processes against the
    /// journaled worker start identity. The test process started after
    /// every long-lived non-dumpable process on the host (a desktop user
    /// manager, for example), so its own start time is the stand-in that
    /// proves such bystanders foreign, exactly as a real worker's journal
    /// would.
    fn dead_worker_with_realistic_start() -> (u32, u64) {
        (dead_worker().0, own_identity().1)
    }

    fn own_identity() -> (u32, u64) {
        let identity = HostInspector::new()
            .identity(std::process::id())
            .expect("inspect test process")
            .expect("test process exists");
        (identity.pid, identity.start_identity.get())
    }

    /// The holding image re-run as a hangup-ignoring process marked with the given
    /// markers, whose environment the kernel exposes on every host (unlike a
    /// platform binary such as `/bin/sleep` on macOS 27), reparented away from the
    /// test process so its exit is observable without reaping.
    ///
    /// It works in the fixture directory it is started in, which is what puts
    /// it in that fixture's view of the host (see [`FixtureProcesses`]), and it
    /// is checked and signalled only by the identity captured at start.
    struct Marked(u32, crate::procwatch::ProcessIdentity);

    /// Builds a holder with exactly its requested ownership markers.
    fn marker_command(program: &str, markers: &[(&str, &str)]) -> std::process::Command {
        // Match the platform OwnershipMarkers allowlist; ordinary environment,
        // including PATH, locale and TMPDIR, remains inherited.
        const OWNERSHIP_KEYS: &[&str] = &[
            "POHUNEK_DAEMON_ID",
            "POHUNEK_SESSION_ID",
            "POHUNEK_WORKER_ID",
            "POHUNEK_WORKER_INSTANCE_ID",
        ];
        let mut command = std::process::Command::new(program);
        for key in OWNERSHIP_KEYS {
            if !markers.iter().any(|(supplied, _)| supplied == key) {
                command.env_remove(key);
            }
        }
        command.envs(markers.iter().copied());
        command
    }

    impl Marked {
        fn spawn(directory: &Path, worker_instance_id: &str) -> Self {
            Self::spawn_with(
                directory,
                &[("POHUNEK_WORKER_INSTANCE_ID", worker_instance_id)],
            )
        }

        /// Like [`Self::spawn`] with exactly the given environment markers.
        fn spawn_with(directory: &Path, markers: &[(&str, &str)]) -> Self {
            let output = marker_command("/bin/sh", markers)
                .args([
                    "-c",
                    &format!(
                        "trap '' HUP; {} & echo $!",
                        pohunek_test_support::hold::shell_words()
                    ),
                ])
                .current_dir(directory)
                .output()
                .expect("spawn marked process");
            let pid = String::from_utf8(output.stdout)
                .expect("utf-8 pid")
                .trim()
                .parse()
                .expect("numeric pid");
            let host = HostInspector::new();
            let identity = host
                .identity(pid)
                .expect("inspect the marked process")
                .expect("the marked process runs");
            assert_in_fixture_view(pid, directory);
            Self(pid, identity)
        }

        fn alive(&self) -> bool {
            HostInspector::new()
                .is_running(self.1)
                .expect("inspect the marked process")
        }

        async fn wait_gone(&self) {
            let deadline = tokio::time::Instant::now() + HANG_GUARD;
            while self.alive() {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "marked process {} survived the sweep",
                    self.0
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }

    /// Asserts that `pid` works in `directory`, the fixture directory.
    ///
    /// The fixture sees exactly the processes whose working directory reads
    /// under its own, so a process it could not see would make every
    /// assertion about it vacuous.
    fn assert_in_fixture_view(pid: u32, directory: &Path) {
        let cwd = HostInspector::new()
            .cwd(pid)
            .expect("read the process's working directory");
        assert!(
            std::fs::canonicalize(&cwd)
                .unwrap_or(cwd)
                .starts_with(std::fs::canonicalize(directory).expect("canonical directory")),
            "process {pid} works in its fixture directory"
        );
    }

    impl Drop for Marked {
        fn drop(&mut self) {
            crate::procwatch::scoped_host::kill_if_current(&HostInspector::new(), self.1);
        }
    }

    async fn runtime_of(registry: &SessionRegistry, session_id: &str) -> protocol::SessionRuntime {
        registry
            .inspect(&SessionId(session_id.to_owned()))
            .await
            .expect("session stays visible")
            .runtime
            .expect("runtime")
    }

    fn present(state: ServiceState, definition: Option<DefinitionFacts>) -> JobScript {
        JobScript::Present {
            state,
            process: None,
            definition,
        }
    }

    #[tokio::test]
    async fn present_job_without_a_reachable_worker_is_ambiguous_and_untouched() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let marked = Marked::spawn(&fixture.root, "runtime-s-301");
        persist_record(&fixture.root, "s-301", Some("runtime-s-301"));
        write_live_journal(&fixture.root, "s-301", dead_worker(), Some("runtime-s-301"));
        fixture.supervisor.script_job(
            service_id("s-301", TEST_GENERATION),
            present(ServiceState::Running, None),
        );

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-301").await;
        assert_eq!(runtime.state, RuntimeState::Conflict);
        assert_eq!(runtime.loss_reason.as_deref(), Some(SUPERVISION_AMBIGUOUS));
        assert!(
            fixture.supervisor.retired().is_empty(),
            "nothing is retired"
        );
        assert!(marked.alive(), "nothing is swept");
    }

    #[tokio::test]
    async fn ended_job_with_a_dead_worker_sweeps_exactly_its_runtime_and_is_lost() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let lost = Marked::spawn(&fixture.root, "runtime-s-302");
        let bystander = Marked::spawn(&fixture.root, "runtime-s-302-other");
        persist_record(&fixture.root, "s-302", Some("runtime-s-302"));
        write_live_journal(
            &fixture.root,
            "s-302",
            dead_worker_with_realistic_start(),
            Some("runtime-s-302"),
        );
        let id = service_id("s-302", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Failed, None));

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-302").await;
        assert_eq!(runtime.state, RuntimeState::Lost);
        assert_eq!(runtime.loss_reason.as_deref(), Some(RUNTIME_LOST));
        lost.wait_gone().await;
        assert!(bystander.alive(), "another runtime is never swept");
        assert_eq!(fixture.supervisor.retired(), vec![id]);
    }

    /// Rewrites the stored record of `session_id` into the shape release 0.35
    /// committed for a lost runtime: `running`, `working`, runtime `lost`.
    fn store_as_running_lost(root: &Path, session_id: &str) {
        let store = Store::new(root.join("data/metadata.jsonl"));
        let mut record = store
            .load_sessions()
            .expect("load store")
            .into_iter()
            .find(|record| record.session_id == session_id)
            .expect("record");
        record.info.state = protocol::SessionState::Running;
        record.info.activity = Some(protocol::AgentActivity::Working);
        record.runtime.state = RuntimeState::Lost;
        let runtime = record.info.runtime.as_mut().expect("runtime");
        runtime.state = RuntimeState::Lost;
        runtime.loss_reason = Some(RUNTIME_LOST.to_owned());
        store.record_session(&record).expect("store running+lost");
    }

    #[tokio::test]
    async fn a_running_lost_record_with_an_ended_job_is_failed_by_the_next_start() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let lost = Marked::spawn(&fixture.root, "runtime-s-1330");
        persist_record(&fixture.root, "s-1330", Some("runtime-s-1330"));
        store_as_running_lost(&fixture.root, "s-1330");
        write_live_journal(
            &fixture.root,
            "s-1330",
            dead_worker_with_realistic_start(),
            Some("runtime-s-1330"),
        );
        let id = service_id("s-1330", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Failed, None));

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let info = fixture
            .registry
            .inspect(&SessionId("s-1330".to_owned()))
            .await
            .expect("inspect");
        assert_eq!(info.state, protocol::SessionState::Failed);
        assert_eq!(info.state_source, protocol::StateSource::Process);
        assert_eq!(info.activity, None);
        let runtime = info.runtime.expect("runtime");
        assert_eq!(runtime.state, RuntimeState::Lost);
        assert_eq!(runtime.loss_reason.as_deref(), Some(RUNTIME_LOST));
        lost.wait_gone().await;
        let stored = Store::new(fixture.root.join("data/metadata.jsonl"))
            .load_sessions()
            .expect("load store")
            .into_iter()
            .find(|record| record.session_id == "s-1330")
            .expect("record");
        assert_eq!(stored.info.state, protocol::SessionState::Failed);
        assert_eq!(stored.info.activity, None);
        let stop = fixture
            .registry
            .stop(&SessionId("s-1330".to_owned()))
            .await
            .expect("stop");
        assert!(!stop.stopped);
    }

    #[tokio::test]
    async fn a_lost_record_without_a_generation_keeps_its_state_and_loses_its_activity() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let mut record = persist_record(&fixture.root, "s-1331", Some("runtime-s-1331"));
        record.runtime.service_id = None;
        record.runtime.generation = None;
        record.runtime.executable = None;
        record.info.activity = Some(protocol::AgentActivity::Working);
        Store::new(fixture.root.join("data/metadata.jsonl"))
            .record_session(&record)
            .expect("store record without a generation");

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let id = SessionId("s-1331".to_owned());
        let info = fixture.registry.inspect(&id).await.expect("inspect");
        let runtime = info.runtime.as_ref().expect("runtime");
        assert_eq!(runtime.state, RuntimeState::Lost);
        assert_eq!(runtime.loss_reason.as_deref(), Some("worker_unavailable"));
        assert_eq!(
            info.state,
            protocol::SessionState::Running,
            "nothing proves the end"
        );
        assert_eq!(info.activity, None);
        let error = fixture
            .registry
            .stop(&id)
            .await
            .expect_err("an unproven loss is refused");
        assert_eq!(error.code, "session_runtime_lost");
    }

    #[tokio::test]
    async fn a_failed_lost_session_keeps_its_state_across_a_second_start() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        Marked::spawn(&fixture.root, "runtime-s-1332");
        persist_record(&fixture.root, "s-1332", Some("runtime-s-1332"));
        store_as_running_lost(&fixture.root, "s-1332");
        write_live_journal(
            &fixture.root,
            "s-1332",
            dead_worker_with_realistic_start(),
            Some("runtime-s-1332"),
        );
        let id = service_id("s-1332", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id, present(ServiceState::Failed, None));
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("first start");
        let ended_at = fixture
            .registry
            .inspect(&SessionId("s-1332".to_owned()))
            .await
            .expect("inspect after the first start")
            .ended_at;
        assert!(ended_at.is_some(), "the proven loss ends the session");
        let mut events = fixture.registry.subscribe();

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("second start");

        let info = fixture
            .registry
            .inspect(&SessionId("s-1332".to_owned()))
            .await
            .expect("inspect");
        assert_eq!(info.state, protocol::SessionState::Failed);
        assert_eq!(info.ended_at, ended_at, "a second start keeps the end time");
        assert_eq!(info.runtime.expect("runtime").state, RuntimeState::Lost);
        let _ = &mut events;
    }

    fn oom_evidence() -> crate::runtime::lifecycle::tests::EvidenceScript {
        crate::runtime::lifecycle::tests::EvidenceScript::Failed(
            pohunek_platform::supervisor::ExitEvidence::new("oom-kill".to_owned(), None),
        )
    }

    fn oom_exit() -> protocol::RuntimeExit {
        protocol::RuntimeExit {
            cause: "oom_kill".to_owned(),
            signal: None,
            code: None,
            oom_killer: None,
            memory_peak_bytes: None,
            ended_at: None,
        }
    }

    #[tokio::test]
    async fn startup_reads_the_verdict_of_a_failed_job_before_retiring_it() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        Marked::spawn(&fixture.root, "runtime-s-1340");
        persist_record(&fixture.root, "s-1340", Some("runtime-s-1340"));
        write_live_journal(
            &fixture.root,
            "s-1340",
            dead_worker_with_realistic_start(),
            Some("runtime-s-1340"),
        );
        let id = service_id("s-1340", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Failed, None));
        fixture.supervisor.script_exit_evidence(id, oom_evidence());

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let info = fixture
            .registry
            .inspect(&SessionId("s-1340".to_owned()))
            .await
            .expect("inspect");
        assert_eq!(info.state, protocol::SessionState::Failed);
        let runtime = info.runtime.expect("runtime");
        assert_eq!(runtime.state, RuntimeState::Lost);
        assert_eq!(runtime.exit, Some(oom_exit()));
        let stored = Store::new(fixture.root.join("data/metadata.jsonl"))
            .load_sessions()
            .expect("load store")
            .into_iter()
            .find(|record| record.session_id == "s-1340")
            .expect("record");
        assert_eq!(
            stored.info.runtime.and_then(|runtime| runtime.exit),
            Some(oom_exit())
        );
    }

    /// The killer, the peak and the end time the manager recorded reach
    /// the session and its stored record, whichever memory killer ended
    /// the unit.
    #[tokio::test]
    async fn the_memory_killer_and_peak_of_a_failed_job_reach_the_session() {
        use pohunek_platform::supervisor::{ExitEvidence, JobExit};
        use std::time::{Duration, SystemTime};

        let ended = SystemTime::UNIX_EPOCH + Duration::from_hours(24);
        // (session, manager result, kernel kills, oomd kills, killer, detail)
        let kills = [
            ("s-4226", "oom-kill", Some(1), Some(0), Some("kernel"), true),
            (
                "s-4227",
                "oom-kill",
                Some(0),
                Some(1),
                Some("systemd_oomd"),
                true,
            ),
            ("s-4228", "oom-kill", Some(1), Some(1), None, true),
            ("s-4229", "oom-kill", Some(0), Some(0), None, true),
            ("s-4230", "oom-kill", None, None, None, true),
            ("s-4231", "oom-kill", Some(1), None, None, true),
            ("s-4232", "oom-kill", None, None, None, false),
            ("s-4233", "signal", Some(1), Some(0), None, true),
        ];
        for (session, result, oom_kills, managed, killer, detail) in kills {
            let (peak, exited_at) = if detail {
                (Some(26_300_000_000), Some(ended))
            } else {
                (None, None)
            };
            let fixture = fixture(Arc::new(RetryInspector::default()));
            let runtime_id = format!("runtime-{session}");
            Marked::spawn(&fixture.root, &runtime_id);
            persist_record(&fixture.root, session, Some(&runtime_id));
            write_live_journal(
                &fixture.root,
                session,
                dead_worker_with_realistic_start(),
                Some(&runtime_id),
            );
            let id = service_id(session, TEST_GENERATION);
            fixture
                .supervisor
                .script_job(id.clone(), present(ServiceState::Failed, None));
            fixture.supervisor.script_exit_evidence(
                id,
                crate::runtime::lifecycle::tests::EvidenceScript::Failed(
                    ExitEvidence::new(result.to_owned(), Some(JobExit::Signal(9)))
                        .with_oom_kills(oom_kills, managed)
                        .with_memory_peak(peak)
                        .with_exited_at(exited_at),
                ),
            );

            Box::pin(fixture.registry.reconcile_workers())
                .await
                .expect("reconcile");

            let expected = protocol::RuntimeExit {
                cause: if result == "oom-kill" {
                    "oom_kill"
                } else {
                    "signal"
                }
                .to_owned(),
                signal: Some(9),
                code: None,
                oom_killer: killer.map(str::to_owned),
                memory_peak_bytes: peak,
                ended_at: detail.then(|| "1970-01-02T00:00:00Z".to_owned()),
            };
            let runtime = runtime_of(&fixture.registry, session).await;
            assert_eq!(runtime.state, RuntimeState::Lost, "{session}");
            assert_eq!(runtime.exit, Some(expected.clone()), "{session}");
            assert_eq!(runtime.loss_cause, None, "{session}");
            let stored = Store::new(fixture.root.join("data/metadata.jsonl"))
                .load_sessions()
                .expect("load store")
                .into_iter()
                .find(|record| record.session_id == session)
                .expect("record");
            assert_eq!(
                stored.info.runtime.and_then(|runtime| runtime.exit),
                Some(expected),
                "{session}"
            );
        }
    }

    #[tokio::test]
    async fn a_generation_that_never_journaled_still_reports_the_verdict_of_its_job() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        persist_record(&fixture.root, "s-1341", Some("runtime-s-1341"));
        let id = service_id("s-1341", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Failed, None));
        fixture.supervisor.script_exit_evidence(id, oom_evidence());

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let info = fixture
            .registry
            .inspect(&SessionId("s-1341".to_owned()))
            .await
            .expect("inspect");
        let runtime = info.runtime.expect("runtime");
        assert_eq!(runtime.state, RuntimeState::Lost);
        assert_eq!(runtime.loss_reason.as_deref(), Some("worker_unavailable"));
        assert_eq!(runtime.exit, Some(oom_exit()));
    }

    #[tokio::test]
    async fn an_unproven_loss_records_the_verdict_and_keeps_the_session_state() {
        let inspector = Arc::new(RetryInspector::default());
        inspector.fail_enumeration(true);
        let fixture =
            fixture(Arc::<RetryInspector>::clone(&inspector) as Arc<dyn ProcessInspector>);
        Marked::spawn(&fixture.root, "runtime-s-1342");
        persist_record(&fixture.root, "s-1342", Some("runtime-s-1342"));
        write_live_journal(
            &fixture.root,
            "s-1342",
            dead_worker(),
            Some("runtime-s-1342"),
        );
        let id = service_id("s-1342", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Failed, None));
        fixture.supervisor.script_exit_evidence(id, oom_evidence());

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let info = fixture
            .registry
            .inspect(&SessionId("s-1342".to_owned()))
            .await
            .expect("inspect");
        assert_eq!(info.state, protocol::SessionState::Running);
        let runtime = info.runtime.expect("runtime");
        assert_eq!(runtime.state, RuntimeState::Lost);
        assert_eq!(
            runtime.loss_reason.as_deref(),
            Some(RUNTIME_LOST_CLEANUP_UNCONFIRMED)
        );
        assert_eq!(runtime.exit, Some(oom_exit()));
    }

    #[tokio::test]
    async fn a_lost_runtime_keeps_its_exit_across_a_second_start() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        Marked::spawn(&fixture.root, "runtime-s-1343");
        persist_record(&fixture.root, "s-1343", Some("runtime-s-1343"));
        write_live_journal(
            &fixture.root,
            "s-1343",
            dead_worker_with_realistic_start(),
            Some("runtime-s-1343"),
        );
        let id = service_id("s-1343", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Failed, None));
        fixture.supervisor.script_exit_evidence(id, oom_evidence());
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("first start");

        // The retirement reset the failed job: the second start finds no
        // job and no verdict.
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("second start");

        let info = fixture
            .registry
            .inspect(&SessionId("s-1343".to_owned()))
            .await
            .expect("inspect");
        assert_eq!(info.state, protocol::SessionState::Failed);
        let runtime = info.runtime.expect("runtime");
        assert_eq!(runtime.state, RuntimeState::Lost);
        assert_eq!(runtime.exit, Some(oom_exit()));
    }

    /// A cause recorded for a lost runtime survives the next start, which
    /// finds the same evidence again.
    #[tokio::test]
    async fn a_lost_runtime_keeps_its_loss_cause_across_a_second_start() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        persist_record(&fixture.root, "s-4234", Some("runtime-s-4234"));
        write_journal_record(
            &fixture.root,
            "s-4234",
            "worker-s-4234",
            TEST_GENERATION,
            dead_worker(),
            Some("runtime-s-4234"),
            |journal| {
                journal.boot_session_id = Some("00000000-0000-4000-8000-00000000dead".to_owned());
            },
        );
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("first start");
        let first = runtime_of(&fixture.registry, "s-4234").await;
        assert_eq!(first.loss_cause.as_deref(), Some("host_restarted"));

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("second start");

        let runtime = runtime_of(&fixture.registry, "s-4234").await;
        assert_eq!(runtime.state, RuntimeState::Lost);
        assert_eq!(runtime.loss_cause.as_deref(), Some("host_restarted"));
        assert_eq!(runtime.exit, None);
    }

    /// A restart after a reboot (or after the user manager was replaced)
    /// finds journal evidence that would explain a loss, but the loss was
    /// classified earlier: the stored verdict stays and no cause is added.
    #[tokio::test]
    async fn a_stored_verdict_is_not_replaced_by_a_later_restart_explanation() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        Marked::spawn(&fixture.root, "runtime-s-4229");
        persist_record(&fixture.root, "s-4229", Some("runtime-s-4229"));
        write_live_journal(
            &fixture.root,
            "s-4229",
            dead_worker_with_realistic_start(),
            Some("runtime-s-4229"),
        );
        let id = service_id("s-4229", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Failed, None));
        fixture.supervisor.script_exit_evidence(id, oom_evidence());
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("first start");

        // The host booted again before the next start.
        write_journal_record(
            &fixture.root,
            "s-4229",
            "worker-s-4229",
            TEST_GENERATION,
            dead_worker_with_realistic_start(),
            Some("runtime-s-4229"),
            |journal| {
                journal.boot_session_id = Some("00000000-0000-4000-8000-00000000dead".to_owned());
            },
        );
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("second start");

        let runtime = runtime_of(&fixture.registry, "s-4229").await;
        assert_eq!(runtime.state, RuntimeState::Lost);
        assert_eq!(runtime.exit, Some(oom_exit()));
        assert_eq!(runtime.loss_cause, None);
    }

    #[tokio::test]
    async fn a_verdict_survives_a_failed_write_of_the_classification() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        Marked::spawn(&fixture.root, "runtime-s-1346");
        persist_record(&fixture.root, "s-1346", Some("runtime-s-1346"));
        write_live_journal(
            &fixture.root,
            "s-1346",
            dead_worker_with_realistic_start(),
            Some("runtime-s-1346"),
        );
        let id = service_id("s-1346", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Failed, None));
        fixture.supervisor.script_exit_evidence(id, oom_evidence());
        fixture
            .registry
            .inner
            .store
            .as_ref()
            .expect("registry store")
            .fail_next_write_before_rename();

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        let session = SessionId("s-1346".to_owned());
        assert_eq!(
            runtime_of(&fixture.registry, "s-1346").await.state,
            RuntimeState::Reconnecting,
            "the failed write leaves the session pending"
        );
        assert!(
            fixture.supervisor.retired().len() == 1,
            "the job was retired by the first pass"
        );

        assert!(fixture.registry.retry_supervised_session(&session).await);

        let runtime = runtime_of(&fixture.registry, "s-1346").await;
        assert_eq!(runtime.state, RuntimeState::Lost);
        assert_eq!(
            runtime.exit,
            Some(oom_exit()),
            "the retry has no job left to ask"
        );
    }

    /// A stop the user asked for ends the runtime on purpose: the session is
    /// stopped with a terminal runtime, and the manager's verdict on the
    /// worker the stop took down is not a loss to report.
    #[tokio::test]
    async fn a_stop_intent_ends_terminal_without_an_exit() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        Marked::spawn(&fixture.root, "runtime-s-1347");
        let mut record = persist_record(&fixture.root, "s-1347", Some("runtime-s-1347"));
        record.desired_state = DesiredState::Stopped;
        Store::new(fixture.root.join("data/metadata.jsonl"))
            .record_session(&record)
            .expect("persist the stop intent");
        write_live_journal(
            &fixture.root,
            "s-1347",
            dead_worker_with_realistic_start(),
            Some("runtime-s-1347"),
        );
        let id = service_id("s-1347", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Failed, None));
        fixture.supervisor.script_exit_evidence(id, oom_evidence());

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let info = fixture
            .registry
            .inspect(&SessionId("s-1347".to_owned()))
            .await
            .expect("inspect");
        assert_eq!(info.state, protocol::SessionState::Stopped);
        let runtime = info.runtime.expect("runtime");
        assert_eq!(runtime.state, RuntimeState::Terminal);
        assert_eq!(runtime.exit, None);
        assert!(
            !fixture
                .registry
                .inner
                .unrecorded_exits
                .lock()
                .expect("unrecorded exits")
                .contains_key("s-1347"),
            "the verdict of a stopped runtime is not kept"
        );
    }

    #[tokio::test]
    async fn an_ambiguous_job_is_not_asked_for_a_verdict() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        Marked::spawn(&fixture.root, "runtime-s-1344");
        persist_record(&fixture.root, "s-1344", Some("runtime-s-1344"));
        write_live_journal(
            &fixture.root,
            "s-1344",
            dead_worker(),
            Some("runtime-s-1344"),
        );
        let id = service_id("s-1344", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Running, None));
        fixture.supervisor.script_exit_evidence(id, oom_evidence());

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-1344").await;
        assert_eq!(runtime.state, RuntimeState::Conflict);
        assert_eq!(runtime.exit, None);
    }

    #[tokio::test]
    async fn a_lost_record_reclassified_as_a_conflict_drops_its_exit() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        Marked::spawn(&fixture.root, "runtime-s-1345");
        persist_record(&fixture.root, "s-1345", Some("runtime-s-1345"));
        store_as_running_lost(&fixture.root, "s-1345");
        let store = Store::new(fixture.root.join("data/metadata.jsonl"));
        let mut record = store
            .load_sessions()
            .expect("load store")
            .into_iter()
            .find(|record| record.session_id == "s-1345")
            .expect("record");
        record.info.runtime.as_mut().expect("runtime").exit = Some(oom_exit());
        store.record_session(&record).expect("store lost+exit");
        write_live_journal(
            &fixture.root,
            "s-1345",
            dead_worker(),
            Some("runtime-s-1345"),
        );
        let id = service_id("s-1345", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id, present(ServiceState::Running, None));

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-1345").await;
        assert_eq!(runtime.state, RuntimeState::Conflict);
        assert_eq!(runtime.exit, None);
    }

    #[tokio::test]
    async fn a_lost_record_reclassified_as_a_conflict_drops_its_loss_cause() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        Marked::spawn(&fixture.root, "runtime-s-4235");
        persist_record(&fixture.root, "s-4235", Some("runtime-s-4235"));
        store_as_running_lost(&fixture.root, "s-4235");
        let store = Store::new(fixture.root.join("data/metadata.jsonl"));
        let mut record = store
            .load_sessions()
            .expect("load store")
            .into_iter()
            .find(|record| record.session_id == "s-4235")
            .expect("record");
        record.info.runtime.as_mut().expect("runtime").loss_cause =
            Some("user_manager_lost".to_owned());
        store.record_session(&record).expect("store lost+cause");
        write_live_journal(
            &fixture.root,
            "s-4235",
            dead_worker(),
            Some("runtime-s-4235"),
        );
        let id = service_id("s-4235", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id, present(ServiceState::Running, None));

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-4235").await;
        assert_eq!(runtime.state, RuntimeState::Conflict);
        assert_eq!(runtime.loss_cause, None);
    }

    /// Generations of [`FORKING_HOLDER`] after the first: the sweep's
    /// first two passes each end one and leave the next, so its last
    /// allowed pass ends the last one.
    #[cfg(target_os = "linux")]
    const LAST_PASS_GENERATIONS: u8 = 2;

    #[cfg(target_os = "linux")]
    const _: () = assert!(
        LAST_PASS_GENERATIONS as usize + 1 == super::super::super::supervision::MAX_SWEEP_PASSES
    );

    /// Holder whose every generation answers `SIGTERM` by forking the next
    /// one and exiting, and whose last generation just exits.
    ///
    /// Arguments: generations after the first, the barrier directory, the
    /// directory where each generation publishes its PID as `gen-<n>` and,
    /// once its `SIGTERM` handler is installed, again as `ready-<n>`, and a
    /// FIFO that nobody writes, read with a timeout so the waits start no
    /// process. A generation is a forked subshell, never a new image, so it
    /// keeps the holder's markers and working directory. Every generation
    /// starts with `SIGTERM` ignored and publishes `gen-<n>` before
    /// installing its handler, so a published `gen-<n>` proves generation
    /// `<n>` ran. A parent exits only once its child is ready, and a sweep
    /// pass that ends one generation waits for that exit, so the next pass
    /// finds exactly the next generation with its handler installed; only a
    /// child that takes longer than the sweep grace to start, after which
    /// the pass kills its parent, can miss its `SIGTERM`, and then `gen-0`
    /// is missing.
    #[cfg(target_os = "linux")]
    const FORKING_HOLDER: &str = r#"generation() {
  local depth=$1
  printf '%s' "$BASHPID" > "$dir/gen-$depth"
  trap 'if [ "$depth" -gt 0 ]; then forked; fi; exit 0' TERM
  printf '%s' "$BASHPID" > "$dir/ready-$depth"
  while [ -d "$barrier" ]; do read -r -t 0.05 -u 4 _; done
}
forked() {
  trap '' TERM
  generation "$((depth - 1))" &
  while [ ! -e "$dir/ready-$((depth - 1))" ]; do read -r -t 0.01 -u 4 _; done
}
barrier=$2
dir=$3
exec 4<>"$4"
trap '' TERM
generation "$1"
"#;

    /// Removes the forking holder's barrier when dropped, also while a
    /// failure unwinds, so every generation still running ends.
    #[cfg(target_os = "linux")]
    struct ReleaseHolder(PathBuf);

    #[cfg(target_os = "linux")]
    impl Drop for ReleaseHolder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir(&self.0);
        }
    }

    /// A runtime whose holder forks a new generation on every `SIGTERM`
    /// is swept in all allowed passes; the last pass ends the last
    /// generation, so nothing of the runtime is left and the cleanup is
    /// confirmed.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_holder_ended_by_the_last_sweep_pass_leaves_the_runtime_lost_with_its_cleanup_confirmed(
    ) {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let barrier = fixture.root.join("holder-barrier");
        std::fs::create_dir(&barrier).expect("holder barrier");
        let release = ReleaseHolder(barrier.clone());
        let generations = fixture.root.join("holder-generations");
        std::fs::create_dir(&generations).expect("holder generations directory");
        let fifo = fixture.root.join("holder-idle");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).expect("holder idle fifo");
        let chain = fixture.root.join("forking-holder.sh");
        std::fs::write(&chain, FORKING_HOLDER).expect("write the forking holder");
        // The holder is reparented away from the test process, so the exit
        // of every generation is observable without reaping.
        let launched = marker_command(
            "/bin/sh",
            &[("POHUNEK_WORKER_INSTANCE_ID", "runtime-s-324")],
        )
        .args([
            "-c",
            &format!(
                "trap '' HUP; /bin/bash '{chain}' {LAST_PASS_GENERATIONS} '{barrier}' \
                         '{generations}' '{fifo}' </dev/null >/dev/null 2>&1 &",
                chain = chain.display(),
                barrier = barrier.display(),
                generations = generations.display(),
                fifo = fifo.display(),
            ),
        ])
        .current_dir(&fixture.root)
        .status()
        .expect("launch the forking holder");
        assert!(launched.success(), "the forking holder launches");
        let first =
            super::wait_for_pid_file(&generations.join(format!("ready-{LAST_PASS_GENERATIONS}")))
                .await;
        assert_in_fixture_view(first, &fixture.root);
        persist_record(&fixture.root, "s-324", Some("runtime-s-324"));
        write_live_journal(
            &fixture.root,
            "s-324",
            dead_worker_with_realistic_start(),
            Some("runtime-s-324"),
        );
        let id = service_id("s-324", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Failed, None));

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-324").await;
        let last_published = generations.join("gen-0").exists();
        drop(release);
        assert!(
            last_published,
            "the last generation ran, so the sweep's last pass found and ended it"
        );
        assert_eq!(runtime.state, RuntimeState::Lost);
        assert_eq!(runtime.loss_reason.as_deref(), Some(RUNTIME_LOST));
        assert_eq!(fixture.supervisor.retired(), vec![id]);
    }

    /// Generations of [`FORKING_HOLDER`] after the first when one more
    /// outlives the sweep's last allowed pass.
    #[cfg(target_os = "linux")]
    const SURVIVING_GENERATIONS: u8 = LAST_PASS_GENERATIONS + 1;

    /// A holder with one generation more than the sweep has passes still
    /// runs after the last pass: the gone user manager does not end the
    /// session, so resume makes its own confirmed sweep.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_gone_user_manager_does_not_end_the_session_while_a_marked_process_survives_the_sweep(
    ) {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let barrier = fixture.root.join("holder-barrier");
        std::fs::create_dir(&barrier).expect("holder barrier");
        let release = ReleaseHolder(barrier.clone());
        let generations = fixture.root.join("holder-generations");
        std::fs::create_dir(&generations).expect("holder generations directory");
        let fifo = fixture.root.join("holder-idle");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).expect("holder idle fifo");
        let chain = fixture.root.join("forking-holder.sh");
        std::fs::write(&chain, FORKING_HOLDER).expect("write the forking holder");
        // The holder is reparented away from the test process, so the exit
        // of every generation is observable without reaping.
        let launched = marker_command(
            "/bin/sh",
            &[("POHUNEK_WORKER_INSTANCE_ID", "runtime-s-4239")],
        )
        .args([
            "-c",
            &format!(
                "trap '' HUP; /bin/bash '{chain}' {SURVIVING_GENERATIONS} '{barrier}' \
                         '{generations}' '{fifo}' </dev/null >/dev/null 2>&1 &",
                chain = chain.display(),
                barrier = barrier.display(),
                generations = generations.display(),
                fifo = fifo.display(),
            ),
        ])
        .current_dir(&fixture.root)
        .status()
        .expect("launch the forking holder");
        assert!(launched.success(), "the forking holder launches");
        let first =
            super::wait_for_pid_file(&generations.join(format!("ready-{SURVIVING_GENERATIONS}")))
                .await;
        assert_in_fixture_view(first, &fixture.root);
        persist_record(&fixture.root, "s-4239", Some("runtime-s-4239"));
        let (manager_pid, manager_start) = dead_worker();
        write_journal_record(
            &fixture.root,
            "s-4239",
            "worker-s-4239",
            TEST_GENERATION,
            dead_worker_with_realistic_start(),
            Some("runtime-s-4239"),
            |journal| {
                journal.boot_identity = current_boot_identity();
                journal.boot_session_id = HostInspector::new().boot_session_id().ok();
                journal.worker_manager = Some(pohunek_session_worker::WorkerManager {
                    pid: manager_pid,
                    start_identity: manager_start.to_string(),
                });
            },
        );
        let id = service_id("s-4239", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Failed, None));

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let info = fixture
            .registry
            .inspect(&SessionId("s-4239".to_owned()))
            .await
            .expect("inspect");
        drop(release);
        assert_eq!(info.state, protocol::SessionState::Running);
        let runtime = info.runtime.expect("runtime");
        assert_eq!(runtime.state, RuntimeState::Lost);
        assert_eq!(
            runtime.loss_reason.as_deref(),
            Some(RUNTIME_LOST_CLEANUP_UNCONFIRMED)
        );
        assert_eq!(runtime.loss_cause.as_deref(), Some("user_manager_lost"));
    }

    #[tokio::test]
    async fn a_sweep_never_reaches_a_stand_in_of_another_fixture_with_the_same_marker() {
        // Scenarios run concurrently, and two of them can mark stand-ins for
        // the same runtime; each fixture sweeps only its own.
        let other = fixture(Arc::new(RetryInspector::default()));
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let lost = Marked::spawn(&fixture.root, "runtime-s-399");
        let other_runtime = Marked::spawn(&other.root, "runtime-s-399");
        persist_record(&fixture.root, "s-399", Some("runtime-s-399"));
        write_live_journal(
            &fixture.root,
            "s-399",
            dead_worker_with_realistic_start(),
            Some("runtime-s-399"),
        );
        let id = service_id("s-399", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Failed, None));

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-399").await;
        assert_eq!(runtime.state, RuntimeState::Lost);
        lost.wait_gone().await;
        assert!(
            other_runtime.alive(),
            "another fixture's stand-in is never swept"
        );
    }

    /// Rewrites the persisted journal of `session_id`'s worker as raw JSON.
    fn rewrite_journal(
        root: &Path,
        session_id: &str,
        worker_id: &str,
        edit: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>),
    ) {
        let path = root
            .join("state/workers")
            .join(session_id)
            .join(format!("{worker_id}.json"));
        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).expect("read journal"))
                .expect("journal json");
        edit(json.as_object_mut().expect("journal object"));
        std::fs::write(&path, json.to_string()).expect("rewrite journal");
    }

    /// A dead worker whose journal `edit` rewrites; asserts the journal
    /// is no evidence: nothing is swept, retired or declared lost.
    async fn assert_unusable_journal_proves_nothing(
        session_id: &str,
        edit: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>),
    ) {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let runtime_id = format!("runtime-{session_id}");
        let marked = Marked::spawn(&fixture.root, &runtime_id);
        persist_record(&fixture.root, session_id, Some(&runtime_id));
        write_live_journal(
            &fixture.root,
            session_id,
            dead_worker_with_realistic_start(),
            Some(&runtime_id),
        );
        rewrite_journal(
            &fixture.root,
            session_id,
            &format!("worker-{session_id}"),
            edit,
        );
        fixture.supervisor.script_job(
            service_id(session_id, TEST_GENERATION),
            present(ServiceState::Failed, None),
        );

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, session_id).await;
        assert_ne!(runtime.state, RuntimeState::Lost);
        assert!(marked.alive(), "nothing is swept without evidence");
        assert!(fixture.supervisor.retired().is_empty());
    }

    /// Schema 3 (never released) carries no generation, executable or
    /// version, so its journal cannot be generation evidence.
    #[tokio::test]
    async fn schema_three_journal_of_a_dead_worker_proves_nothing() {
        assert_unusable_journal_proves_nothing("s-303", |journal| {
            for key in ["executable", "version", "generation"] {
                journal.remove(key);
            }
            journal.insert("schema_version".to_owned(), 3.into());
        })
        .await;
    }

    /// A journal missing required evidence is a conflict, never proof
    /// that its worker terminated.
    #[tokio::test]
    async fn current_schema_journal_missing_its_generation_proves_nothing() {
        assert_unusable_journal_proves_nothing("s-304", |journal| {
            journal.remove("generation");
        })
        .await;
    }

    /// A schema older than the previous one is not evidence either.
    #[tokio::test]
    async fn schema_older_than_the_previous_proves_nothing() {
        assert_unusable_journal_proves_nothing("s-305", |journal| {
            journal.insert(
                "schema_version".to_owned(),
                (crate::runtime::lifecycle::WORKER_JOURNAL_SCHEMA_VERSION - 2).into(),
            );
        })
        .await;
    }

    /// A lifecycle hook the daemon runs for a session carries the
    /// session's `POHUNEK_SESSION_ID` but no worker marker. A crash sweep
    /// of the session's runtime while the hook runs leaves it alone and
    /// still confirms the cleanup.
    #[tokio::test]
    async fn crash_sweep_leaves_a_running_daemon_hook_of_the_session_alone() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let config_dir = fixture.root.join("hook-config");
        std::fs::create_dir_all(config_dir.join("hooks")).expect("create hook directory");
        let pid_file = fixture.root.join("hook.pid");
        std::fs::write(
            config_dir.join("hooks/session-start"),
            format!(
                "echo $$ > '{pid}.tmp'\nmv '{pid}.tmp' '{pid}'\nexec sleep {hold}\n",
                pid = pid_file.display(),
                hold = HOOK_RUN_BOUND.as_secs()
            ),
        )
        .expect("write session-start hook");
        let cwd = fixture.root.clone();
        let context = crate::worktree::HookContext {
            session_id: "s-312".to_owned(),
            project_id: None,
            agent: "shell".to_owned(),
            repo: None,
            worktree: None,
            branch: None,
            base_branch: None,
            stop_reason: None,
            activity: None,
            repo_layer: crate::worktree::RepoHookLayer::Run,
            search_path: crate::runtime::SearchPath::process(),
        };
        let runner = tokio::task::spawn_blocking(move || {
            let mut warnings = Vec::new();
            crate::worktree::run_hook(
                crate::worktree::HookEvent::SessionStart,
                &cwd,
                &context,
                HOOK_RUN_BOUND,
                Some(&config_dir),
                &mut warnings,
                None,
            );
            warnings
        });
        let hook_pid = super::wait_for_pid_file(&pid_file).await;
        let hook = HostInspector::new()
            .identity(hook_pid)
            .expect("inspect the hook")
            .expect("the hook runs");
        assert_in_fixture_view(hook_pid, &fixture.root);
        persist_record(&fixture.root, "s-312", Some("runtime-s-312"));
        write_live_journal(
            &fixture.root,
            "s-312",
            dead_worker_with_realistic_start(),
            Some("runtime-s-312"),
        );
        let id = service_id("s-312", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Failed, None));

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-312").await;
        let hook_alive = HostInspector::new()
            .is_running(hook)
            .expect("inspect the hook");
        crate::procwatch::scoped_host::kill_if_current(&HostInspector::new(), hook);
        let _warnings = runner.await.expect("hook runner joins");
        assert_eq!(runtime.state, RuntimeState::Lost);
        assert_eq!(runtime.loss_reason.as_deref(), Some(RUNTIME_LOST));
        assert!(hook_alive, "a daemon-run hook is never signalled");
        assert_eq!(fixture.supervisor.retired(), vec![id]);
    }

    /// A crashed worker released before `POHUNEK_WORKER_INSTANCE_ID`
    /// leaves descendants marked with its session but no worker instance
    /// this daemon reads. The sweep cannot attribute them, so it signals
    /// none of them and the runtime is lost with its cleanup unconfirmed.
    #[tokio::test]
    async fn crash_next_to_a_descendant_without_an_instance_marker_keeps_the_cleanup_unconfirmed() {
        if !pohunek_test_support::process_env::in_own_process() {
            return;
        }
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let (legacy, other_session, marked) = {
            let mut ambient = pohunek_test_support::process_env::ProcessEnv::lock();
            ambient
                .set("POHUNEK_DAEMON_ID", "ambient-daemon")
                .set("POHUNEK_SESSION_ID", "ambient-session")
                .set("POHUNEK_WORKER_ID", "ambient-worker")
                .set("POHUNEK_WORKER_INSTANCE_ID", "ambient-instance");
            let legacy = Marked::spawn_with(
                &fixture.root,
                &[
                    ("POHUNEK_SESSION_ID", "s-310"),
                    ("POHUNEK_WORKER_ID", "worker-s-310"),
                    ("POHUNEK_RUNTIME_ID", "runtime-s-310"),
                ],
            );
            let other_session = Marked::spawn_with(
                &fixture.root,
                &[
                    ("POHUNEK_SESSION_ID", "s-310-other"),
                    ("POHUNEK_WORKER_ID", "worker-s-310-other"),
                    ("POHUNEK_RUNTIME_ID", "runtime-s-310"),
                ],
            );
            let marked = Marked::spawn(&fixture.root, "explicit-instance");
            (legacy, other_session, marked)
        };
        persist_record(&fixture.root, "s-310", Some("runtime-s-310"));
        write_live_journal(
            &fixture.root,
            "s-310",
            dead_worker_with_realistic_start(),
            Some("runtime-s-310"),
        );
        let id = service_id("s-310", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Failed, None));

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-310").await;
        assert_eq!(runtime.state, RuntimeState::Lost);
        assert_eq!(
            runtime.loss_reason.as_deref(),
            Some(RUNTIME_LOST_CLEANUP_UNCONFIRMED)
        );
        assert!(
            legacy.alive(),
            "an unattributable descendant is never signalled"
        );
        assert!(
            other_session.alive(),
            "a process of another session is never signalled"
        );
        let inspector = HostInspector::new();
        for (process, session, worker) in [
            (&legacy, "s-310", "worker-s-310"),
            (&other_session, "s-310-other", "worker-s-310-other"),
        ] {
            assert_eq!(
                inspector
                    .ownership_markers(process.0)
                    .expect("legacy markers"),
                crate::procwatch::OwnershipMarkers {
                    session_id: Some(session.to_owned()),
                    worker_id: Some(worker.to_owned()),
                    ..Default::default()
                }
            );
        }
        assert_eq!(
            inspector
                .ownership_markers(marked.0)
                .expect("explicit markers"),
            crate::procwatch::OwnershipMarkers {
                worker_instance_id: Some("explicit-instance".to_owned()),
                ..Default::default()
            }
        );
    }

    #[tokio::test]
    async fn failed_sweep_is_still_lost_with_unconfirmed_cleanup() {
        let inspector = Arc::new(RetryInspector::default());
        inspector.fail_enumeration(true);
        let fixture =
            fixture(Arc::<RetryInspector>::clone(&inspector) as Arc<dyn ProcessInspector>);
        let marked = Marked::spawn(&fixture.root, "runtime-s-303");
        persist_record(&fixture.root, "s-303", Some("runtime-s-303"));
        write_live_journal(&fixture.root, "s-303", dead_worker(), Some("runtime-s-303"));

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-303").await;
        assert_eq!(runtime.state, RuntimeState::Lost);
        assert_eq!(
            runtime.loss_reason.as_deref(),
            Some(RUNTIME_LOST_CLEANUP_UNCONFIRMED)
        );
        assert!(marked.alive(), "an aborted sweep signals nothing");
    }

    #[tokio::test]
    async fn unreadable_markers_leave_the_runtime_lost_with_unconfirmed_cleanup() {
        let inspector = Arc::new(RetryInspector::default());
        inspector.fail_markers(true);
        let fixture =
            fixture(Arc::<RetryInspector>::clone(&inspector) as Arc<dyn ProcessInspector>);
        let marked = Marked::spawn(&fixture.root, "runtime-s-306");
        persist_record(&fixture.root, "s-306", Some("runtime-s-306"));
        write_live_journal(&fixture.root, "s-306", dead_worker(), Some("runtime-s-306"));

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-306").await;
        assert_eq!(runtime.state, RuntimeState::Lost);
        assert_eq!(
            runtime.loss_reason.as_deref(),
            Some(RUNTIME_LOST_CLEANUP_UNCONFIRMED)
        );
        // Processes that may survive keep the session from ending.
        let info = fixture
            .registry
            .inspect(&SessionId("s-306".to_owned()))
            .await
            .expect("inspect");
        assert_eq!(info.state, protocol::SessionState::Running);
        assert_eq!(info.activity, None);
        assert!(
            marked.alive(),
            "an unreadable marker is never a signal permit"
        );
    }

    /// A worker journaled in a boot that is over leaves no process behind, so
    /// processes with unreadable markers prove nothing against the loss: the
    /// session ends with the runtime instead of staying `running`.
    #[tokio::test]
    async fn a_worker_of_an_earlier_boot_ends_the_session_with_its_runtime() {
        let inspector = Arc::new(RetryInspector::default());
        inspector.fail_markers(true);
        let fixture =
            fixture(Arc::<RetryInspector>::clone(&inspector) as Arc<dyn ProcessInspector>);
        let marked = Marked::spawn(&fixture.root, "runtime-s-1723");
        persist_record(&fixture.root, "s-1723", Some("runtime-s-1723"));
        write_journal_record(
            &fixture.root,
            "s-1723",
            "worker-s-1723",
            TEST_GENERATION,
            dead_worker(),
            Some("runtime-s-1723"),
            |journal| {
                journal.boot_session_id = Some("00000000-0000-4000-8000-00000000dead".to_owned());
            },
        );

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let info = fixture
            .registry
            .inspect(&SessionId("s-1723".to_owned()))
            .await
            .expect("inspect");
        let runtime = info.runtime.expect("runtime");
        assert_eq!(runtime.state, RuntimeState::Lost);
        assert_eq!(runtime.loss_reason.as_deref(), Some(RUNTIME_LOST));
        assert_ne!(
            info.state,
            protocol::SessionState::Running,
            "the session ends with its lost runtime"
        );
        assert!(marked.alive(), "nothing is signalled for an earlier boot");
    }

    /// The journal of a worker newer than this build carries keys it does not
    /// know, and the daemon of the previous release read this build's
    /// `boot_session_id` the same way: unknown keys are ignored.
    #[tokio::test]
    async fn a_journal_with_a_key_this_build_does_not_know_is_read() {
        let fixture = fixture(Arc::new(RetryInspector::default()) as Arc<dyn ProcessInspector>);
        persist_record(&fixture.root, "s-17232", Some("runtime-s-17232"));
        write_journal_record(
            &fixture.root,
            "s-17232",
            "worker-s-17232",
            TEST_GENERATION,
            dead_worker(),
            Some("runtime-s-17232"),
            |_| {},
        );
        let path = fixture
            .root
            .join("state/workers/s-17232/worker-s-17232.json");
        let mut value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).expect("read the journal"))
                .expect("journal json");
        value["a_key_from_a_newer_worker"] = serde_json::json!("future");
        std::fs::write(&path, serde_json::to_vec(&value).expect("journal bytes"))
            .expect("rewrite the journal");

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-17232").await;
        assert_eq!(runtime.state, RuntimeState::Lost);
        assert_eq!(runtime.loss_reason.as_deref(), Some(RUNTIME_LOST));
    }

    /// A boot session id that is not in the exact shape of a platform boot
    /// identifier proves nothing, however much it differs from the host's.
    #[tokio::test]
    async fn a_malformed_boot_session_id_proves_nothing() {
        let shapes = [
            "",
            "a-boot-that-is-over",
            "00000000-0000-4000-8000-00000000dea",
            "00000000-0000-4000-8000-00000000dead0",
            " 00000000-0000-4000-8000-00000000dead",
            "00000000-0000-4000-8000-00000000deaz",
            "0000000000004000800000000000dead",
        ];
        for (index, shape) in shapes.into_iter().enumerate() {
            let inspector = Arc::new(RetryInspector::default());
            inspector.fail_markers(true);
            let fixture =
                fixture(Arc::<RetryInspector>::clone(&inspector) as Arc<dyn ProcessInspector>);
            let session = format!("s-1723{index}");
            let runtime_id = format!("runtime-{session}");
            let _marked = Marked::spawn(&fixture.root, &runtime_id);
            persist_record(&fixture.root, &session, Some(&runtime_id));
            write_journal_record(
                &fixture.root,
                &session,
                &format!("worker-{session}"),
                TEST_GENERATION,
                dead_worker(),
                Some(&runtime_id),
                |journal| journal.boot_session_id = Some(shape.to_owned()),
            );

            Box::pin(fixture.registry.reconcile_workers())
                .await
                .expect("reconcile");

            let runtime = runtime_of(&fixture.registry, &session).await;
            assert_eq!(
                runtime.loss_reason.as_deref(),
                Some(RUNTIME_LOST_CLEANUP_UNCONFIRMED),
                "{shape:?}"
            );
        }
    }

    /// Reconciles a lost worker whose journal records `boot_identity` and
    /// `boot_session_id` and returns the session's loss reason and state.
    async fn lost_session_of_boots(
        tag: &str,
        boot_identity: &str,
        boot_session_id: Option<&str>,
    ) -> (Option<String>, protocol::SessionState, bool) {
        let inspector = Arc::new(RetryInspector::default());
        inspector.fail_markers(true);
        let fixture =
            fixture(Arc::<RetryInspector>::clone(&inspector) as Arc<dyn ProcessInspector>);
        let session = format!("s-{tag}");
        let runtime_id = format!("runtime-{session}");
        let marked = Marked::spawn(&fixture.root, &runtime_id);
        persist_record(&fixture.root, &session, Some(&runtime_id));
        write_journal_record(
            &fixture.root,
            &session,
            &format!("worker-{session}"),
            TEST_GENERATION,
            dead_worker(),
            Some(&runtime_id),
            |journal| {
                journal.boot_identity = boot_identity.to_owned();
                journal.boot_session_id = boot_session_id.map(ToOwned::to_owned);
            },
        );

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let info = fixture
            .registry
            .inspect(&SessionId(session))
            .await
            .expect("inspect");
        (
            info.runtime.expect("runtime").loss_reason,
            info.state,
            marked.alive(),
        )
    }

    const OTHER_BOOT: &str = "00000000-0000-4000-8000-00000000beef";

    /// A journal from before `boot_session_id` falls back to its
    /// `boot_identity` when that is a boot UUID: on Linux it is the kernel
    /// boot id.
    #[tokio::test]
    async fn a_journal_without_a_boot_session_id_proves_a_reboot_by_its_boot_uuid() {
        let (reason, state, alive) = lost_session_of_boots("17411", OTHER_BOOT, None).await;

        assert_eq!(reason.as_deref(), Some(RUNTIME_LOST));
        assert_ne!(state, protocol::SessionState::Running);
        assert!(alive, "nothing is signalled for an earlier boot");
    }

    /// The boot of the host proves nothing, whatever the journal's shape of
    /// boot identity is, so a clock-based macOS value never counts.
    #[tokio::test]
    async fn a_boot_identity_that_is_not_a_boot_uuid_proves_nothing() {
        let current = HostInspector::new()
            .boot_session_id()
            .unwrap_or_else(|_| OTHER_BOOT.to_owned());
        for (index, identity) in [
            "1700000000.000000",
            "boot-test",
            "00000000-0000-4000-8000-00000000be",
        ]
        .into_iter()
        .chain([current.as_str()])
        .enumerate()
        {
            let (reason, state, _) =
                lost_session_of_boots(&format!("1742{index}"), identity, None).await;

            assert_eq!(
                reason.as_deref(),
                Some(RUNTIME_LOST_CLEANUP_UNCONFIRMED),
                "{identity:?}"
            );
            assert_eq!(state, protocol::SessionState::Running, "{identity:?}");
        }
    }

    /// A journaled `boot_session_id` decides alone: a malformed one is no
    /// proof and does not hand the decision to `boot_identity`, and a
    /// current one outranks a `boot_identity` of another boot.
    #[tokio::test]
    async fn the_boot_session_id_outranks_the_boot_identity() {
        let current = HostInspector::new()
            .boot_session_id()
            .unwrap_or_else(|_| OTHER_BOOT.to_owned());
        let (malformed, _, _) = lost_session_of_boots("17413", OTHER_BOOT, Some("garbage")).await;
        let (same_boot, _, _) =
            lost_session_of_boots("17414", OTHER_BOOT, Some(current.as_str())).await;

        assert_eq!(malformed.as_deref(), Some(RUNTIME_LOST_CLEANUP_UNCONFIRMED));
        assert_eq!(same_boot.as_deref(), Some(RUNTIME_LOST_CLEANUP_UNCONFIRMED));
    }

    /// A loss whose cleanup was left unconfirmed in one boot is resumed in a
    /// later one: the journal then names an earlier boot, so the cleanup
    /// proof finds no process of the runtime to sweep, however many
    /// unreadable-marker processes the host holds. The resume mints a new
    /// generation under the captured native conversation and signals
    /// nobody.
    #[tokio::test(start_paused = true)]
    async fn a_resume_of_an_unconfirmed_loss_from_an_earlier_boot_starts_a_new_generation() {
        const SESSION: &str = "s-1262";
        let (fixture, marked) = lost_runtime_with_unreadable_markers(SESSION).await;
        let id = SessionId(SESSION.to_owned());
        // The daemon never creates the configured base of the session TMPDIR
        // root, so the launch needs it to exist.
        super::create_private_dir(
            fixture
                .root
                .join(FIXTURE_TMP_ROOT)
                .parent()
                .expect("cache directory"),
        );
        // The persisted loss is `runtime_lost_cleanup_unconfirmed`; only the
        // boot the journal records changes, as if that loss had been
        // recorded before a reboot.
        write_journal_record(
            &fixture.root,
            SESSION,
            &format!("worker-{SESSION}"),
            TEST_GENERATION,
            dead_worker(),
            Some(&format!("runtime-{SESSION}")),
            |journal| {
                journal.boot_identity = OTHER_BOOT.to_owned();
                journal.boot_session_id = Some(OTHER_BOOT.to_owned());
            },
        );
        let before = runtime_of(&fixture.registry, SESSION).await;
        assert_eq!(
            before.loss_reason.as_deref(),
            Some(RUNTIME_LOST_CLEANUP_UNCONFIRMED)
        );

        // The start is held so the record persisted before it can be read;
        // no worker answers it, so the launch then ends in a refusal after
        // the cleanup proof and the mint.
        let gate = crate::runtime::lifecycle::tests::StartGate {
            session_id: Some(SESSION.to_owned()),
            entered: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
        };
        fixture.supervisor.hold_start(gate.clone());
        let store = Store::new(fixture.root.join("data/metadata.jsonl"));
        let held = async {
            guard("the held start", gate.entered.notified()).await;
            let native = store
                .load_sessions()
                .expect("load sessions")
                .into_iter()
                .find(|record| record.session_id == SESSION)
                .and_then(|record| record.recovery)
                .and_then(|binding| binding.native_session_id);
            gate.release.notify_one();
            native
        };
        let (resumed, native) = tokio::join!(fixture.registry.resume(&id), held);
        let refused = resumed.expect_err("the scripted start has no worker to answer");

        assert_eq!(
            refused.code,
            crate::runtime::lifecycle::WORKER_EXITED_BEFORE_READY,
            "an earlier boot confirms the cleanup, so only the launch fails: {refused:?}"
        );
        assert_eq!(
            native.as_deref(),
            Some("native-resume"),
            "the new generation is recorded under the captured native conversation"
        );
        let old = service_id(SESSION, TEST_GENERATION);
        let started = fixture.supervisor.started();
        assert!(
            started
                .iter()
                .any(|started| started != &old
                    && started.as_str().starts_with(&format!("{SESSION}."))),
            "a new generation of the session was started: {started:?}"
        );
        assert!(
            marked.alive(),
            "an unreadable-marker bystander is never signalled"
        );
    }

    /// Consent to unreadable-marker processes never signals them: the record
    /// is removed and the process keeps running.
    #[tokio::test]
    async fn accepting_unreadable_processes_removes_the_session_and_signals_none() {
        let inspector = Arc::new(RetryInspector::default());
        inspector.fail_markers(true);
        let fixture =
            fixture(Arc::<RetryInspector>::clone(&inspector) as Arc<dyn ProcessInspector>);
        let marked = Marked::spawn(&fixture.root, "runtime-s-17415");
        persist_record(&fixture.root, "s-17415", Some("runtime-s-17415"));
        write_live_journal(
            &fixture.root,
            "s-17415",
            dead_worker_with_realistic_start(),
            Some("runtime-s-17415"),
        );
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        let id = SessionId("s-17415".to_owned());

        let refused = fixture
            .registry
            .remove_with(&id, crate::session::UnconfirmedCleanup::Refuse)
            .await
            .expect_err("without consent the unreadable process refuses the removal");
        assert_eq!(refused.code, SUPERVISION_AMBIGUOUS, "{refused:?}");
        assert!(marked.alive());

        let removed = fixture
            .registry
            .remove_with(&id, crate::session::UnconfirmedCleanup::Accept)
            .await
            .expect("consent lets the removal proceed");

        assert!(removed.removed, "{removed:?}");
        assert!(
            !removed.accepted_unconfirmed_processes.is_empty(),
            "{removed:?}"
        );
        assert!(marked.alive(), "an accepted process is never signalled");
    }

    /// A journal from the boot the host is in now proves nothing about
    /// processes with unreadable markers, so the session stays `running`.
    #[tokio::test]
    async fn a_worker_of_the_current_boot_keeps_the_unconfirmed_cleanup() {
        let inspector = Arc::new(RetryInspector::default());
        inspector.fail_markers(true);
        let fixture =
            fixture(Arc::<RetryInspector>::clone(&inspector) as Arc<dyn ProcessInspector>);
        let _marked = Marked::spawn(&fixture.root, "runtime-s-17231");
        persist_record(&fixture.root, "s-17231", Some("runtime-s-17231"));
        let current = HostInspector::new().boot_session_id().ok();
        write_journal_record(
            &fixture.root,
            "s-17231",
            "worker-s-17231",
            TEST_GENERATION,
            dead_worker(),
            Some("runtime-s-17231"),
            |journal| journal.boot_session_id = current,
        );

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-17231").await;
        assert_eq!(runtime.state, RuntimeState::Lost);
        assert_eq!(
            runtime.loss_reason.as_deref(),
            Some(RUNTIME_LOST_CLEANUP_UNCONFIRMED)
        );
    }

    /// Reconciles a lost worker whose journal names the given boot and
    /// manager and returns the lost runtime.
    async fn lost_runtime_of_manager(
        tag: &str,
        boot_identity: Option<String>,
        boot_session_id: Option<String>,
        manager: Option<(u32, u64)>,
    ) -> protocol::SessionRuntime {
        let fixture = fixture(Arc::new(RetryInspector::default()) as Arc<dyn ProcessInspector>);
        let runtime_id = format!("runtime-{tag}");
        persist_record(&fixture.root, tag, Some(&runtime_id));
        write_journal_record(
            &fixture.root,
            tag,
            &format!("worker-{tag}"),
            TEST_GENERATION,
            dead_worker(),
            Some(&runtime_id),
            |journal| {
                if let Some(boot_identity) = boot_identity {
                    journal.boot_identity = boot_identity;
                }
                journal.boot_session_id = boot_session_id;
                journal.worker_manager =
                    manager.map(|(pid, start)| pohunek_session_worker::WorkerManager {
                        pid,
                        start_identity: start.to_string(),
                    });
            },
        );

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        runtime_of(&fixture.registry, tag).await
    }

    fn current_boot_identity() -> String {
        HostInspector::new()
            .boot_identity()
            .expect("the host names its boot")
            .to_string()
    }

    /// The user manager that held a journaled worker is gone within the
    /// boot the worker recorded, and no manager verdict exists.
    #[tokio::test]
    async fn a_user_manager_gone_within_the_boot_is_the_cause_of_the_loss() {
        let runtime = lost_runtime_of_manager(
            "s-4221",
            Some(current_boot_identity()),
            HostInspector::new().boot_session_id().ok(),
            Some(dead_worker()),
        )
        .await;
        assert_eq!(runtime.state, RuntimeState::Lost);
        assert_eq!(runtime.loss_cause.as_deref(), Some("user_manager_lost"));
        assert_eq!(runtime.exit, None, "a loss cause never rides with an exit");
    }

    /// The user manager that held the worker is gone, so its cgroup tree
    /// is too: a sweep that cannot read every marker does not keep the
    /// loss unproven.
    #[tokio::test]
    async fn a_gone_user_manager_ends_the_session_although_the_sweep_is_unconfirmed() {
        let inspector = Arc::new(RetryInspector::default());
        inspector.fail_markers(true);
        let fixture =
            fixture(Arc::<RetryInspector>::clone(&inspector) as Arc<dyn ProcessInspector>);
        let _marked = Marked::spawn(&fixture.root, "runtime-s-4236");
        persist_record(&fixture.root, "s-4236", Some("runtime-s-4236"));
        let (manager_pid, manager_start) = dead_worker();
        write_journal_record(
            &fixture.root,
            "s-4236",
            "worker-s-4236",
            TEST_GENERATION,
            dead_worker(),
            Some("runtime-s-4236"),
            |journal| {
                journal.boot_identity = current_boot_identity();
                journal.boot_session_id = HostInspector::new().boot_session_id().ok();
                journal.worker_manager = Some(pohunek_session_worker::WorkerManager {
                    pid: manager_pid,
                    start_identity: manager_start.to_string(),
                });
            },
        );

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let info = fixture
            .registry
            .inspect(&SessionId("s-4236".to_owned()))
            .await
            .expect("inspect");
        assert_eq!(info.state, protocol::SessionState::Failed);
        let runtime = info.runtime.expect("runtime");
        assert_eq!(runtime.state, RuntimeState::Lost);
        assert_eq!(runtime.loss_reason.as_deref(), Some(RUNTIME_LOST));
        assert_eq!(runtime.loss_cause.as_deref(), Some("user_manager_lost"));
    }

    /// A sweep that did not finish its look at the processes (an
    /// enumeration or inspection error) proves nothing about them, so the
    /// gone manager does not end the session: resume still makes its own
    /// confirmed sweep.
    #[tokio::test]
    async fn a_gone_user_manager_does_not_end_the_session_when_the_sweep_failed() {
        for tag in ["s-4237"] {
            let inspector = Arc::new(RetryInspector::default());
            inspector.fail_enumeration(true);
            let fixture =
                fixture(Arc::<RetryInspector>::clone(&inspector) as Arc<dyn ProcessInspector>);
            let runtime_id = format!("runtime-{tag}");
            let marked = Marked::spawn(&fixture.root, &runtime_id);
            persist_record(&fixture.root, tag, Some(&runtime_id));
            let (manager_pid, manager_start) = dead_worker();
            write_journal_record(
                &fixture.root,
                tag,
                &format!("worker-{tag}"),
                TEST_GENERATION,
                dead_worker(),
                Some(&runtime_id),
                |journal| {
                    journal.boot_identity = current_boot_identity();
                    journal.boot_session_id = HostInspector::new().boot_session_id().ok();
                    journal.worker_manager = Some(pohunek_session_worker::WorkerManager {
                        pid: manager_pid,
                        start_identity: manager_start.to_string(),
                    });
                },
            );

            Box::pin(fixture.registry.reconcile_workers())
                .await
                .expect("reconcile");

            let info = fixture
                .registry
                .inspect(&SessionId(tag.to_owned()))
                .await
                .expect("inspect");
            assert_eq!(info.state, protocol::SessionState::Running, "{tag}");
            let runtime = info.runtime.expect("runtime");
            assert_eq!(runtime.state, RuntimeState::Lost, "{tag}");
            assert_eq!(
                runtime.loss_reason.as_deref(),
                Some(RUNTIME_LOST_CLEANUP_UNCONFIRMED),
                "{tag}"
            );
            assert_eq!(
                runtime.loss_cause.as_deref(),
                Some("user_manager_lost"),
                "{tag}"
            );
            assert!(marked.alive(), "{tag}: a failed sweep signals nothing");
        }
    }

    /// A manager that still runs explains nothing, so the loss stays
    /// unexplained rather than blamed on it.
    #[tokio::test]
    async fn a_running_user_manager_leaves_the_loss_unexplained() {
        let runtime = lost_runtime_of_manager(
            "s-4222",
            Some(current_boot_identity()),
            HostInspector::new().boot_session_id().ok(),
            Some(own_identity()),
        )
        .await;
        assert_eq!(runtime.state, RuntimeState::Lost);
        assert_eq!(runtime.loss_cause, None);
    }

    /// A journal without a manager (an older worker, launchd, a direct
    /// child) and a manager identity from another boot prove nothing.
    #[tokio::test]
    async fn a_journal_without_a_usable_manager_leaves_the_loss_unexplained() {
        let without = lost_runtime_of_manager(
            "s-4223",
            Some(current_boot_identity()),
            HostInspector::new().boot_session_id().ok(),
            None,
        )
        .await;
        assert_eq!(without.state, RuntimeState::Lost);
        assert_eq!(without.loss_cause, None);

        let other_boot = lost_runtime_of_manager(
            "s-4224",
            Some("another-boot".to_owned()),
            None,
            Some(dead_worker()),
        )
        .await;
        assert_eq!(other_boot.state, RuntimeState::Lost);
        assert_eq!(
            other_boot.loss_cause, None,
            "a manager pid of another boot could name an unrelated process"
        );
    }

    /// The host booted again after the worker started, so the whole user
    /// manager went with it.
    #[tokio::test]
    async fn a_host_that_booted_again_is_the_cause_of_the_loss() {
        let runtime = lost_runtime_of_manager(
            "s-4225",
            None,
            Some("00000000-0000-4000-8000-00000000dead".to_owned()),
            Some(dead_worker()),
        )
        .await;
        assert_eq!(runtime.state, RuntimeState::Lost);
        assert_eq!(runtime.loss_cause.as_deref(), Some("host_restarted"));
        assert_eq!(runtime.exit, None);
    }

    /// A session that was already lost when the daemon started is announced
    /// again to the event stream, but no notification exists for it and
    /// none is created: it is not a new loss.
    #[tokio::test]
    async fn a_lost_record_found_at_startup_is_not_a_new_loss_to_notify() {
        use crate::notifications::{spawn_projector, AttentionCoordinator, NotificationService};
        use crate::shutdown::DaemonShutdown;

        let fixture = fixture(Arc::new(RetryInspector::default()) as Arc<dyn ProcessInspector>);
        persist_record(&fixture.root, "s-4241", Some("runtime-s-4241"));
        write_journal_record(
            &fixture.root,
            "s-4241",
            "worker-s-4241",
            TEST_GENERATION,
            dead_worker(),
            Some("runtime-s-4241"),
            |journal| {
                journal.boot_session_id = Some("00000000-0000-4000-8000-00000000dead".to_owned());
            },
        );
        // The record is stored as lost by a daemon that created no
        // notification for it.
        let store = Store::new(fixture.root.join("data/metadata.jsonl"));
        let mut record = store
            .load_sessions()
            .expect("load store")
            .into_iter()
            .find(|record| record.session_id == "s-4241")
            .expect("record");
        record.info.state = protocol::SessionState::Failed;
        record.runtime.state = RuntimeState::Lost;
        record.info.runtime = Some(protocol::SessionRuntime {
            state: RuntimeState::Lost,
            runtime_generation: protocol::RuntimeGeneration::new(1),
            worker_id: record.runtime.worker_id.clone(),
            worker_instance_id: record.runtime.worker_instance_id.clone(),
            started_at: None,
            last_connected_at: None,
            loss_reason: Some("runtime_lost".to_owned()),
            exit: None,
            loss_cause: Some("host_restarted".to_owned()),
            generation_recorded: None,
        });
        store.record_session(&record).expect("store failed+lost");
        let notifications = NotificationService::open(&fixture.root.join("notifications"))
            .expect("open notification service");

        let tasks = DaemonShutdown::default();
        let projector = spawn_projector(
            &tasks,
            &fixture.registry,
            notifications.clone(),
            AttentionCoordinator::disconnected(),
        );
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("start");
        projector.stop().await;

        let runtime = runtime_of(&fixture.registry, "s-4241").await;
        assert_eq!(runtime.state, RuntimeState::Lost);
        let records = notifications
            .list(protocol::NotificationListParams::default())
            .expect("list notifications")
            .notifications;
        assert!(records.is_empty(), "{records:#?}");
    }

    /// Attention records a previous daemon left open name a crashed session
    /// (lost runtime after a host restart), a stopped one and one that no
    /// longer exists. After startup reconciliation none of them is open, so
    /// no client lists a needs-you notification for a session that is gone.
    #[tokio::test]
    async fn attention_records_left_open_for_dead_sessions_are_acknowledged_at_startup() {
        use crate::notifications::{resolve_stale_attention, NotificationService};

        let fixture = fixture(Arc::new(RetryInspector::default()) as Arc<dyn ProcessInspector>);
        persist_record(&fixture.root, "s-4251", Some("runtime-s-4251"));
        write_journal_record(
            &fixture.root,
            "s-4251",
            "worker-s-4251",
            TEST_GENERATION,
            dead_worker(),
            Some("runtime-s-4251"),
            |journal| {
                journal.boot_session_id = Some("00000000-0000-4000-8000-00000000dead".to_owned());
            },
        );
        persist_record(&fixture.root, "s-4252", None);
        let store = Store::new(fixture.root.join("data/metadata.jsonl"));
        let mut stopped = store
            .load_sessions()
            .expect("load store")
            .into_iter()
            .find(|record| record.session_id == "s-4252")
            .expect("record");
        stopped.info.state = protocol::SessionState::Stopped;
        store.record_session(&stopped).expect("store stopped");

        let notifications = NotificationService::open(&fixture.root.join("notifications"))
            .expect("open notification service");
        for session in ["s-4251", "s-4252", "s-4253"] {
            notifications
                .create(
                    serde_json::from_value(serde_json::json!({
                        "source": {
                            "provider": "pohunek",
                            "provider_event": "agent_state",
                            "host_local_source_id": format!("projector:{session}:agent_blocked:1")
                        },
                        "kind": "agent_blocked",
                        "severity": "action_required",
                        "title": "Needs you",
                        "body": format!("Session {session} is waiting."),
                        "session_id": session,
                        "dedupe_key": format!("attention:{session}")
                    }))
                    .expect("create params"),
                )
                .expect("seed an open attention record");
        }
        let unread = || {
            notifications
                .list(protocol::NotificationListParams {
                    status: Some(protocol::NotificationStatus::Unread),
                    ..protocol::NotificationListParams::default()
                })
                .expect("list notifications")
                .notifications
        };
        assert_eq!(unread().len(), 3);

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("start");
        let resolved = resolve_stale_attention(&fixture.registry, &notifications).await;

        assert_eq!(resolved, 3);
        let still_open = unread();
        assert!(still_open.is_empty(), "{still_open:#?}");
    }

    /// A sweep that settles for many polls logs one `info` summary, however
    /// many polls it took; the polls themselves log at `debug`.
    #[tokio::test(start_paused = true)]
    async fn a_settling_sweep_logs_one_info_summary_whatever_the_poll_count() {
        let inspector = Arc::new(RetryInspector::default());
        inspector.fail_markers(true);
        let fixture =
            fixture(Arc::<RetryInspector>::clone(&inspector) as Arc<dyn ProcessInspector>);
        let _marked = Marked::spawn(&fixture.root, "runtime-s-1329");
        persist_record(&fixture.root, "s-1329", Some("runtime-s-1329"));
        write_live_journal(
            &fixture.root,
            "s-1329",
            dead_worker(),
            Some("runtime-s-1329"),
        );
        let logs = crate::runtime::lifecycle::tests::LogCapture::default();
        let _subscriber = logs.install();

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let text = logs.text();
        let summaries = text
            .lines()
            .filter(|line| {
                line.contains(" INFO ") && line.contains("swept processes of a lost runtime")
            })
            .collect::<Vec<_>>();
        assert_eq!(summaries.len(), 1, "one summary per sweep: {text}");
        assert!(
            summaries[0].contains("sweep.settled=false"),
            "{}",
            summaries[0]
        );
        assert!(
            summaries[0].contains("sweep.unreadable=1"),
            "{}",
            summaries[0]
        );
        let polls = text.matches("sweep pass of a lost runtime").count();
        assert!(polls > 2, "the settle polled many times at debug: {polls}");
        assert!(
            !text.lines().any(
                |line| line.contains(" INFO ") && line.contains("sweep pass of a lost runtime")
            ),
            "no poll logs at info: {text}"
        );
    }

    /// A bystander that has run longer than the sweep grace cannot be caught
    /// between images, so the sweep leaves the cleanup unconfirmed at once
    /// instead of waiting out the settle window.
    #[tokio::test(start_paused = true)]
    async fn an_old_unreadable_process_does_not_hold_the_sweep_for_the_settle_window() {
        let inspector = Arc::new(RetryInspector::default());
        inspector.set_age(Some(SLOW_SWEEP_GRACE * 2));
        let started = tokio::time::Instant::now();

        let (_fixture, _marked) = lost_runtime_over("s-1368", Arc::clone(&inspector)).await;

        let waited = started.elapsed();
        assert!(
            waited < SLOW_SWEEP_GRACE / 4,
            "an old candidate is not waited for: {waited:?}"
        );
    }

    /// A bystander inside the exec window, or one whose age the host cannot
    /// tell, still gets the settle window.
    #[tokio::test(start_paused = true)]
    async fn a_young_or_unaged_unreadable_process_still_gets_the_settle_window() {
        for age in [Some(Duration::ZERO), None] {
            let inspector = Arc::new(RetryInspector::default());
            inspector.set_age(age);
            let started = tokio::time::Instant::now();

            let (_fixture, _marked) = lost_runtime_over("s-1368", Arc::clone(&inspector)).await;

            assert!(
                started.elapsed() >= SLOW_SWEEP_GRACE,
                "age {age:?} settles for the grace: {:?}",
                started.elapsed()
            );
        }
    }

    /// An old process whose markers read as unobservable is caught between
    /// executable images: the sweep keeps polling and ends it once it reads
    /// again, however old the process is.
    #[tokio::test]
    async fn an_old_process_between_images_is_swept_once_it_reads_again() {
        let inspector = Arc::new(RetryInspector::default());
        inspector.unobservable_for(12);
        inspector.set_age(Some(SLOW_SWEEP_GRACE * 2));
        let fixture = fixture_graced(
            Arc::<RetryInspector>::clone(&inspector) as Arc<dyn ProcessInspector>,
            None,
            ScriptedSupervisor::scripted(),
            crate::session::supervision::SUPERVISION_RETRY_INITIAL,
            SLOW_SWEEP_GRACE,
            crate::agent::host::fixture::compiled_in_host(),
        );
        let marked = Marked::spawn(&fixture.root, "runtime-s-13691");
        persist_record(&fixture.root, "s-13691", Some("runtime-s-13691"));
        write_live_journal(
            &fixture.root,
            "s-13691",
            dead_worker_with_realistic_start(),
            Some("runtime-s-13691"),
        );
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        marked.wait_gone().await;
        let runtime = runtime_of(&fixture.registry, "s-13691").await;
        assert_ne!(
            runtime.loss_reason.as_deref(),
            Some(RUNTIME_LOST_CLEANUP_UNCONFIRMED),
            "the process read again inside the sweep grace"
        );
    }

    /// An old process that stays unobservable past the sweep grace is not
    /// ruled out: the sweep ends fail closed at the grace, the process
    /// keeps blocking the cleanup and is never signalled.
    #[tokio::test(start_paused = true)]
    async fn an_old_unobservable_process_blocks_the_cleanup_for_the_whole_grace() {
        let inspector = Arc::new(RetryInspector::default());
        inspector.markers_unobservable(true);
        inspector.set_age(Some(SLOW_SWEEP_GRACE * 2));
        let started = tokio::time::Instant::now();

        let (_fixture, marked) = lost_runtime_over("s-13693", Arc::clone(&inspector)).await;

        assert!(
            started.elapsed() >= SLOW_SWEEP_GRACE,
            "an unobservable candidate gets the grace: {:?}",
            started.elapsed()
        );
        assert!(
            marked.alive(),
            "an unreadable marker is never a signal permit"
        );
    }

    /// The blockers a refused removal recorded belong to the generation it
    /// swept: once the session names another generation, a retry scans
    /// again instead of trusting them.
    #[tokio::test]
    async fn cached_blockers_do_not_outlive_their_generation() {
        let inspector = Arc::new(RetryInspector::default());
        inspector.fail_markers(true);
        inspector.set_age(Some(SLOW_SWEEP_GRACE * 2));
        let fixture =
            fixture(Arc::<RetryInspector>::clone(&inspector) as Arc<dyn ProcessInspector>);
        let _bystander = Marked::spawn(&fixture.root, "runtime-s-13692");
        persist_removal_intent(&fixture.root, "s-13692", Some("runtime-s-13692"));
        write_live_journal(
            &fixture.root,
            "s-13692",
            dead_worker_with_realistic_start(),
            Some("runtime-s-13692"),
        );
        fixture.supervisor.script_job(
            service_id("s-13692", TEST_GENERATION),
            present(ServiceState::Failed, None),
        );
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        let id = SessionId("s-13692".to_owned());
        assert!(
            !fixture.registry.retry_supervised_session(&id).await,
            "the removal stays refused"
        );
        let unchanged = inspector.table_scans();
        assert!(
            !fixture.registry.retry_supervised_session(&id).await,
            "the removal stays refused"
        );
        assert_eq!(
            inspector.table_scans(),
            unchanged,
            "same generation: no scan"
        );

        fixture
            .registry
            .inner
            .sessions
            .lock()
            .await
            .get_mut(&id)
            .expect("the refused removal keeps the session listed")
            .job = None;
        fixture.registry.retry_supervised_session(&id).await;

        assert!(
            inspector.table_scans() > unchanged,
            "another generation scans again"
        );
    }

    /// The process-table scans of a sweep run on the blocking pool, never
    /// inside an async task.
    #[tokio::test(start_paused = true)]
    async fn sweep_scans_do_not_run_on_the_async_executor() {
        let inspector = Arc::new(RetryInspector::default());
        inspector.set_age(Some(SLOW_SWEEP_GRACE * 2));
        inspector.pin_executor_thread();

        let (_fixture, _marked) = lost_runtime_over("s-1368", Arc::clone(&inspector)).await;

        assert!(inspector.scans() > 0, "the sweep scanned the process table");
        assert!(
            !inspector.scanned_on_executor(),
            "a scan ran inside an async task"
        );
    }

    /// Removals blocked only by the same unreadable bystanders do not rescan
    /// the process table on each retry round, and finish once the
    /// bystander is gone.
    #[tokio::test]
    async fn pending_removals_blocked_by_an_unchanged_bystander_do_not_rescan() {
        const SESSIONS: [&str; 3] = ["s-13681", "s-13682", "s-13683"];
        let inspector = Arc::new(RetryInspector::default());
        inspector.fail_markers(true);
        inspector.set_age(Some(SLOW_SWEEP_GRACE * 2));
        let fixture =
            fixture(Arc::<RetryInspector>::clone(&inspector) as Arc<dyn ProcessInspector>);
        let bystander = Marked::spawn(&fixture.root, "runtime-s-13681");
        for session_id in SESSIONS {
            let runtime = format!("runtime-{session_id}");
            persist_removal_intent(&fixture.root, session_id, Some(&runtime));
            write_live_journal(
                &fixture.root,
                session_id,
                dead_worker_with_realistic_start(),
                Some(&runtime),
            );
            fixture.supervisor.script_job(
                service_id(session_id, TEST_GENERATION),
                present(ServiceState::Failed, None),
            );
        }
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        for session_id in SESSIONS {
            fixture
                .registry
                .inspect(&SessionId(session_id.to_owned()))
                .await
                .expect("a refused removal keeps the session listed");
        }
        let scans_after_refusal = inspector.table_scans();

        for _round in 0..3 {
            for session_id in SESSIONS {
                let settled = fixture
                    .registry
                    .retry_supervised_session(&SessionId(session_id.to_owned()))
                    .await;
                assert!(
                    !settled,
                    "{session_id} stays pending while the bystander runs"
                );
            }
        }

        assert_eq!(
            inspector.table_scans(),
            scans_after_refusal,
            "retry rounds with an unchanged candidate set do not scan"
        );
        crate::procwatch::scoped_host::kill_if_current(&HostInspector::new(), bystander.1);
        bystander.wait_gone().await;
        for session_id in SESSIONS {
            let settled = fixture
                .registry
                .retry_supervised_session(&SessionId(session_id.to_owned()))
                .await;
            assert!(settled, "{session_id} finishes once the bystander is gone");
            fixture
                .registry
                .inspect(&SessionId(session_id.to_owned()))
                .await
                .expect_err("the finished removal leaves the registry");
        }
    }

    /// Sweep grace of the resume scenarios: above the SDK client's
    /// ordinary 5 s request timeout, so the refusal arrives after it.
    const SLOW_SWEEP_GRACE: Duration = Duration::from_secs(8);

    /// Serves the registry of `fixture` on a control socket below its root
    /// and returns an SDK client connected to it. The server task ends with
    /// the test runtime.
    async fn control_client(
        fixture: &Fixture,
        options: pohunek_client::ClientOptions,
    ) -> pohunek_client::Client {
        let socket = fixture.root.join("c.sock");
        let state = crate::api::DaemonState::new(
            crate::api::HealthInfo::new("test"),
            fixture.registry.clone(),
            Arc::new(crate::governance::HostGovernanceService::open_test()),
            crate::test_support::overlay_registry(),
            crate::api::OverlaySource::Default,
        );
        let server = crate::api::ControlServer::bind_with_state(&socket, state)
            .await
            .expect("bind the control socket");
        tokio::spawn(server.serve(
            crate::api::ConnectionTasks::new(
                "control_connections",
                &tokio_util::sync::CancellationToken::new(),
            ),
            std::future::pending(),
        ));
        pohunek_client::Client::connect_local_with_options(&socket, options)
            .await
            .expect("connect the control client")
    }

    /// A lost runtime whose only remaining marked processes have unreadable
    /// markers, so a resume must sweep for [`SLOW_SWEEP_GRACE`] before it
    /// refuses.
    async fn lost_runtime_with_unreadable_markers(session_id: &str) -> (Fixture, Marked) {
        let inspector = Arc::new(RetryInspector::default());
        lost_runtime_over(session_id, inspector).await
    }

    /// [`lost_runtime_with_unreadable_markers`] over `inspector`, whose
    /// markers are unreadable.
    async fn lost_runtime_over(
        session_id: &str,
        inspector: Arc<RetryInspector>,
    ) -> (Fixture, Marked) {
        inspector.fail_markers(true);
        let fixture = fixture_graced(
            Arc::<RetryInspector>::clone(&inspector) as Arc<dyn ProcessInspector>,
            None,
            ScriptedSupervisor::scripted(),
            crate::session::supervision::SUPERVISION_RETRY_INITIAL,
            SLOW_SWEEP_GRACE,
            crate::agent::host::fixture::compiled_in_host(),
        );
        let runtime = format!("runtime-{session_id}");
        let marked = Marked::spawn(&fixture.root, &runtime);
        let mut record = persist_record(&fixture.root, session_id, Some(&runtime));
        record.info.native_session_id = Some("native-resume".to_owned());
        record
            .recovery
            .as_mut()
            .expect("recovery binding")
            .native_session_id = Some("native-resume".to_owned());
        // The relaunch plan resolves the frozen program before the sweep
        // runs, so the record names an executable of its own instead of
        // the host's `codex`.
        let program = fixture.root.join("resume-agent");
        crate::session::tests::write_executable(&program, "#!/bin/sh\nexit 0\n");
        record.recovery.as_mut().expect("recovery binding").program = program.display().to_string();
        Store::new(fixture.root.join("data/metadata.jsonl"))
            .record_session(&record)
            .expect("persist the resumable record");
        write_live_journal(&fixture.root, session_id, dead_worker(), Some(&runtime));
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        let lost = runtime_of(&fixture.registry, session_id).await;
        assert_eq!(lost.state, RuntimeState::Lost);
        assert_eq!(
            lost.loss_reason.as_deref(),
            Some(RUNTIME_LOST_CLEANUP_UNCONFIRMED)
        );
        (fixture, marked)
    }

    /// A resume whose cleanup sweep outlasts the client's ordinary 5 s
    /// request timeout returns the daemon's refusal, which names the
    /// unreadable-marker processes, instead of `request_timeout`.
    #[tokio::test(start_paused = true)]
    async fn a_resume_refused_after_a_slow_sweep_names_the_unreadable_processes() {
        let (fixture, marked) = lost_runtime_with_unreadable_markers("s-1328").await;
        let mut client = control_client(
            &fixture,
            pohunek_client::ClientOptions::default()
                .with_origin_source(pohunek_client::OriginSource::Omitted),
        )
        .await;

        let refused = client
            .session_resume(SessionId("s-1328".to_owned()))
            .await
            .expect_err("unreadable markers leave the cleanup unconfirmed");

        let pohunek_client::ClientError::Protocol(refused) = refused else {
            panic!("the daemon's refusal is returned, not a transport error: {refused:?}");
        };
        assert_eq!(refused.code, SUPERVISION_AMBIGUOUS, "{refused:?}");
        assert!(
            refused.msg.contains(&format!("pid {}", marked.0)),
            "the refusal names the unreadable candidate: {refused:?}"
        );
        assert!(
            marked.alive(),
            "an unreadable marker is never a signal permit"
        );
    }

    /// Startup reconciles every record before the daemon binds its socket
    /// and reports readiness, so the wait for unreadable-marker processes is
    /// shared by all the runtimes it sweeps: one persistent candidate that
    /// blocks every crashed runtime delays readiness by one sweep grace,
    /// not by one grace per runtime, and every runtime still ends with its
    /// cleanup unconfirmed. The clock is paused, so the elapsed time is the
    /// virtual time the sweeps waited: one full grace for the candidate to
    /// exit, and nothing more.
    #[tokio::test(start_paused = true)]
    async fn startup_waits_one_sweep_grace_for_unreadable_processes_across_crashed_runtimes() {
        const SESSIONS: [&str; 4] = ["s-395", "s-396", "s-397", "s-398"];
        let inspector = Arc::new(RetryInspector::default());
        inspector.fail_markers(true);
        let fixture =
            fixture(Arc::<RetryInspector>::clone(&inspector) as Arc<dyn ProcessInspector>);
        let marked = Marked::spawn(&fixture.root, "runtime-s-395");
        for session_id in SESSIONS {
            let runtime = format!("runtime-{session_id}");
            persist_record(&fixture.root, session_id, Some(&runtime));
            write_live_journal(&fixture.root, session_id, dead_worker(), Some(&runtime));
        }

        let started = tokio::time::Instant::now();
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        let elapsed = started.elapsed();

        assert!(
                (SWEEP_GRACE..SWEEP_GRACE * 2).contains(&elapsed),
                "startup waited {elapsed:?} for unreadable processes; one sweep grace is {SWEEP_GRACE:?}"
            );
        for session_id in SESSIONS {
            let runtime = runtime_of(&fixture.registry, session_id).await;
            assert_eq!(runtime.state, RuntimeState::Lost, "{session_id}");
            assert_eq!(
                runtime.loss_reason.as_deref(),
                Some(RUNTIME_LOST_CLEANUP_UNCONFIRMED),
                "{session_id}"
            );
        }
        assert!(
            marked.alive(),
            "an unreadable marker is never a signal permit"
        );
    }

    #[tokio::test]
    async fn mismatched_job_definition_fails_closed() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let marked = Marked::spawn(&fixture.root, "runtime-s-304");
        persist_record(&fixture.root, "s-304", Some("runtime-s-304"));
        write_live_journal(&fixture.root, "s-304", dead_worker(), Some("runtime-s-304"));
        fixture.supervisor.script_job(
            service_id("s-304", TEST_GENERATION),
            present(
                ServiceState::Stopped,
                Some(DefinitionFacts {
                    executable: PathBuf::from("/opt/other/pohunek-sessiond"),
                    arguments: vec![
                        "--session-id".to_owned(),
                        "s-304".to_owned(),
                        "--worker-generation".to_owned(),
                        TEST_GENERATION.to_owned(),
                    ],
                }),
            ),
        );

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-304").await;
        assert_eq!(runtime.state, RuntimeState::Conflict);
        assert_eq!(runtime.loss_reason.as_deref(), Some(IDENTITY_MISMATCH));
        assert!(fixture.supervisor.retired().is_empty());
        assert!(marked.alive());
    }

    #[tokio::test]
    async fn live_worker_behind_a_foreign_job_definition_is_not_adopted() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let runtime_root = fixture.root.join("runtime/workers");
        let (controller, worker_instance_id, _child_pid, server_task) =
            spawn_initialized_worker(&fixture.root, &runtime_root, "s-305", "worker-s-305").await;
        persist_record(&fixture.root, "s-305", Some(worker_instance_id.as_str()));
        drop(controller);
        fixture.supervisor.script_job(
            service_id("s-305", TEST_GENERATION),
            present(
                ServiceState::Running,
                Some(DefinitionFacts {
                    executable: PathBuf::from(TEST_WORKER_EXECUTABLE),
                    arguments: vec![
                        "--session-id".to_owned(),
                        "s-999".to_owned(),
                        "--worker-generation".to_owned(),
                        TEST_GENERATION.to_owned(),
                    ],
                }),
            ),
        );

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-305").await;
        assert_eq!(runtime.state, RuntimeState::Conflict);
        assert_eq!(runtime.loss_reason.as_deref(), Some(IDENTITY_MISMATCH));
        crate::runtime::Worker::connect(
            &runtime_root
                .join("s-305")
                .join(pohunek_paths::WORKER_SOCKET_NAME),
            "s-305",
            "mismatch-probe",
        )
        .await
        .expect("the unadopted worker stays alive");
        server_task.abort();
    }

    #[tokio::test]
    async fn live_worker_of_the_record_generation_is_adopted_without_supervisor_evidence() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let runtime_root = fixture.root.join("runtime/workers");
        let (controller, worker_instance_id, _child_pid, server_task) =
            spawn_initialized_worker(&fixture.root, &runtime_root, "s-306", "worker-s-306").await;
        persist_record(&fixture.root, "s-306", Some(worker_instance_id.as_str()));
        drop(controller);
        fixture
            .supervisor
            .script_job(service_id("s-306", TEST_GENERATION), JobScript::Unavailable);

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        assert_eq!(
            runtime_of(&fixture.registry, "s-306").await.state,
            RuntimeState::Live
        );
        fixture
            .registry
            .stop(&SessionId("s-306".to_owned()))
            .await
            .expect("stop adopted worker");
        server_task.abort();
    }

    /// A live worker released before `POHUNEK_WORKER_INSTANCE_ID` marks its
    /// children with a name no sweep reads, so startup refuses to adopt
    /// it: the session is shown incompatible with a typed reason and
    /// announced, and neither the worker, its job nor its children are
    /// signalled or retired.
    #[tokio::test]
    async fn live_worker_older_than_the_instance_marker_is_reported_and_not_adopted() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let runtime_root = fixture.root.join("runtime/workers");
        let (controller, worker_instance_id, _child_pid, server_task) =
            spawn_initialized_worker(&fixture.root, &runtime_root, "s-320", "worker-s-320").await;
        persist_record(&fixture.root, "s-320", Some(worker_instance_id.as_str()));
        drop(controller);
        let legacy_child = Marked::spawn_with(
            &fixture.root,
            &[
                ("POHUNEK_SESSION_ID", "s-320"),
                ("POHUNEK_WORKER_ID", "worker-s-320"),
                ("POHUNEK_RUNTIME_ID", worker_instance_id.as_str()),
            ],
        );
        rewrite_journal(&fixture.root, "s-320", "worker-s-320", |journal| {
            journal.insert("version".to_owned(), "0.33.0".into());
        });
        let mut events = fixture.registry.subscribe();

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let journal: serde_json::Value = serde_json::from_slice(
            &std::fs::read(fixture.root.join("state/workers/s-320/worker-s-320.json"))
                .expect("read journal"),
        )
        .expect("journal json");
        assert_eq!(
            journal["version"], "0.33.0",
            "the worker kept the journaled release the daemon judged"
        );
        let runtime = runtime_of(&fixture.registry, "s-320").await;
        assert_eq!(runtime.state, RuntimeState::Incompatible);
        assert_eq!(runtime.loss_reason.as_deref(), Some("worker_marker_legacy"));
        let durable = durable_record(&fixture.root, "s-320");
        assert_eq!(
            durable.runtime.reason.as_deref(),
            Some("worker_marker_legacy")
        );
        let mut announced = false;
        while let Ok(event) = events.try_recv() {
            if event.event() == protocol::event::SESSION_RUNTIME_LOST {
                announced |= event.payload()["session"]["runtime"]["loss_reason"].as_str()
                    == Some("worker_marker_legacy");
            }
        }
        assert!(announced, "the refusal is announced to subscribers");
        let inventory = fixture.registry.runtime_inventory().await;
        let entry = inventory
            .entries
            .iter()
            .find(|entry| entry.runtime_slot == "s-320")
            .expect("the refused worker is inventoried");
        assert_eq!(entry.status, RuntimeInventoryStatus::Incompatible);
        assert_eq!(entry.reason.as_deref(), Some("worker_marker_legacy"));
        let id = SessionId("s-320".to_owned());
        let stop = fixture
            .registry
            .stop(&id)
            .await
            .expect_err("a refused worker is not stopped by this daemon");
        let resize = fixture
            .registry
            .resize(&id, 100, 30)
            .await
            .expect_err("a refused worker is not resized");
        for (operation, error) in [("stop", stop), ("resize", resize)] {
            assert_eq!(error.code, "worker_protocol_incompatible", "{operation}");
            assert!(
                error.msg.contains("worker_marker_legacy"),
                "{operation} names the reason: {error:?}"
            );
            assert!(
                error
                    .recover
                    .as_deref()
                    .is_some_and(|recover| recover.contains("0.33.1")
                        && recover.contains("pohunek session rm")),
                "{operation} carries the recovery: {error:?}"
            );
        }
        assert!(fixture.supervisor.retired().is_empty(), "no job is retired");
        assert!(legacy_child.alive(), "no child is signalled");
        crate::runtime::Worker::connect(
            &runtime_root
                .join("s-320")
                .join(pohunek_paths::WORKER_SOCKET_NAME),
            "s-320",
            "legacy-probe",
        )
        .await
        .expect("the refused worker stays alive");
        server_task.abort();
    }

    /// A retry pass probes every socket: a canonical worker is adopted
    /// only while no other socket claims its session.
    #[tokio::test]
    async fn a_retry_pass_keeps_a_duplicate_claim_in_conflict_until_the_shadow_is_gone() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let runtime_root = fixture.root.join("runtime/workers");
        let session = "s-5240";
        let (controller, worker_instance_id, _child_pid, canonical_task) =
            spawn_initialized_worker(&fixture.root, &runtime_root, session, "worker-s-5240").await;
        persist_record(&fixture.root, session, Some(worker_instance_id.as_str()));
        drop(controller);
        let (_shadow_socket, shadow_task) = super::spawn_uninitialized_worker(
            &fixture.root,
            &runtime_root,
            "s-5240-shadow",
            session,
            "worker-s-5240-shadow",
        )
        .await;
        let id = SessionId(session.to_owned());

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        assert_eq!(
            runtime_of(&fixture.registry, session).await.state,
            RuntimeState::Conflict
        );

        assert!(
            !fixture.registry.retry_supervised_session(&id).await,
            "the duplicate claim keeps the session pending"
        );
        assert_eq!(
            runtime_of(&fixture.registry, session).await.state,
            RuntimeState::Conflict,
            "the canonical worker is not adopted next to its shadow"
        );

        shadow_task.finish().await;
        assert!(
            fixture.registry.retry_supervised_session(&id).await,
            "the settled session needs no further retry"
        );
        assert_eq!(
            runtime_of(&fixture.registry, session).await.state,
            RuntimeState::Live
        );
        fixture
            .registry
            .stop(&id)
            .await
            .expect("stop adopted worker");
        canonical_task.abort();
    }

    /// A live worker whose supervisor job is absent is adopted, flagged,
    /// and announced with a reconnect event carrying that worker.
    #[tokio::test]
    async fn live_worker_with_an_absent_job_is_adopted_and_flagged() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let runtime_root = fixture.root.join("runtime/workers");
        let (controller, worker_instance_id, _child_pid, server_task) =
            spawn_initialized_worker(&fixture.root, &runtime_root, "s-315", "worker-s-315").await;
        persist_record(&fixture.root, "s-315", Some(worker_instance_id.as_str()));
        drop(controller);
        let mut events = fixture.registry.subscribe();
        // Keep the announcement scan below exact: the same reconcile pass
        // publishes the flag and the reconnect event in that order.
        let mut seen = Vec::new();

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        assert_eq!(
            runtime_of(&fixture.registry, "s-315").await.state,
            RuntimeState::Live
        );
        let event = guard("the runtime reconnected event", async {
            loop {
                let event = events.recv().await.expect("receive recovery event");
                if event.event() == protocol::event::SESSION_RUNTIME_RECONNECTED {
                    break event;
                }
                seen.push(event);
            }
        })
        .await;
        let announced_session: protocol::SessionInfo =
            serde_json::from_value(event.payload()["session"].clone())
                .expect("reconnect event session");
        assert_eq!(
            announced_session
                .runtime
                .as_ref()
                .and_then(|runtime| runtime.worker_instance_id.as_deref()),
            Some(worker_instance_id.as_str()),
            "the event names the adopted worker"
        );
        let inventory = fixture.registry.runtime_inventory().await;
        let entry = inventory
            .entries
            .iter()
            .find(|entry| entry.runtime_slot == "s-315")
            .expect("adopted worker is inventoried");
        assert_eq!(entry.status, RuntimeInventoryStatus::Managed);
        assert_eq!(entry.reason.as_deref(), Some(UNSUPERVISED_WORKER));
        let mut announced = false;
        for event in seen {
            if event.event() == protocol::event::SESSION_RUNTIME_DISCOVERED {
                announced |=
                    event.payload()["entry"]["reason"].as_str() == Some(UNSUPERVISED_WORKER);
            }
        }
        assert!(announced, "the anomaly is announced to subscribers");
        fixture
            .registry
            .stop(&SessionId("s-315".to_owned()))
            .await
            .expect("stop adopted worker");
        server_task.abort();
    }

    /// A Recover transaction on the adopted record emits a native-recovery
    /// event whose absent previous instance id stays absent from the
    /// streamed payload.
    #[tokio::test]
    async fn an_absent_job_adoption_with_a_recover_transaction_reports_an_absent_previous_id() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let runtime_root = fixture.root.join("runtime/workers");
        let (controller, worker_instance_id, _child_pid, server_task) =
            spawn_initialized_worker(&fixture.root, &runtime_root, "s-315", "worker-s-315").await;
        let mut record = persist_record(&fixture.root, "s-315", Some(worker_instance_id.as_str()));
        record.transaction = Some(crate::store::SessionTransaction {
            id: "recover-s-315".to_owned(),
            kind: crate::store::TransactionKind::Recover,
            phase: "requested".to_owned(),
            previous_worker_id: Some("worker-s-314".to_owned()),
            previous_worker_instance_id: None,
            daemon_instance_id: None,
        });
        Store::new(fixture.root.join("data/metadata.jsonl"))
            .record_session(&record)
            .expect("persist the recovery intent");
        drop(controller);
        let mut events = fixture.registry.subscribe();

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        assert_eq!(
            runtime_of(&fixture.registry, "s-315").await.state,
            RuntimeState::Live
        );
        let mut seen = Vec::new();
        let event = guard("the session_native_recovered event", async {
            loop {
                let event = events.recv().await.expect("receive recovery event");
                if event.event() == protocol::event::SESSION_NATIVE_RECOVERED {
                    break event;
                }
                seen.push(event);
            }
        })
        .await;
        let recovered_event: protocol::SessionNativeRecoveredEvent =
            serde_json::from_value(event.payload().clone()).expect("recovery event payload");
        assert_eq!(
            serde_json::to_value(&recovered_event).expect("re-serialize the recovery event"),
            *event.payload(),
            "the streamed payload must carry the protocol type's shape"
        );
        assert!(
            event.payload().get("previous_worker_instance_id").is_none(),
            "an absent previous id stays absent: {}",
            event.payload()
        );
        assert_eq!(recovered_event.previous_worker_instance_id, None);
        assert_eq!(
            recovered_event.worker_instance_id.as_deref(),
            Some(worker_instance_id.as_str()),
            "the event names the adopted worker"
        );
        let inventory = fixture.registry.runtime_inventory().await;
        let entry = inventory
            .entries
            .iter()
            .find(|entry| entry.runtime_slot == "s-315")
            .expect("adopted worker is inventoried");
        assert_eq!(entry.status, RuntimeInventoryStatus::Managed);
        assert_eq!(entry.reason.as_deref(), Some(UNSUPERVISED_WORKER));
        let mut announced = false;
        for event in seen {
            if event.event() == protocol::event::SESSION_RUNTIME_DISCOVERED {
                announced |=
                    event.payload()["entry"]["reason"].as_str() == Some(UNSUPERVISED_WORKER);
            }
        }
        while let Ok(event) = events.try_recv() {
            if event.event() == protocol::event::SESSION_RUNTIME_DISCOVERED {
                announced |=
                    event.payload()["entry"]["reason"].as_str() == Some(UNSUPERVISED_WORKER);
            }
        }
        assert!(announced, "the anomaly is announced to subscribers");
        fixture
            .registry
            .stop(&SessionId("s-315".to_owned()))
            .await
            .expect("stop adopted worker");
        server_task.abort();
    }

    #[tokio::test]
    async fn stale_generations_are_retired_when_ended_and_left_orphaned_when_live() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        persist_record(&fixture.root, "s-307", None);
        let current = service_id("s-307", TEST_GENERATION);
        let ended = service_id("s-307", "zzzz2222");
        let live = service_id("s-308", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(current.clone(), present(ServiceState::Failed, None));
        fixture
            .supervisor
            .script_job(ended.clone(), present(ServiceState::Stopped, None));
        fixture
            .supervisor
            .script_job(live.clone(), present(ServiceState::Running, None));
        // The live job's agent keeps using its TMPDIR; no evidence names
        // the other directory.
        let tmp_root = fixture.root.join(FIXTURE_TMP_ROOT);
        let live_data = super::session_tmpdir_with_data(&tmp_root, "s-308");
        let unowned_data = super::session_tmpdir_with_data(&tmp_root, "s-gone");

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        assert!(
            live_data.exists(),
            "the TMPDIR of a live job without a record is kept"
        );
        assert!(!unowned_data.exists(), "an unowned TMPDIR is deleted");
        let retired = fixture.supervisor.retired();
        assert!(retired.contains(&ended), "{retired:?}");
        assert!(
            !retired.contains(&live),
            "a live stale job is never retired"
        );
        let inventory = fixture.registry.runtime_inventory().await;
        let orphan = inventory
            .entries
            .iter()
            .find(|entry| entry.runtime_slot == live.as_str())
            .expect("live stale job is inventoried");
        assert_eq!(orphan.status, RuntimeInventoryStatus::Orphaned);
        assert_eq!(orphan.reason.as_deref(), Some(STALE_GENERATION));
    }

    /// When the supervisor cannot list its jobs, the jobs it hides are
    /// unknown, so startup deletes no TMPDIR.
    #[tokio::test]
    async fn a_failed_job_discovery_keeps_every_session_tmpdir() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        fixture.supervisor.fail_discovery();
        let tmp_root = fixture.root.join(FIXTURE_TMP_ROOT);
        let unowned_data = super::session_tmpdir_with_data(&tmp_root, "s-hidden");

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        assert!(
            unowned_data.exists(),
            "a TMPDIR a hidden job may use is kept"
        );
    }

    /// A job whose inspection races is omitted by the lenient discovery,
    /// so the strict discovery decides, and its failure keeps every
    /// TMPDIR, including the one that job may use.
    #[tokio::test]
    async fn a_job_a_raced_discovery_omits_keeps_every_session_tmpdir() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        fixture.supervisor.script_job(
            service_id("s-raced", TEST_GENERATION),
            JobScript::Unavailable,
        );
        let tmp_root = fixture.root.join(FIXTURE_TMP_ROOT);
        let raced_data = super::session_tmpdir_with_data(&tmp_root, "s-raced");

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        assert!(raced_data.exists(), "a TMPDIR a raced job may use is kept");
    }

    /// Seeds the journal directory of `session_id`, whose worker is dead,
    /// and ages it past the retention window.
    fn seed_aged_orphan_journals(root: &Path, session_id: &str) -> PathBuf {
        write_live_journal(root, session_id, dead_worker(), None);
        let directory = root.join("state/workers").join(session_id);
        let changed = std::time::SystemTime::now() - Duration::from_hours(720);
        for entry in std::fs::read_dir(&directory).expect("read the journal directory") {
            std::fs::File::open(entry.expect("journal entry").path())
                .expect("open the journal")
                .set_modified(changed)
                .expect("age the journal");
        }
        std::fs::File::open(&directory)
            .expect("open the journal directory")
            .set_modified(changed)
            .expect("age the journal directory");
        directory
    }

    /// A journal directory nothing owns goes at startup; one the process
    /// table could not be read for stays, so a live worker is never
    /// mistaken for a dead one.
    #[tokio::test]
    async fn a_failed_process_snapshot_keeps_an_aged_orphan_journal() {
        let inspector = Arc::new(RetryInspector::default());
        let fixture = fixture(Arc::clone(&inspector) as Arc<dyn ProcessInspector>);
        let orphan = seed_aged_orphan_journals(&fixture.root, "s-9001");
        inspector.fail_enumeration(true);

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        assert!(orphan.is_dir(), "no collection without a process snapshot");

        inspector.fail_enumeration(false);
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile again");
        assert!(
            !orphan.exists(),
            "the next start with a snapshot collects it"
        );
    }

    /// A job the lenient discovery omits may belong to any session, so a
    /// failed strict discovery keeps every journal directory.
    #[tokio::test]
    async fn a_failed_strict_job_discovery_keeps_an_aged_orphan_journal() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        fixture.supervisor.script_job(
            service_id("s-raced", TEST_GENERATION),
            JobScript::Unavailable,
        );
        let orphan = seed_aged_orphan_journals(&fixture.root, "s-9001");

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        assert!(orphan.is_dir(), "the owners are unknown, so nothing goes");
    }

    /// Makes `path` readable by its group and others, which discovery
    /// rejects as an unsafe root.
    fn expose_to_others(path: &Path) {
        std::fs::create_dir_all(path).expect("create the root");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
            .expect("expose the root");
    }

    /// A worker runtime root discovery rejects hides the sockets of every
    /// worker, so the owners are unknown and neither an aged journal
    /// directory nor the TMPDIR of a session without journals goes.
    #[tokio::test]
    async fn a_failed_socket_discovery_keeps_an_aged_orphan_journal_and_tmpdir() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let orphan = seed_aged_orphan_journals(&fixture.root, "s-9001");
        let tmp_root = fixture.root.join(FIXTURE_TMP_ROOT);
        let orphan_data = super::session_tmpdir_with_data(&tmp_root, "s-9002");
        let runtime_root = fixture.root.join("runtime/workers");
        expose_to_others(&runtime_root);

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        assert!(orphan.is_dir(), "no collection without the worker sockets");
        assert!(orphan_data.exists(), "no TMPDIR sweep without them either");

        std::fs::set_permissions(&runtime_root, std::fs::Permissions::from_mode(0o700))
            .expect("restore the root");
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile again");
        assert!(!orphan.exists(), "the next start collects the journals");
        assert!(!orphan_data.exists(), "and sweeps the TMPDIR");
    }

    /// A worker journal root the scan rejects hides the journals of every
    /// session, so the owners are unknown and neither an aged journal
    /// directory nor the TMPDIR of a session without journals goes.
    #[tokio::test]
    async fn a_failed_journal_scan_keeps_an_aged_orphan_journal_and_tmpdir() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let orphan = seed_aged_orphan_journals(&fixture.root, "s-9001");
        let tmp_root = fixture.root.join(FIXTURE_TMP_ROOT);
        let orphan_data = super::session_tmpdir_with_data(&tmp_root, "s-9002");
        let journal_root = fixture.root.join("state/workers");
        expose_to_others(&journal_root);

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        assert!(orphan.is_dir(), "no collection without the journal scan");
        assert!(orphan_data.exists(), "no TMPDIR sweep without it either");

        std::fs::set_permissions(&journal_root, std::fs::Permissions::from_mode(0o700))
            .expect("restore the root");
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile again");
        assert!(!orphan.exists(), "the next start collects the journals");
        assert!(!orphan_data.exists(), "and sweeps the TMPDIR");
    }

    /// A stale job of a session without a record owns that session's
    /// journals.
    #[tokio::test]
    async fn a_stale_job_of_a_recordless_session_keeps_its_aged_journals() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let worker = Marked::spawn(&fixture.root, "runtime-s-9001");
        let job = service_id("s-9001", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(job.clone(), present(ServiceState::Failed, None));
        // The retirement ends the job and fails, so the job is inventoried
        // as an orphan while the strict discovery no longer lists it.
        fixture
            .supervisor
            .script_retire_ends_then_fails(job, worker.0);
        let owned = seed_aged_orphan_journals(&fixture.root, "s-9001");
        let orphan = seed_aged_orphan_journals(&fixture.root, "s-9002");

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        assert!(owned.is_dir(), "the job owns its session's journals");
        assert!(!orphan.exists(), "a journal no one owns goes");
    }

    /// A store line the loaders reject still names its session, so that
    /// session's journals stay while another orphan goes.
    #[tokio::test]
    async fn a_rejected_store_line_keeps_the_aged_journals_of_its_session() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let damaged = format!(
            "{{\"kind\":\"session\",\"schema_version\":{},\"session_id\":\"s-9001\"}}\n",
            crate::store::STORE_SCHEMA_VERSION
        );
        super::create_private_dir(&fixture.root.join("data"));
        super::write_private_store(&fixture.root.join("data/metadata.jsonl"), &damaged);
        let owned = seed_aged_orphan_journals(&fixture.root, "s-9001");
        let orphan = seed_aged_orphan_journals(&fixture.root, "s-9002");

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        assert!(owned.is_dir(), "the rejected line owns its session");
        assert!(!orphan.exists(), "a journal no one owns goes");
    }

    #[tokio::test]
    async fn unavailable_supervisor_keeps_the_session_reconnecting_and_retries() {
        let fixture = fixture_retrying(Arc::new(RetryInspector::default()));
        let marked = Marked::spawn(&fixture.root, "runtime-s-309");
        persist_record(&fixture.root, "s-309", Some("runtime-s-309"));
        write_live_journal(
            &fixture.root,
            "s-309",
            dead_worker_with_realistic_start(),
            Some("runtime-s-309"),
        );
        let id = service_id("s-309", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), JobScript::Unavailable);
        fixture.supervisor.fail_discovery();

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-309").await;
        assert_eq!(runtime.state, RuntimeState::Reconnecting);
        assert_eq!(
            runtime.loss_reason.as_deref(),
            Some(SUPERVISION_UNAVAILABLE)
        );
        assert!(
            fixture.supervisor.retired().is_empty(),
            "nothing is retired"
        );
        assert!(marked.alive(), "nothing is swept");

        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Failed, None));
        let deadline = tokio::time::Instant::now() + HANG_GUARD;
        loop {
            let runtime = runtime_of(&fixture.registry, "s-309").await;
            if runtime.state == RuntimeState::Lost {
                assert_eq!(runtime.loss_reason.as_deref(), Some(RUNTIME_LOST));
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the background retry never re-reconciled: {runtime:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        marked.wait_gone().await;
        assert_eq!(fixture.supervisor.retired(), vec![id]);
    }

    #[tokio::test]
    async fn incompatible_worker_of_a_record_is_left_alive() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let runtime_root = fixture.root.join("runtime/workers");
        persist_record(&fixture.root, "s-310", Some("runtime-s-310"));
        let fake = spawn_incompatible_worker(&runtime_root, "s-310");

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-310").await;
        assert_eq!(runtime.state, RuntimeState::Incompatible);
        assert_eq!(
            runtime.loss_reason.as_deref(),
            Some("worker_protocol_incompatible")
        );
        assert!(fixture.supervisor.retired().is_empty());
        assert!(!fixture
            .supervisor
            .calls()
            .iter()
            .any(|call| matches!(call, Call::Inspect(id) if id.as_str().starts_with("s-310."))));
        fake.abort();
    }

    /// The inputs of a preflight over the fixture `root`, with no plugin
    /// installed.
    fn preflight_inputs(root: &Path) -> crate::session::upgrade_preflight::PreflightInputs {
        crate::session::upgrade_preflight::PreflightInputs {
            store_path: root.join("data/metadata.jsonl"),
            worker_state_root: root.join("state/workers"),
            plugins_dir: root.join("state/plugins"),
        }
    }

    /// A live worker released before the instance marker is quarantined by
    /// startup and stays at risk, so its acceptance scope must be the one the
    /// replacement daemon reproduces.
    #[tokio::test]
    async fn a_quarantined_worker_keeps_its_acceptance_scope_through_startup() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let runtime_root = fixture.root.join("runtime/workers");
        let (controller, worker_instance_id, _child_pid, server_task) =
            spawn_initialized_worker(&fixture.root, &runtime_root, "s-1221", "worker-s-1221").await;
        persist_record(&fixture.root, "s-1221", Some(worker_instance_id.as_str()));
        drop(controller);
        let legacy_child = Marked::spawn_with(
            &fixture.root,
            &[
                ("POHUNEK_SESSION_ID", "s-1221"),
                ("POHUNEK_WORKER_ID", "worker-s-1221"),
                ("POHUNEK_RUNTIME_ID", worker_instance_id.as_str()),
            ],
        );
        rewrite_journal(&fixture.root, "s-1221", "worker-s-1221", |journal| {
            journal.insert("version".to_owned(), "0.33.0".into());
        });
        let inputs = preflight_inputs(&fixture.root);
        let inspector = HostInspector::new();
        let before = crate::session::upgrade_preflight::run(&inputs, &inspector);

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-1221").await;
        assert_eq!(runtime.state, RuntimeState::Incompatible, "{runtime:?}");
        let after = crate::session::upgrade_preflight::run(&inputs, &inspector);
        assert_eq!(
            super::scoped_verdicts_staying_at_risk("quarantined worker", &before, &after),
            std::collections::BTreeSet::from([
                pohunek_service_config::preflight::CODE_WORKER_MARKER_LEGACY.to_owned()
            ]),
            "{before:?} / {after:?}"
        );
        drop(legacy_child);
        server_task.abort();
    }

    /// A stopped session pinned to a runtime source the new daemon does
    /// not serve stays at risk through startup with the same scope.
    #[tokio::test]
    async fn a_stopped_session_of_an_unserved_runtime_keeps_its_acceptance_scope_through_startup() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let mut record = persist_record(&fixture.root, "s-1222", None);
        record.desired_state = DesiredState::Stopped;
        record.runtime.state = RuntimeState::Terminal;
        record.runtime.generation = None;
        record.runtime.service_id = None;
        record.info.state = protocol::SessionState::Stopped;
        record.info.agent = "pi".to_owned();
        record.info.agent_base = protocol::RuntimeRef::from_wire("pi");
        let recovery = record.recovery.as_mut().expect("recovery binding");
        recovery.agent = "pi".to_owned();
        recovery.agent_base = protocol::RuntimeRef::from_wire("pi");
        recovery.native_session_id = Some("native-1222".to_owned());
        recovery.launch_binding = crate::agent::host::LaunchPin::Pinned(Box::new(
            serde_json::from_value(serde_json::json!({
                "runtime_id": "pi",
                "provenance": {
                    "kind": "package",
                    "package": {"id": "acme.runtime.pi", "version": "1.0.0"},
                    "package_digest":
                        "sha256:2222222222222222222222222222222222222222222222222222222222222222",
                },
            }))
            .expect("the package launch binding"),
        ));
        Store::new(fixture.root.join("data/metadata.jsonl"))
            .record_session(&record)
            .expect("persist the stopped record");
        let inputs = preflight_inputs(&fixture.root);
        let inspector = HostInspector::new();
        let before = crate::session::upgrade_preflight::run(&inputs, &inspector);
        assert_eq!(
            before.stopped_sessions.first().map(|v| v.code.as_str()),
            Some(pohunek_service_config::preflight::CODE_RUNTIME_SOURCE_NOT_SERVED),
            "{before:?}"
        );

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let after = crate::session::upgrade_preflight::run(&inputs, &inspector);
        assert_eq!(
            super::scoped_verdicts_staying_at_risk("stopped session", &before, &after),
            std::collections::BTreeSet::from([
                pohunek_service_config::preflight::CODE_RUNTIME_SOURCE_NOT_SERVED.to_owned()
            ]),
            "{before:?} / {after:?}"
        );
    }

    /// Whether `id` is still registered with the supervisor.
    async fn discovered(supervisor: &ScriptedSupervisor, id: &ServiceId) -> bool {
        pohunek_platform::supervisor::Supervisor::discover(supervisor)
            .await
            .expect("discover scripted jobs")
            .iter()
            .any(|observation| observation.id == *id)
    }

    fn retire_count(supervisor: &ScriptedSupervisor, id: &ServiceId) -> usize {
        supervisor
            .retired()
            .into_iter()
            .filter(|retired| retired == id)
            .count()
    }

    #[tokio::test]
    async fn terminal_journal_retires_the_loaded_job_of_its_generation() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        persist_record(&fixture.root, "s-350", Some("runtime-s-350"));
        write_terminal_journal(&fixture.root, "s-350", "runtime-s-350");
        // A launchd `RunAtLoad` job stays loaded after its worker exits.
        let id = service_id("s-350", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Unknown, None));

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let info = fixture
            .registry
            .inspect(&SessionId("s-350".to_owned()))
            .await
            .expect("terminal session stays visible");
        assert_eq!(info.state, protocol::SessionState::Done);
        assert_eq!(info.runtime.expect("runtime").state, RuntimeState::Terminal);
        assert_eq!(fixture.supervisor.retired(), vec![id.clone()]);
        assert!(!discovered(&fixture.supervisor, &id).await);
    }

    fn foreign_job(session_id: &str) -> JobScript {
        present(
            ServiceState::Stopped,
            Some(DefinitionFacts {
                executable: PathBuf::from("/opt/other/pohunek-sessiond"),
                arguments: vec![
                    "--session-id".to_owned(),
                    session_id.to_owned(),
                    "--worker-generation".to_owned(),
                    TEST_GENERATION.to_owned(),
                ],
            }),
        )
    }

    #[tokio::test]
    async fn terminal_journal_does_not_retire_a_foreign_job_holding_its_service_id() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        persist_record(&fixture.root, "s-352", Some("runtime-s-352"));
        write_terminal_journal(&fixture.root, "s-352", "runtime-s-352");
        let id = service_id("s-352", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), foreign_job("s-352"));

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-352").await;
        assert_eq!(runtime.state, RuntimeState::Terminal);
        assert_eq!(retire_count(&fixture.supervisor, &id), 0);
        assert!(discovered(&fixture.supervisor, &id).await);
    }

    #[tokio::test]
    async fn the_retry_does_not_retire_a_job_replaced_after_a_failed_retirement() {
        let capture = crate::runtime::lifecycle::tests::LogCapture::default();
        let _logs = capture.install();
        let fixture = fixture(Arc::new(RetryInspector::default()));
        persist_record(&fixture.root, "s-353", Some("runtime-s-353"));
        write_terminal_journal(&fixture.root, "s-353", "runtime-s-353");
        let id = service_id("s-353", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Stopped, None));
        fixture.supervisor.script_retire_unavailable(id.clone());

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        assert_eq!(retire_count(&fixture.supervisor, &id), 1);
        fixture
            .supervisor
            .script_job(id.clone(), foreign_job("s-353"));

        pohunek_test_support::wait::wait_until("the retry to refuse the retirement", || async {
            capture
                .text()
                .contains("the job is not the terminal generation's")
                .then_some(())
        })
        .await;
        assert_eq!(retire_count(&fixture.supervisor, &id), 1);
    }

    #[tokio::test]
    async fn failed_terminal_generation_retirement_is_retried() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        persist_record(&fixture.root, "s-351", Some("runtime-s-351"));
        write_terminal_journal(&fixture.root, "s-351", "runtime-s-351");
        let id = service_id("s-351", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Stopped, None));
        fixture.supervisor.script_retire_unavailable(id.clone());

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        // The proven outcome is recorded even though the job survived.
        let runtime = runtime_of(&fixture.registry, "s-351").await;
        assert_eq!(runtime.state, RuntimeState::Terminal);
        assert_eq!(retire_count(&fixture.supervisor, &id), 1);
        assert!(discovered(&fixture.supervisor, &id).await);

        let deadline = tokio::time::Instant::now() + HANG_GUARD;
        while discovered(&fixture.supervisor, &id).await {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the terminal generation's job was never retired again"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(retire_count(&fixture.supervisor, &id), 2);
        let runtime = runtime_of(&fixture.registry, "s-351").await;
        assert_eq!(runtime.state, RuntimeState::Terminal);
        assert!(
            !fixture
                .registry
                .inner
                .supervision_retries
                .state
                .lock()
                .expect("retry state")
                .pending
                .contains("s-351"),
            "a retired generation leaves the retry"
        );
    }

    #[tokio::test]
    async fn terminal_generation_behind_an_answering_worker_is_not_retired() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let runtime_root = fixture.root.join("runtime/workers");
        persist_record(&fixture.root, "s-352", Some("runtime-s-352"));
        write_terminal_journal(&fixture.root, "s-352", "runtime-s-352");
        let id = service_id("s-352", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Running, None));
        let fake = spawn_incompatible_worker(&runtime_root, "s-352");

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-352").await;
        assert_eq!(runtime.state, RuntimeState::Terminal);
        assert_eq!(retire_count(&fixture.supervisor, &id), 0);
        assert!(discovered(&fixture.supervisor, &id).await);
        fake.abort();
    }

    #[tokio::test]
    async fn reused_worker_pid_counts_as_not_running() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let (pid, start) = own_identity();
        persist_record(&fixture.root, "s-311", None);
        write_live_journal(&fixture.root, "s-311", (pid, start + 1), None);
        persist_record(&fixture.root, "s-312", None);
        write_live_journal(&fixture.root, "s-312", (pid, start), None);

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let reused = runtime_of(&fixture.registry, "s-311").await;
        assert_eq!(reused.state, RuntimeState::Lost);
        assert_eq!(reused.loss_reason.as_deref(), Some(RUNTIME_LOST));
        let running = runtime_of(&fixture.registry, "s-312").await;
        assert_eq!(running.state, RuntimeState::Conflict);
        assert_eq!(running.loss_reason.as_deref(), Some(SUPERVISION_AMBIGUOUS));
    }

    #[tokio::test]
    async fn abandoned_create_is_compensated_only_after_its_job_is_retired() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let mut record = persist_record(&fixture.root, "s-313", None);
        record.runtime.worker_id = None;
        record.transaction = Some(crate::store::SessionTransaction {
            id: "create-s-313".to_owned(),
            kind: crate::store::TransactionKind::Create,
            phase: "preparing".to_owned(),
            previous_worker_id: None,
            previous_worker_instance_id: None,
            daemon_instance_id: None,
        });
        Store::new(fixture.root.join("data/metadata.jsonl"))
            .record_session(&record)
            .expect("persist preparing record");
        let id = service_id("s-313", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Failed, None));

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        assert_eq!(fixture.supervisor.retired(), vec![id]);
        assert!(Store::new(fixture.root.join("data/metadata.jsonl"))
            .load_sessions()
            .expect("load store")
            .is_empty());
    }

    #[tokio::test]
    async fn abandoned_create_settled_by_a_retry_leaves_the_registry() {
        let fixture = fixture_retrying(Arc::new(RetryInspector::default()));
        let mut record = persist_record(&fixture.root, "s-316", None);
        record.runtime.worker_id = None;
        record.transaction = Some(crate::store::SessionTransaction {
            id: "create-s-316".to_owned(),
            kind: crate::store::TransactionKind::Create,
            phase: "preparing".to_owned(),
            previous_worker_id: None,
            previous_worker_instance_id: None,
            daemon_instance_id: None,
        });
        Store::new(fixture.root.join("data/metadata.jsonl"))
            .record_session(&record)
            .expect("persist preparing record");
        let id = service_id("s-316", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), JobScript::Unavailable);
        fixture.supervisor.fail_discovery();
        let mut events = fixture.registry.subscribe();

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        let runtime = runtime_of(&fixture.registry, "s-316").await;
        assert_eq!(runtime.state, RuntimeState::Reconnecting);
        assert_eq!(
            runtime.loss_reason.as_deref(),
            Some(SUPERVISION_UNAVAILABLE)
        );

        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Failed, None));
        let deadline = tokio::time::Instant::now() + HANG_GUARD;
        while fixture
            .registry
            .inspect(&SessionId("s-316".to_owned()))
            .await
            .is_ok()
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the settled create is still listed"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(fixture.supervisor.retired(), vec![id]);
        assert!(Store::new(fixture.root.join("data/metadata.jsonl"))
            .load_sessions()
            .expect("load store")
            .is_empty());
        let mut removed = false;
        while let Ok(event) = events.try_recv() {
            removed |= event.event() == protocol::event::SESSION_REMOVED
                && event.payload()["session"]["id"].as_str() == Some("s-316");
        }
        assert!(removed, "subscribers see the settled create removed");
    }

    /// Persists the preparing record of a create whose worker never
    /// journaled, naming [`TEST_GENERATION`].
    fn persist_preparing_record(root: &Path, session_id: &str) {
        let mut record = persist_record(root, session_id, None);
        record.runtime.worker_id = None;
        record.transaction = Some(crate::store::SessionTransaction {
            id: format!("create-{session_id}"),
            kind: crate::store::TransactionKind::Create,
            phase: "preparing".to_owned(),
            previous_worker_id: None,
            previous_worker_instance_id: None,
            daemon_instance_id: None,
        });
        Store::new(root.join("data/metadata.jsonl"))
            .record_session(&record)
            .expect("persist preparing record");
    }

    /// Waits until `session_id` has left both the registry and the store.
    ///
    /// A removal evicts the entry before it deletes the durable record,
    /// the last ownership record it removes, so an unlisted session is
    /// not yet a finished removal.
    async fn wait_removed(fixture: &Fixture, session_id: &str) {
        let deadline = tokio::time::Instant::now() + HANG_GUARD;
        while fixture
            .registry
            .inspect(&SessionId(session_id.to_owned()))
            .await
            .is_ok()
            || recorded(&fixture.root, session_id)
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "{session_id} is still listed or recorded"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Waits until procwatch has recorded `session_id`'s observed cwd.
    async fn wait_procwatch_cwd(registry: &SessionRegistry, session_id: &str) {
        let deadline = tokio::time::Instant::now() + HANG_GUARD;
        loop {
            let info = registry
                .inspect(&SessionId(session_id.to_owned()))
                .await
                .expect("session stays visible");
            if info.cwd_source == Some(protocol::CwdSource::Procwatch) {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "procwatch never observed the cwd of {session_id}: {info:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Waits until `session_id`'s runtime is in `state`.
    async fn wait_state(
        registry: &SessionRegistry,
        session_id: &str,
        state: RuntimeState,
    ) -> protocol::SessionRuntime {
        let deadline = tokio::time::Instant::now() + HANG_GUARD;
        loop {
            let runtime = runtime_of(registry, session_id).await;
            if runtime.state == state {
                return runtime;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{session_id} never reached {state:?}: {runtime:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn abandoned_create_with_a_live_job_is_retired_after_its_initialization_deadline() {
        const INITIALIZE: Duration = Duration::from_secs(1);

        let fixture = fixture_with(Arc::new(RetryInspector::default()), Some(INITIALIZE));
        persist_preparing_record(&fixture.root, "s-317");
        let id = service_id("s-317", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Running, None));

        let started = tokio::time::Instant::now();
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        assert!(
            started.elapsed() < INITIALIZE,
            "startup does not wait for the abandoned create"
        );
        let runtime = runtime_of(&fixture.registry, "s-317").await;
        assert_eq!(runtime.state, RuntimeState::Conflict);
        assert_eq!(runtime.loss_reason.as_deref(), Some(SUPERVISION_AMBIGUOUS));
        assert!(
            fixture.supervisor.retired().is_empty(),
            "nothing is retired early"
        );

        wait_removed(&fixture, "s-317").await;
        assert!(
            started.elapsed() >= INITIALIZE,
            "the job was watched until its initialization deadline"
        );
        assert_eq!(fixture.supervisor.retired(), vec![id]);
        assert!(Store::new(fixture.root.join("data/metadata.jsonl"))
            .load_sessions()
            .expect("load store")
            .is_empty());
    }

    #[tokio::test]
    async fn abandoned_create_waits_for_an_unavailable_supervisor() {
        const INITIALIZE: Duration = Duration::from_secs(1);

        let fixture = fixture_with_retrying(Arc::new(RetryInspector::default()), Some(INITIALIZE));
        persist_preparing_record(&fixture.root, "s-318");
        let id = service_id("s-318", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Running, None));
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        fixture
            .supervisor
            .script_job(id.clone(), JobScript::Unavailable);

        let runtime = wait_state(&fixture.registry, "s-318", RuntimeState::Reconnecting).await;
        assert_eq!(
            runtime.loss_reason.as_deref(),
            Some(SUPERVISION_UNAVAILABLE)
        );
        assert!(fixture.supervisor.retired().is_empty(), "nothing is killed");

        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Failed, None));
        wait_removed(&fixture, "s-318").await;
        assert_eq!(fixture.supervisor.retired(), vec![id]);
    }

    #[tokio::test]
    async fn ambiguous_generation_is_adopted_once_its_worker_is_reachable_again() {
        let fixture = fixture_retrying(Arc::new(RetryInspector::default()));
        let runtime_root = fixture.root.join("runtime/workers");
        let (controller, worker_instance_id, _child_pid, server_task) =
            spawn_initialized_worker(&fixture.root, &runtime_root, "s-319", "worker-s-319").await;
        persist_record(&fixture.root, "s-319", Some(worker_instance_id.as_str()));
        drop(controller);
        let socket = runtime_root
            .join("s-319")
            .join(pohunek_paths::WORKER_SOCKET_NAME);
        let hidden = socket.with_extension("hidden");
        std::fs::rename(&socket, &hidden).expect("hide the worker socket");
        fixture.supervisor.script_job(
            service_id("s-319", TEST_GENERATION),
            present(ServiceState::Running, None),
        );

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        let runtime = runtime_of(&fixture.registry, "s-319").await;
        assert_eq!(runtime.state, RuntimeState::Conflict);
        assert_eq!(runtime.loss_reason.as_deref(), Some(SUPERVISION_AMBIGUOUS));

        std::fs::rename(&hidden, &socket).expect("restore the worker socket");
        let runtime = wait_state(&fixture.registry, "s-319", RuntimeState::Live).await;
        assert_eq!(
            runtime.worker_instance_id.as_deref(),
            Some(worker_instance_id.as_str())
        );
        assert!(
            fixture.supervisor.retired().is_empty(),
            "nothing was retired"
        );
        fixture
            .registry
            .stop(&SessionId("s-319".to_owned()))
            .await
            .expect("stop the adopted worker");
        server_task.abort();
    }

    /// The watcher tokens and identity of `session_id`'s registry entry.
    async fn watchers_of(
        registry: &SessionRegistry,
        session_id: &str,
    ) -> (
        [tokio_util::sync::CancellationToken; 3],
        crate::session::RuntimeWatchIdentity,
    ) {
        let sessions = registry.inner.sessions.lock().await;
        let entry = sessions
            .get(&SessionId(session_id.to_owned()))
            .expect("session entry");
        let identity = crate::session::RuntimeWatchIdentity::from_info(&entry.info)
            .expect("live watcher identity");
        (
            [
                entry.detector_cancel.clone(),
                entry.procwatch_cancel.clone(),
                entry.runtime_watch_cancel.clone(),
            ],
            identity,
        )
    }

    #[tokio::test]
    async fn readopted_worker_is_watched_only_by_its_new_watchers() {
        let fixture = fixture_retrying(Arc::new(RetryInspector::default()));
        let runtime_root = fixture.root.join("runtime/workers");
        let (controller, worker_instance_id, _child_pid, server_task) =
            spawn_initialized_worker(&fixture.root, &runtime_root, "s-350", "worker-s-350").await;
        persist_record(&fixture.root, "s-350", Some(worker_instance_id.as_str()));
        drop(controller);
        fixture.supervisor.script_job(
            service_id("s-350", TEST_GENERATION),
            present(ServiceState::Running, None),
        );
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        assert_eq!(
            runtime_of(&fixture.registry, "s-350").await.state,
            RuntimeState::Live
        );
        let id = SessionId("s-350".to_owned());
        // The adopted procwatch moves the recorded cwd to the worker's
        // shortly after adoption; a transition racing that move is a
        // retryable concurrent change, so the entry must settle first.
        wait_procwatch_cwd(&fixture.registry, "s-350").await;
        let (old_watchers, identity) = watchers_of(&fixture.registry, "s-350").await;
        assert!(old_watchers.iter().all(|token| !token.is_cancelled()));

        let outcome = fixture
            .registry
            .mark_worker_unavailable(
                &id,
                &identity,
                crate::session::Unavailability::other(RuntimeState::Conflict),
                SUPERVISION_AMBIGUOUS,
            )
            .await;
        assert!(
            matches!(
                outcome,
                crate::session::RuntimeTransitionOutcome::Applied(_)
            ),
            "the live runtime is marked unavailable: {outcome:?}"
        );
        assert!(
            old_watchers
                .iter()
                .all(tokio_util::sync::CancellationToken::is_cancelled),
            "an unavailable runtime keeps no watcher"
        );

        fixture.registry.schedule_supervision_retry(&id);
        wait_state(&fixture.registry, "s-350", RuntimeState::Live).await;
        let (new_watchers, readopted) = watchers_of(&fixture.registry, "s-350").await;
        assert_eq!(readopted, identity, "the same runtime is re-adopted");
        assert!(
            new_watchers.iter().all(|token| !token.is_cancelled()),
            "the re-adopted runtime is watched"
        );
        assert!(
            old_watchers
                .iter()
                .all(tokio_util::sync::CancellationToken::is_cancelled),
            "the previous watchers never resume"
        );
        fixture
            .registry
            .stop(&id)
            .await
            .expect("stop the re-adopted worker");
        server_task.abort();
    }

    #[tokio::test]
    async fn reclassified_entry_cancels_the_watchers_it_replaces() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let runtime_root = fixture.root.join("runtime/workers");
        let (controller, worker_instance_id, _child_pid, server_task) =
            spawn_initialized_worker(&fixture.root, &runtime_root, "s-351", "worker-s-351").await;
        let record = persist_record(&fixture.root, "s-351", Some(worker_instance_id.as_str()));
        drop(controller);
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        assert_eq!(
            runtime_of(&fixture.registry, "s-351").await.state,
            RuntimeState::Live
        );
        let (old_watchers, _) = watchers_of(&fixture.registry, "s-351").await;

        assert!(
            fixture
                .registry
                .insert_unavailable_record(record, RuntimeState::Conflict, IDENTITY_MISMATCH)
                .await
        );

        assert_eq!(
            runtime_of(&fixture.registry, "s-351").await.state,
            RuntimeState::Conflict
        );
        assert!(
            old_watchers
                .iter()
                .all(tokio_util::sync::CancellationToken::is_cancelled),
            "a replaced entry keeps no watcher"
        );
        server_task.abort();
    }

    /// Whether the store still holds a record of `session_id`.
    fn recorded(root: &Path, session_id: &str) -> bool {
        durable_desired_state(root, session_id).is_some()
    }

    /// The durable desired state of `session_id`, when it is recorded.
    fn durable_desired_state(root: &Path, session_id: &str) -> Option<DesiredState> {
        Store::new(root.join("data/metadata.jsonl"))
            .load_sessions()
            .expect("load store")
            .into_iter()
            .find(|record| record.session_id == session_id)
            .map(|record| record.desired_state)
    }

    /// Asserts that removing `session_id` fails with `code` and keeps the
    /// session exactly as it was, without retiring anything.
    async fn assert_removal_refused(fixture: &Fixture, session_id: &str, code: &str) {
        let error = fixture
            .registry
            .remove(&SessionId(session_id.to_owned()))
            .await
            .expect_err("the removal is refused");
        assert_eq!(error.code, code, "{error:?}");
        assert_eq!(
            durable_desired_state(&fixture.root, session_id),
            Some(DesiredState::Running),
            "the record is kept without a removal intent"
        );
        assert_eq!(
            runtime_of(&fixture.registry, session_id).await.state,
            RuntimeState::Conflict
        );
    }

    #[tokio::test]
    async fn removing_a_conflict_whose_journaled_worker_still_runs_is_refused() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        persist_record(&fixture.root, "s-356", Some("runtime-s-356"));
        // The test process stands in for a worker that outlived its job.
        write_live_journal(
            &fixture.root,
            "s-356",
            own_identity(),
            Some("runtime-s-356"),
        );
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        let runtime = runtime_of(&fixture.registry, "s-356").await;
        assert_eq!(runtime.state, RuntimeState::Conflict);
        assert_eq!(runtime.loss_reason.as_deref(), Some(SUPERVISION_AMBIGUOUS));

        assert_removal_refused(&fixture, "s-356", SUPERVISION_AMBIGUOUS).await;
    }

    #[tokio::test]
    async fn removing_a_conflict_whose_journal_names_another_generation_is_refused() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        persist_record(&fixture.root, "s-357", Some("runtime-s-357"));
        write_live_journal(&fixture.root, "s-357", dead_worker(), Some("runtime-s-357"));
        fixture.supervisor.script_job(
            service_id("s-357", TEST_GENERATION),
            present(ServiceState::Running, None),
        );
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        let runtime = runtime_of(&fixture.registry, "s-357").await;
        assert_eq!(runtime.loss_reason.as_deref(), Some(SUPERVISION_AMBIGUOUS));
        write_generation_journal(
            &fixture.root,
            "s-357",
            "efgh2345",
            own_identity(),
            Some("runtime-s-357"),
        );

        assert_removal_refused(&fixture, "s-357", IDENTITY_MISMATCH).await;
        assert!(
            fixture.supervisor.retired().is_empty(),
            "nothing is retired for a foreign journal"
        );
    }

    #[tokio::test]
    async fn removing_a_conflict_whose_record_names_no_worker_proves_the_journaled_one() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let mut record = persist_record(&fixture.root, "s-360", Some("runtime-s-360"));
        record.runtime.worker_id = None;
        record.info.runtime.as_mut().expect("runtime").worker_id = None;
        Store::new(fixture.root.join("data/metadata.jsonl"))
            .record_session(&record)
            .expect("persist a record naming no worker");
        // The test process stands in for a worker that journaled before
        // the daemon recorded it, and outlived its job.
        write_live_journal(
            &fixture.root,
            "s-360",
            own_identity(),
            Some("runtime-s-360"),
        );
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        let runtime = runtime_of(&fixture.registry, "s-360").await;
        assert_eq!(runtime.state, RuntimeState::Conflict);
        assert_eq!(runtime.loss_reason.as_deref(), Some(SUPERVISION_AMBIGUOUS));
        assert_eq!(runtime.worker_id, None);

        assert_removal_refused(&fixture, "s-360", SUPERVISION_AMBIGUOUS).await;
    }

    #[tokio::test]
    async fn removing_a_conflict_proves_every_journal_of_its_generation() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        persist_record(&fixture.root, "s-361", Some("runtime-s-361"));
        write_live_journal(&fixture.root, "s-361", dead_worker(), Some("runtime-s-361"));
        // A second journal claims the same generation; its worker runs.
        write_worker_journal(
            &fixture.root,
            "s-361",
            "worker-s-361-other",
            TEST_GENERATION,
            own_identity(),
            Some("runtime-s-361"),
        );
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        let runtime = runtime_of(&fixture.registry, "s-361").await;
        assert_eq!(runtime.state, RuntimeState::Conflict);
        assert_eq!(runtime.loss_reason.as_deref(), Some(SUPERVISION_AMBIGUOUS));

        assert_removal_refused(&fixture, "s-361", SUPERVISION_AMBIGUOUS).await;
    }

    #[tokio::test]
    async fn removing_a_conflict_over_a_foreign_job_is_refused() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        persist_record(&fixture.root, "s-358", Some("runtime-s-358"));
        write_live_journal(&fixture.root, "s-358", dead_worker(), Some("runtime-s-358"));
        fixture.supervisor.script_job(
            service_id("s-358", TEST_GENERATION),
            present(
                ServiceState::Running,
                Some(DefinitionFacts {
                    executable: PathBuf::from("/opt/other/pohunek-sessiond"),
                    arguments: vec![
                        "--session-id".to_owned(),
                        "s-358".to_owned(),
                        "--worker-generation".to_owned(),
                        TEST_GENERATION.to_owned(),
                    ],
                }),
            ),
        );
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        let runtime = runtime_of(&fixture.registry, "s-358").await;
        assert_eq!(runtime.loss_reason.as_deref(), Some(IDENTITY_MISMATCH));

        assert_removal_refused(&fixture, "s-358", IDENTITY_MISMATCH).await;
        assert!(
            fixture.supervisor.retired().is_empty(),
            "a job reconciliation classified foreign is never retired"
        );
    }

    #[tokio::test]
    async fn reconciled_removal_intent_evicts_the_listed_session() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let runtime_root = fixture.root.join("runtime/workers");
        let (controller, worker_instance_id, _child_pid, server_task) =
            spawn_initialized_worker(&fixture.root, &runtime_root, "s-359", "worker-s-359").await;
        let mut record = persist_record(&fixture.root, "s-359", Some(worker_instance_id.as_str()));
        drop(controller);
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        assert_eq!(
            runtime_of(&fixture.registry, "s-359").await.state,
            RuntimeState::Live
        );
        let (watchers, _) = watchers_of(&fixture.registry, "s-359").await;
        let mut events = fixture.registry.subscribe();
        record.desired_state = DesiredState::Removed;

        let adopted = fixture
            .registry
            .inner
            .sessions
            .lock()
            .await
            .get(&SessionId("s-359".to_owned()))
            .and_then(|entry| match &entry.runtime {
                crate::session::RuntimeHandle::Worker(worker) => Some(worker.clone()),
                crate::session::RuntimeHandle::Unavailable(_) => None,
            })
            .expect("adopted worker");
        let pending = Box::pin(
            fixture
                .registry
                .finish_reconciled_removal(adopted, record, true),
        )
        .await;

        assert!(!pending, "a confirmed stop finishes the removal");
        assert_eq!(
            fixture.supervisor.retired(),
            vec![service_id("s-359", TEST_GENERATION)],
            "the exact generation is retired before its record is deleted"
        );

        fixture
            .registry
            .inspect(&SessionId("s-359".to_owned()))
            .await
            .expect_err("the finished removal leaves the registry");
        assert!(!recorded(&fixture.root, "s-359"));
        assert!(watchers
            .iter()
            .all(tokio_util::sync::CancellationToken::is_cancelled));
        let removed = loop {
            let event = tokio::time::timeout(HANG_GUARD, events.recv())
                .await
                .expect("removal event")
                .expect("event stream");
            if event.event() == protocol::event::SESSION_REMOVED {
                break event;
            }
        };
        assert_eq!(removed.event(), protocol::event::SESSION_REMOVED);
        server_task.abort();
    }

    /// Persists a running record of `session_id` (see [`persist_record`])
    /// carrying a durable removal intent, as `remove` writes it before
    /// the daemon went away.
    fn persist_removal_intent(
        root: &Path,
        session_id: &str,
        worker_instance_id: Option<&str>,
    ) -> SessionRecord {
        let mut record = persist_record(root, session_id, worker_instance_id);
        record.desired_state = DesiredState::Removed;
        record.transaction = Some(crate::store::SessionTransaction {
            id: format!("remove-{session_id}"),
            kind: crate::store::TransactionKind::Remove,
            phase: "requested".to_owned(),
            previous_worker_id: None,
            previous_worker_instance_id: None,
            daemon_instance_id: None,
        });
        Store::new(root.join("data/metadata.jsonl"))
            .record_session(&record)
            .expect("persist removal intent");
        record
    }

    /// Leaves a worker log family and a resume binding of `record`, the
    /// state a finished removal must delete.
    fn seed_removal_leftovers(root: &Path, record: &SessionRecord) {
        let files = pohunek_logging::config::worker_files(&record.session_id)
            .expect("safe managed session id");
        let mut writer = pohunek_logging::Writer::open(
            &root.join("logs"),
            files,
            pohunek_logging::config::worker_policy().expect("valid worker log policy"),
        )
        .expect("open worker log family");
        std::io::Write::write_all(&mut writer, b"{\"worker\":\"running\"}\n")
            .expect("write worker log");
        drop(writer);
        Store::new(root.join("data/metadata.jsonl"))
            .record_resume(record.recovery.as_ref().expect("recovery"))
            .expect("persist resume binding");
    }

    /// Asserts that `session_id` left no record, listing, resume binding,
    /// or worker log behind.
    async fn assert_removal_finished(fixture: &Fixture, session_id: &str) {
        fixture
            .registry
            .inspect(&SessionId(session_id.to_owned()))
            .await
            .expect_err("the finished removal is not listed");
        assert!(!recorded(&fixture.root, session_id));
        assert!(
            !Store::new(fixture.root.join("data/metadata.jsonl"))
                .load_resume()
                .expect("load resume bindings")
                .iter()
                .any(|binding| binding.session_id == session_id),
            "the resume binding is cleared"
        );
        assert!(
            std::fs::read_dir(fixture.root.join("logs"))
                .expect("read log directory")
                .next()
                .is_none(),
            "the worker log family is deleted"
        );
    }

    /// Waits until the journal directory of `session_id` is gone.
    ///
    /// A removal retried in the background deletes the record, and only
    /// then the journals, so the record being gone does not yet mean the
    /// directory is.
    async fn wait_journals_deleted(fixture: &Fixture, session_id: &str) {
        pohunek_test_support::wait::wait_until(
            "the removal deletes the journal directory",
            || async {
                (!fixture.root.join("state/workers").join(session_id).exists()).then_some(())
            },
        )
        .await;
    }

    /// Asserts that the journal directory of `session_id` is gone.
    fn assert_journals_deleted(fixture: &Fixture, session_id: &str) {
        assert!(
            !fixture.root.join("state/workers").join(session_id).exists(),
            "the journal directory is deleted with the record"
        );
    }

    #[tokio::test]
    async fn removal_intent_with_a_terminal_journal_finishes_at_startup() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let record = persist_removal_intent(&fixture.root, "s-370", Some("runtime-s-370"));
        seed_removal_leftovers(&fixture.root, &record);
        write_terminal_journal(&fixture.root, "s-370", "runtime-s-370");
        let id = service_id("s-370", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Unknown, None));

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        assert_removal_finished(&fixture, "s-370").await;
        assert_journals_deleted(&fixture, "s-370");
        assert_eq!(fixture.supervisor.retired(), vec![id.clone()]);
        assert!(!discovered(&fixture.supervisor, &id).await);
    }

    #[tokio::test]
    async fn removal_intent_whose_job_ended_finishes_at_startup() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let record = persist_removal_intent(&fixture.root, "s-371", Some("runtime-s-371"));
        seed_removal_leftovers(&fixture.root, &record);
        write_live_journal(
            &fixture.root,
            "s-371",
            dead_worker_with_realistic_start(),
            Some("runtime-s-371"),
        );
        let id = service_id("s-371", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Failed, None));

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        assert_removal_finished(&fixture, "s-371").await;
        assert_journals_deleted(&fixture, "s-371");
        assert_eq!(fixture.supervisor.retired(), vec![id]);
    }

    #[tokio::test]
    async fn removal_intent_whose_generation_cannot_be_retired_is_retried() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let record = persist_removal_intent(&fixture.root, "s-372", Some("runtime-s-372"));
        seed_removal_leftovers(&fixture.root, &record);
        write_terminal_journal(&fixture.root, "s-372", "runtime-s-372");
        let id = service_id("s-372", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Stopped, None));
        fixture.supervisor.script_retire_unavailable(id.clone());

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-372").await;
        assert_eq!(runtime.state, RuntimeState::Reconnecting);
        assert_eq!(
            runtime.loss_reason.as_deref(),
            Some(SUPERVISION_UNAVAILABLE)
        );
        assert_eq!(
            durable_desired_state(&fixture.root, "s-372"),
            Some(DesiredState::Removed),
            "an unretired generation keeps the removal intent"
        );
        assert_eq!(retire_count(&fixture.supervisor, &id), 1);
        assert!(
            fixture.root.join("state/workers/s-372").is_dir(),
            "the journals stay until the record is gone"
        );

        wait_removed(&fixture, "s-372").await;
        assert_removal_finished(&fixture, "s-372").await;
        wait_journals_deleted(&fixture, "s-372").await;
        assert_eq!(retire_count(&fixture.supervisor, &id), 2);
    }

    #[tokio::test]
    async fn ended_generation_is_lost_only_after_its_job_is_retired() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        persist_record(&fixture.root, "s-373", Some("runtime-s-373"));
        write_live_journal(
            &fixture.root,
            "s-373",
            dead_worker_with_realistic_start(),
            Some("runtime-s-373"),
        );
        let id = service_id("s-373", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Failed, None));
        fixture.supervisor.script_retire_unavailable(id.clone());

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-373").await;
        assert_eq!(runtime.state, RuntimeState::Reconnecting);
        assert_eq!(
            runtime.loss_reason.as_deref(),
            Some(SUPERVISION_UNAVAILABLE)
        );
        assert!(discovered(&fixture.supervisor, &id).await);

        let runtime = wait_state(&fixture.registry, "s-373", RuntimeState::Lost).await;
        assert_eq!(runtime.loss_reason.as_deref(), Some(RUNTIME_LOST));
        assert_eq!(retire_count(&fixture.supervisor, &id), 2);
        assert!(!discovered(&fixture.supervisor, &id).await);
    }

    /// The identity of the test process, standing for a caller outside every
    /// session tree.
    fn outside_peer() -> crate::session::ControlPeer {
        let (pid, start) = own_identity();
        crate::session::ControlPeer::for_test(crate::procwatch::ProcessIdentity {
            pid,
            start_identity: crate::procwatch::StartIdentity::new(start),
        })
    }

    /// A process standing for a session's worker, killed when dropped.
    struct StandInWorker(std::process::Child);

    impl StandInWorker {
        fn spawn() -> Self {
            Self(
                std::process::Command::new("sleep")
                    .arg("60")
                    .spawn()
                    .expect("spawn a stand-in worker"),
            )
        }

        fn identity(&self) -> (u32, u64) {
            let identity = HostInspector::new()
                .identity(self.0.id())
                .expect("inspect the stand-in worker")
                .expect("the stand-in worker runs");
            (identity.pid, identity.start_identity.get())
        }

        fn peer(&self) -> crate::session::ControlPeer {
            let (pid, start) = self.identity();
            crate::session::ControlPeer::for_test(crate::procwatch::ProcessIdentity {
                pid,
                start_identity: crate::procwatch::StartIdentity::new(start),
            })
        }
    }

    impl Drop for StandInWorker {
        fn drop(&mut self) {
            let _killed = self.0.kill();
            let _reaped = self.0.wait();
        }
    }

    fn record_worker(root: &Path, mut record: SessionRecord, worker: Option<(u32, u64)>) {
        record.worker_process = worker.map(|(pid, start_identity)| crate::store::WorkerProcess {
            pid,
            start_identity,
            boot_identity: crate::session::host_boot_id().expect("the host names its boot"),
        });
        Store::new(root.join("data/metadata.jsonl"))
            .record_session(&record)
            .expect("persist the record with its worker");
    }

    /// A session whose supervisor cannot be reached is `Reconnecting`: the
    /// worker the record names is gone, so its tree has nothing left to
    /// place and the owner's terminal stays the owner.
    #[tokio::test]
    async fn a_reconnecting_session_whose_recorded_worker_is_gone_does_not_lock_out_the_owner() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let gone = dead_worker_with_realistic_start();
        let record = persist_record(&fixture.root, "s-9101", Some("runtime-s-9101"));
        record_worker(&fixture.root, record, Some(gone));
        write_live_journal(&fixture.root, "s-9101", gone, Some("runtime-s-9101"));
        let id = service_id("s-9101", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Failed, None));
        fixture.supervisor.script_retire_unavailable(id.clone());

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-9101").await;
        assert_eq!(runtime.state, RuntimeState::Reconnecting);
        assert!(fixture.registry.root_findings().await.unverified.is_empty());
        let (class, keep) = fixture.registry.classify_caller(&outside_peer()).await;
        assert_eq!(class, crate::session::rights::CallerClass::Owner);
        assert!(keep);
    }

    /// The same session with no recorded worker cannot be placed, so an
    /// outside caller is refused and the doctor names the session until the
    /// supervisor answers and the runtime is settled.
    #[tokio::test]
    async fn a_reconnecting_session_with_no_recorded_worker_is_a_named_fault_until_it_settles() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        persist_record(&fixture.root, "s-9102", Some("runtime-s-9102"));
        write_live_journal(
            &fixture.root,
            "s-9102",
            dead_worker_with_realistic_start(),
            Some("runtime-s-9102"),
        );
        let id = service_id("s-9102", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Failed, None));
        fixture.supervisor.script_retire_unavailable(id.clone());

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-9102").await;
        assert_eq!(runtime.state, RuntimeState::Reconnecting);
        let session = SessionId("s-9102".to_owned());
        let findings = fixture.registry.root_findings().await;
        assert_eq!(findings.unverified, vec![session.clone()]);
        let (class, keep) = fixture.registry.classify_caller(&outside_peer()).await;
        assert_eq!(class, crate::session::rights::CallerClass::Unattributed);
        assert!(!keep, "the placement is made again on the next request");
        let check = crate::doctor::session_rights_check(false, &findings);
        assert_eq!(check.status, protocol::DoctorStatus::Fail);
        assert!(check.detail.contains("s-9102"), "{}", check.detail);
        let refused = crate::session::rights::Denial::UnattributedCaller.error();
        assert!(
            refused
                .recover
                .as_deref()
                .is_some_and(|hint| hint.contains("pohunek doctor")
                    && hint.contains("pohunek service status")),
            "{refused:?}"
        );

        wait_state(&fixture.registry, "s-9102", RuntimeState::Lost).await;
        assert!(fixture.registry.root_findings().await.unverified.is_empty());
        let (class, _keep) = fixture.registry.classify_caller(&outside_peer()).await;
        assert_eq!(class, crate::session::rights::CallerClass::Owner);
    }

    /// A host that cannot name its boot leaves the recorded worker
    /// unplaced instead of judging it stale: the session is unverified
    /// and an outside caller is refused until the runtime is settled
    /// (reattached or lost).
    #[tokio::test]
    async fn a_reconnecting_session_with_an_unreadable_boot_identity_is_unverified() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let gone = dead_worker_with_realistic_start();
        let record = persist_record(&fixture.root, "s-9106", Some("runtime-s-9106"));
        record_worker(&fixture.root, record, Some(gone));
        write_live_journal(&fixture.root, "s-9106", gone, Some("runtime-s-9106"));
        let id = service_id("s-9106", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Failed, None));
        fixture.supervisor.script_retire_unavailable(id.clone());
        fixture
            .registry
            .inner
            .boot_identity_blocked
            .store(true, std::sync::atomic::Ordering::Relaxed);

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-9106").await;
        assert_eq!(runtime.state, RuntimeState::Reconnecting);
        let session = SessionId("s-9106".to_owned());
        let findings = fixture.registry.root_findings().await;
        assert_eq!(findings.unverified, vec![session]);
        let (class, keep) = fixture.registry.classify_caller(&outside_peer()).await;
        assert_eq!(class, crate::session::rights::CallerClass::Unattributed);
        assert!(!keep, "the placement is made again on the next request");
    }

    /// A live worker the daemon refuses to adopt keeps attributing its
    /// processes to their session from the recorded identity, and the doctor
    /// names the session.
    #[tokio::test]
    async fn a_refused_runtime_with_a_live_worker_still_places_its_processes_in_their_session() {
        let fixture = fixture_retrying(Arc::new(RetryInspector::default()));
        let runtime_root = fixture.root.join("runtime/workers");
        let (controller, worker_instance_id, _child_pid, server_task) =
            spawn_initialized_worker(&fixture.root, &runtime_root, "s-9103", "worker-s-9103").await;
        let record = persist_record(&fixture.root, "s-9103", Some(worker_instance_id.as_str()));
        let stand_in = StandInWorker::spawn();
        record_worker(&fixture.root, record, Some(stand_in.identity()));
        drop(controller);
        let socket = runtime_root
            .join("s-9103")
            .join(pohunek_paths::WORKER_SOCKET_NAME);
        let hidden = socket.with_extension("hidden");
        std::fs::rename(&socket, &hidden).expect("hide the worker socket");
        fixture.supervisor.script_job(
            service_id("s-9103", TEST_GENERATION),
            present(ServiceState::Running, None),
        );

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-9103").await;
        assert_eq!(runtime.state, RuntimeState::Conflict);
        let session = SessionId("s-9103".to_owned());
        let (class, keep) = fixture.registry.classify_caller(&stand_in.peer()).await;
        assert_eq!(
            class,
            crate::session::rights::CallerClass::Session(session.clone())
        );
        assert!(keep);
        let (class, _keep) = fixture.registry.classify_caller(&outside_peer()).await;
        assert_eq!(class, crate::session::rights::CallerClass::Owner);
        let findings = fixture.registry.root_findings().await;
        assert_eq!(findings.unadopted, vec![session]);
        let check = crate::doctor::session_rights_check(false, &findings);
        assert_eq!(check.status, protocol::DoctorStatus::Warn);
        assert!(check.detail.contains("s-9103"), "{}", check.detail);
        server_task.abort();
    }

    /// A record written before schema 22 names no worker. A live worker
    /// that answers but does not match the record is refused, and the
    /// identity it reported places its processes in the session, so the
    /// owner's terminal is neither locked out nor given a stale placement.
    #[tokio::test]
    async fn a_pre_schema_22_record_whose_live_worker_is_refused_is_placed_through_the_observed_worker(
    ) {
        let fixture = fixture_retrying(Arc::new(RetryInspector::default()));
        let runtime_root = fixture.root.join("runtime/workers");
        let (controller, _worker_instance_id, _child_pid, server_task) =
            spawn_initialized_worker(&fixture.root, &runtime_root, "s-9104", "worker-s-9104").await;
        persist_record(&fixture.root, "s-9104", Some("another-instance"));
        drop(controller);
        fixture.supervisor.script_job(
            service_id("s-9104", TEST_GENERATION),
            present(ServiceState::Running, None),
        );

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-9104").await;
        assert_eq!(runtime.state, RuntimeState::Conflict);
        let session = SessionId("s-9104".to_owned());
        let findings = fixture.registry.root_findings().await;
        assert!(findings.unverified.is_empty());
        assert!(findings.unplaced.is_empty(), "{findings:?}");
        assert_eq!(findings.unadopted, vec![session.clone()]);
        // The in-process worker is this process, so its identity is the
        // one the snapshot reported and the stored record now holds.
        let (class, keep) = fixture.registry.classify_caller(&outside_peer()).await;
        assert_eq!(class, crate::session::rights::CallerClass::Session(session));
        assert!(keep);
        let stored = Store::new(fixture.root.join("data/metadata.jsonl"))
            .load_session("s-9104")
            .expect("load")
            .expect("the record stays");
        assert!(stored.worker_process.is_some());
        server_task.abort();
    }

    /// A refused runtime no worker identity is known for does not fault the
    /// host: the owner keeps owner rights and the doctor names the session.
    #[tokio::test]
    async fn a_refused_runtime_without_any_worker_identity_leaves_the_owner_in_charge() {
        let fixture = fixture_retrying(Arc::new(RetryInspector::default()));
        let runtime_root = fixture.root.join("runtime/workers");
        let (controller, worker_instance_id, _child_pid, server_task) =
            spawn_initialized_worker(&fixture.root, &runtime_root, "s-9105", "worker-s-9105").await;
        persist_record(&fixture.root, "s-9105", Some(worker_instance_id.as_str()));
        drop(controller);
        let socket = runtime_root
            .join("s-9105")
            .join(pohunek_paths::WORKER_SOCKET_NAME);
        std::fs::rename(&socket, socket.with_extension("hidden")).expect("hide the socket");
        fixture.supervisor.script_job(
            service_id("s-9105", TEST_GENERATION),
            present(ServiceState::Running, None),
        );

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-9105").await;
        assert_eq!(runtime.state, RuntimeState::Conflict);
        let findings = fixture.registry.root_findings().await;
        assert!(findings.unverified.is_empty());
        assert_eq!(findings.unplaced, vec![SessionId("s-9105".to_owned())]);
        let (class, _keep) = fixture.registry.classify_caller(&outside_peer()).await;
        assert_eq!(class, crate::session::rights::CallerClass::Owner);
        let check = crate::doctor::session_rights_check(false, &findings);
        assert_eq!(check.status, protocol::DoctorStatus::Warn);
        assert!(check.detail.contains("s-9105"), "{}", check.detail);
        server_task.abort();
    }

    /// A worker identity recorded under another boot names no process: the
    /// pid and start counter of a past boot could match an unrelated one.
    #[tokio::test]
    async fn a_worker_identity_recorded_under_another_boot_places_nothing() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let stand_in = StandInWorker::spawn();
        let (pid, start_identity) = stand_in.identity();
        let mut record = persist_record(&fixture.root, "s-9106", Some("runtime-s-9106"));
        record.worker_process = Some(crate::store::WorkerProcess {
            pid,
            start_identity,
            boot_identity: "a-boot-that-is-not-this-one".to_owned(),
        });
        Store::new(fixture.root.join("data/metadata.jsonl"))
            .record_session(&record)
            .expect("persist the record");
        let id = service_id("s-9106", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Failed, None));
        fixture.supervisor.script_retire_unavailable(id);

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-9106").await;
        assert_eq!(runtime.state, RuntimeState::Reconnecting);
        assert!(
            fixture.registry.root_findings().await.unverified.is_empty(),
            "a worker of another boot is gone, not a missing root"
        );
        let (class, keep) = fixture.registry.classify_caller(&stand_in.peer()).await;
        assert_eq!(class, crate::session::rights::CallerClass::Owner);
        assert!(keep);
    }

    #[tokio::test]
    async fn replayed_removal_retires_the_generation_and_cleans_up() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let runtime_root = fixture.root.join("runtime/workers");
        let (controller, worker_instance_id, _child_pid, server_task) =
            spawn_initialized_worker(&fixture.root, &runtime_root, "s-374", "worker-s-374").await;
        let record =
            persist_removal_intent(&fixture.root, "s-374", Some(worker_instance_id.as_str()));
        seed_removal_leftovers(&fixture.root, &record);
        drop(controller);
        let id = service_id("s-374", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Running, None));

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        assert_removal_finished(&fixture, "s-374").await;
        assert_eq!(fixture.supervisor.retired(), vec![id]);
        server_task.abort();
    }

    #[tokio::test]
    async fn replayed_removal_keeps_its_intent_until_the_generation_is_retired() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let runtime_root = fixture.root.join("runtime/workers");
        let (controller, worker_instance_id, _child_pid, server_task) =
            spawn_initialized_worker(&fixture.root, &runtime_root, "s-375", "worker-s-375").await;
        let record =
            persist_removal_intent(&fixture.root, "s-375", Some(worker_instance_id.as_str()));
        seed_removal_leftovers(&fixture.root, &record);
        drop(controller);
        let id = service_id("s-375", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Running, None));
        fixture.supervisor.script_retire_unavailable(id.clone());

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-375").await;
        assert_eq!(runtime.state, RuntimeState::Reconnecting);
        assert_eq!(
            runtime.loss_reason.as_deref(),
            Some(SUPERVISION_UNAVAILABLE)
        );
        assert_eq!(
            durable_desired_state(&fixture.root, "s-375"),
            Some(DesiredState::Removed),
            "a stopped worker whose generation survived keeps the removal intent"
        );
        assert_eq!(retire_count(&fixture.supervisor, &id), 1);

        wait_removed(&fixture, "s-375").await;
        assert_removal_finished(&fixture, "s-375").await;
        assert_eq!(retire_count(&fixture.supervisor, &id), 2);
        server_task.abort();
    }

    /// A process-table scan that aborts after the replayed stop (a task
    /// mid-fork or mid-exit on a loaded host) proves no marked process
    /// gone, so the session waits as `runtime_supervision_ambiguous` with
    /// its removal intent and nothing deleted, and the re-check finishes
    /// the removal once the table reads.
    #[tokio::test]
    async fn replayed_removal_keeps_its_intent_until_the_sweep_is_confirmed() {
        let inspector = Arc::new(RetryInspector::default());
        let fixture =
            fixture_retrying(Arc::<RetryInspector>::clone(&inspector) as Arc<dyn ProcessInspector>);
        let runtime_root = fixture.root.join("runtime/workers");
        let (controller, worker_instance_id, _child_pid, server_task) =
            spawn_initialized_worker(&fixture.root, &runtime_root, "s-382", "worker-s-382").await;
        let record =
            persist_removal_intent(&fixture.root, "s-382", Some(worker_instance_id.as_str()));
        seed_removal_leftovers(&fixture.root, &record);
        drop(controller);
        fixture.supervisor.script_job(
            service_id("s-382", TEST_GENERATION),
            present(ServiceState::Running, None),
        );
        inspector.fail_enumeration(true);

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        assert_removal_waits_for_the_sweep(&fixture, "s-382").await;
        assert!(
            std::fs::read_dir(fixture.root.join("logs"))
                .expect("read log directory")
                .next()
                .is_some(),
            "nothing the session owns is deleted before the sweep is confirmed"
        );

        inspector.fail_enumeration(false);
        wait_removed(&fixture, "s-382").await;
        assert_removal_finished(&fixture, "s-382").await;
        server_task.abort();
    }

    /// Persists a running record of `session_id` (see [`persist_record`])
    /// carrying a durable stop intent, as `stop` writes it before the
    /// daemon went away.
    fn persist_stop_intent(
        root: &Path,
        session_id: &str,
        worker_instance_id: Option<&str>,
    ) -> SessionRecord {
        let mut record = persist_record(root, session_id, worker_instance_id);
        record.desired_state = DesiredState::Stopped;
        record.transaction = Some(crate::store::SessionTransaction {
            id: format!("stop-{session_id}"),
            kind: crate::store::TransactionKind::Stop,
            phase: "requested".to_owned(),
            previous_worker_id: None,
            previous_worker_instance_id: None,
            daemon_instance_id: None,
        });
        Store::new(root.join("data/metadata.jsonl"))
            .record_session(&record)
            .expect("persist stop intent");
        record
    }

    /// The durable transaction of `session_id`, when it is recorded.
    fn durable_transaction(
        root: &Path,
        session_id: &str,
    ) -> Option<crate::store::SessionTransaction> {
        Store::new(root.join("data/metadata.jsonl"))
            .load_sessions()
            .expect("load store")
            .into_iter()
            .find(|record| record.session_id == session_id)
            .and_then(|record| record.transaction)
    }

    #[tokio::test]
    async fn failed_stop_replay_keeps_the_intent_and_the_retry_replays_it() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let runtime_root = fixture.root.join("runtime/workers");
        let (controller, worker_instance_id, child_pid, server_task) =
            spawn_initialized_worker(&fixture.root, &runtime_root, "s-390", "worker-s-390").await;
        let record = persist_stop_intent(&fixture.root, "s-390", Some(worker_instance_id.as_str()));
        fixture.supervisor.script_job(
            service_id("s-390", TEST_GENERATION),
            present(ServiceState::Running, None),
        );
        let snapshot = controller.inspect().await.expect("inspect live worker");
        // A released lease is refused every scoped request, so this
        // replay fails while the worker and its PTY stay up.
        controller
            .release_controller()
            .await
            .expect("release the controller lease");

        let pending = Box::pin(fixture.registry.reconcile_record(
            record,
            Some((controller, snapshot)),
            false,
        ))
        .await;

        assert!(
            pending,
            "a failed stop replay needs the background re-check"
        );
        let runtime = runtime_of(&fixture.registry, "s-390").await;
        assert_eq!(runtime.state, RuntimeState::Reconnecting);
        assert_eq!(
            runtime.loss_reason.as_deref(),
            Some(SUPERVISION_UNAVAILABLE)
        );
        assert_eq!(
            durable_desired_state(&fixture.root, "s-390"),
            Some(DesiredState::Stopped)
        );
        assert!(
            durable_transaction(&fixture.root, "s-390").is_some(),
            "the failed replay keeps the stop intent"
        );
        assert!(
            HostInspector::new()
                .identity(child_pid)
                .is_ok_and(|identity| identity.is_some()),
            "the failed replay stopped nothing"
        );

        // Startup schedules the retry for a pending reconciliation.
        let session = SessionId("s-390".to_owned());
        fixture.registry.schedule_supervision_retry(&session);
        wait_state(&fixture.registry, "s-390", RuntimeState::Terminal).await;

        let stopped = fixture
            .registry
            .inspect(&session)
            .await
            .expect("stopped session stays visible");
        assert_eq!(stopped.state, protocol::SessionState::Stopped);
        assert_eq!(
            durable_transaction(&fixture.root, "s-390"),
            None,
            "the replayed stop commits the intent"
        );
        server_task.abort();
    }

    #[tokio::test]
    async fn stop_intent_of_a_stopping_worker_is_replayed() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let runtime_root = fixture.root.join("runtime/workers");
        let (controller, worker_instance_id, _child_pid, server_task) =
            spawn_initialized_worker(&fixture.root, &runtime_root, "s-391", "worker-s-391").await;
        let record = persist_stop_intent(&fixture.root, "s-391", Some(worker_instance_id.as_str()));
        let mut snapshot = controller.inspect().await.expect("inspect live worker");
        // A worker whose earlier stop still waits for its terminal commit
        // reports `Stopping`; its stop intent is replayed, not imported.
        snapshot.phase = pohunek_worker_protocol::RuntimePhase::Stopping;

        let pending = Box::pin(fixture.registry.reconcile_record(
            record,
            Some((controller, snapshot)),
            false,
        ))
        .await;

        assert!(!pending);
        let stopped = fixture
            .registry
            .inspect(&SessionId("s-391".to_owned()))
            .await
            .expect("stopped session stays visible");
        assert_eq!(stopped.state, protocol::SessionState::Stopped);
        assert_eq!(
            stopped.runtime.expect("runtime").state,
            RuntimeState::Terminal
        );
        assert_eq!(durable_transaction(&fixture.root, "s-391"), None);
        server_task.abort();
    }

    #[tokio::test]
    async fn removing_a_conflicting_session_retires_its_generation_first() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        persist_record(&fixture.root, "s-352", Some("runtime-s-352"));
        write_live_journal(&fixture.root, "s-352", dead_worker(), Some("runtime-s-352"));
        let id = service_id("s-352", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Running, None));
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        let runtime = runtime_of(&fixture.registry, "s-352").await;
        assert_eq!(runtime.state, RuntimeState::Conflict);
        assert!(fixture.supervisor.retired().is_empty());

        let removed = fixture
            .registry
            .remove(&SessionId("s-352".to_owned()))
            .await
            .expect("remove the conflicting session");

        assert!(removed.removed);
        assert_eq!(fixture.supervisor.retired(), vec![id]);
        assert!(!recorded(&fixture.root, "s-352"));
    }

    /// The background supervision retry sleeps before it re-attempts the
    /// removal, so the clock is paused: the retried removal below is issued
    /// before that delay can elapse, however slow the fsyncs are.
    #[tokio::test(start_paused = true)]
    async fn removal_whose_record_cannot_be_deleted_stays_listed_for_a_retry() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        persist_record(&fixture.root, "s-376", Some("runtime-s-376"));
        write_live_journal(&fixture.root, "s-376", dead_worker(), Some("runtime-s-376"));
        let id = service_id("s-376", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Running, None));
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        assert_eq!(
            runtime_of(&fixture.registry, "s-376").await.state,
            RuntimeState::Conflict
        );
        let session = SessionId("s-376".to_owned());
        let mut events = fixture.registry.subscribe();
        // The removal intent is the first write; the record deletion that
        // follows the eviction is the second.
        fixture
            .registry
            .inner
            .store
            .as_ref()
            .expect("registry store")
            .fail_write_before_rename_after(2);

        let error = fixture
            .registry
            .remove(&session)
            .await
            .expect_err("the record deletion fails");

        assert_eq!(error.code, "session_store_failed");
        assert_eq!(
            durable_desired_state(&fixture.root, "s-376"),
            Some(DesiredState::Removed),
            "the failed deletion keeps the removal intent"
        );
        assert_eq!(
            runtime_of(&fixture.registry, "s-376").await.state,
            RuntimeState::Conflict,
            "the session stays listed for a retried removal"
        );
        while let Ok(event) = events.try_recv() {
            assert_ne!(
                event.event(),
                protocol::event::SESSION_REMOVED,
                "an unfinished removal is not announced"
            );
        }

        let removed = fixture
            .registry
            .remove(&session)
            .await
            .expect("the retried removal finishes");

        assert!(removed.removed);
        assert!(!recorded(&fixture.root, "s-376"));
        assert_eq!(retire_count(&fixture.supervisor, &id), 2);
        let mut announced = false;
        while let Ok(event) = events.try_recv() {
            announced |= event.event() == protocol::event::SESSION_REMOVED;
        }
        assert!(announced, "the finished removal is announced");
    }

    #[tokio::test]
    async fn reconciled_removal_whose_record_cannot_be_deleted_is_retried() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let record = persist_removal_intent(&fixture.root, "s-377", Some("runtime-s-377"));
        seed_removal_leftovers(&fixture.root, &record);
        write_terminal_journal(&fixture.root, "s-377", "runtime-s-377");
        let id = service_id("s-377", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Unknown, None));
        // Clearing the resume binding is the first write; the record
        // deletion is the second.
        fixture
            .registry
            .inner
            .store
            .as_ref()
            .expect("registry store")
            .fail_write_before_rename_after(2);

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-377").await;
        assert_eq!(runtime.state, RuntimeState::Reconnecting);
        assert_eq!(
            runtime.loss_reason.as_deref(),
            Some(SUPERVISION_UNAVAILABLE)
        );
        assert_eq!(
            durable_desired_state(&fixture.root, "s-377"),
            Some(DesiredState::Removed),
            "the failed deletion keeps the removal intent"
        );
        assert_eq!(retire_count(&fixture.supervisor, &id), 1);

        wait_removed(&fixture, "s-377").await;
        assert_removal_finished(&fixture, "s-377").await;
        assert_eq!(retire_count(&fixture.supervisor, &id), 2);
    }

    /// A fixture whose marker reads fail until the returned inspector
    /// is told otherwise; the process table is the readable host view.
    /// A fixture whose unreadable markers stay unreadable until the test
    /// clears them, with retries on the short test delay.
    fn unreadable_marker_fixture() -> (Fixture, Arc<RetryInspector>) {
        let inspector = Arc::new(RetryInspector::default());
        inspector.fail_markers(true);
        let fixture =
            fixture_retrying(Arc::<RetryInspector>::clone(&inspector) as Arc<dyn ProcessInspector>);
        (fixture, inspector)
    }

    /// Asserts that `session_id` waits, listed and recorded with its
    /// removal intent, for its runtime's marked processes to be swept.
    async fn assert_removal_waits_for_the_sweep(fixture: &Fixture, session_id: &str) {
        let runtime = runtime_of(&fixture.registry, session_id).await;
        assert_eq!(runtime.state, RuntimeState::Conflict);
        assert_eq!(runtime.loss_reason.as_deref(), Some(SUPERVISION_AMBIGUOUS));
        assert_eq!(
            durable_desired_state(&fixture.root, session_id),
            Some(DesiredState::Removed),
            "an unconfirmed sweep keeps the removal intent"
        );
    }

    #[tokio::test]
    async fn removal_intent_with_a_terminal_journal_waits_for_a_confirmed_sweep() {
        let (fixture, inspector) = unreadable_marker_fixture();
        let marked = Marked::spawn(&fixture.root, "runtime-s-378");
        let record = persist_removal_intent(&fixture.root, "s-378", Some("runtime-s-378"));
        seed_removal_leftovers(&fixture.root, &record);
        write_terminal_journal(&fixture.root, "s-378", "runtime-s-378");
        let id = service_id("s-378", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Unknown, None));

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        assert_removal_waits_for_the_sweep(&fixture, "s-378").await;
        assert!(
            marked.alive(),
            "an unreadable marker is never a signal permit"
        );

        inspector.fail_markers(false);
        wait_removed(&fixture, "s-378").await;
        assert_removal_finished(&fixture, "s-378").await;
        marked.wait_gone().await;
    }

    #[tokio::test]
    async fn removal_intent_whose_job_ended_waits_for_a_confirmed_sweep() {
        let (fixture, inspector) = unreadable_marker_fixture();
        let marked = Marked::spawn(&fixture.root, "runtime-s-379");
        let record = persist_removal_intent(&fixture.root, "s-379", Some("runtime-s-379"));
        seed_removal_leftovers(&fixture.root, &record);
        write_live_journal(&fixture.root, "s-379", dead_worker(), Some("runtime-s-379"));
        let id = service_id("s-379", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Failed, None));

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        assert_removal_waits_for_the_sweep(&fixture, "s-379").await;
        assert!(marked.alive());

        inspector.fail_markers(false);
        wait_removed(&fixture, "s-379").await;
        assert_removal_finished(&fixture, "s-379").await;
        marked.wait_gone().await;
    }

    #[tokio::test]
    async fn removal_sweeps_every_runtime_of_its_generation() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let recorded_runtime = Marked::spawn(&fixture.root, "runtime-s-380");
        let journaled_runtime = Marked::spawn(&fixture.root, "runtime-s-380-journaled");
        let bystander = Marked::spawn(&fixture.root, "runtime-s-380-other");
        persist_record(&fixture.root, "s-380", Some("runtime-s-380"));
        write_live_journal(&fixture.root, "s-380", dead_worker(), Some("runtime-s-380"));
        // A second journal of the generation names a runtime the record
        // does not.
        write_worker_journal(
            &fixture.root,
            "s-380",
            "worker-s-380-other",
            TEST_GENERATION,
            dead_worker(),
            Some("runtime-s-380-journaled"),
        );
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        let runtime = runtime_of(&fixture.registry, "s-380").await;
        assert_eq!(runtime.loss_reason.as_deref(), Some(SUPERVISION_AMBIGUOUS));

        let removed = fixture
            .registry
            .remove(&SessionId("s-380".to_owned()))
            .await
            .expect("remove once every worker is gone");

        assert!(removed.removed);
        assert!(!recorded(&fixture.root, "s-380"));
        recorded_runtime.wait_gone().await;
        journaled_runtime.wait_gone().await;
        assert!(bystander.alive(), "another runtime is never swept");
    }

    #[tokio::test]
    async fn explicit_removal_keeps_its_intent_until_the_runtime_is_swept() {
        let inspector = Arc::new(RetryInspector::default());
        let fixture =
            fixture(Arc::<RetryInspector>::clone(&inspector) as Arc<dyn ProcessInspector>);
        let marked = Marked::spawn(&fixture.root, "runtime-s-381");
        persist_record(&fixture.root, "s-381", Some("runtime-s-381"));
        write_live_journal(&fixture.root, "s-381", dead_worker(), Some("runtime-s-381"));
        let id = service_id("s-381", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Running, None));
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        assert_eq!(
            runtime_of(&fixture.registry, "s-381").await.state,
            RuntimeState::Conflict
        );
        let session = SessionId("s-381".to_owned());
        inspector.fail_markers(true);

        let error = fixture
            .registry
            .remove(&session)
            .await
            .expect_err("an unconfirmed sweep blocks the removal");

        assert_eq!(error.code, SUPERVISION_AMBIGUOUS, "{error:?}");
        assert_removal_waits_for_the_sweep(&fixture, "s-381").await;
        assert!(marked.alive());
        assert_eq!(fixture.supervisor.retired(), vec![id.clone()]);

        inspector.fail_markers(false);
        let removed = fixture
            .registry
            .remove(&session)
            .await
            .expect("the retried removal sweeps and finishes");

        assert!(removed.removed);
        assert!(!recorded(&fixture.root, "s-381"));
        marked.wait_gone().await;
    }

    #[tokio::test]
    async fn removing_a_reconnecting_session_keeps_it_until_its_generation_is_retired() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        persist_record(&fixture.root, "s-353", Some("runtime-s-353"));
        write_live_journal(&fixture.root, "s-353", dead_worker(), Some("runtime-s-353"));
        let id = service_id("s-353", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), JobScript::Unavailable);
        fixture.supervisor.fail_discovery();
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        let runtime = runtime_of(&fixture.registry, "s-353").await;
        assert_eq!(runtime.state, RuntimeState::Reconnecting);
        let session = SessionId("s-353".to_owned());

        let error = fixture
            .registry
            .remove(&session)
            .await
            .expect_err("an unretirable generation blocks removal");

        assert_eq!(error.code, SUPERVISION_UNAVAILABLE);
        assert_eq!(fixture.supervisor.retired(), vec![id.clone()]);
        assert_eq!(
            durable_desired_state(&fixture.root, "s-353"),
            Some(DesiredState::Running),
            "a failed retirement leaves no removal intent"
        );
        fixture
            .registry
            .inspect(&session)
            .await
            .expect("the session stays listed");

        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Running, None));
        let removed = fixture
            .registry
            .remove(&session)
            .await
            .expect("remove once the generation can be retired");

        assert!(removed.removed);
        assert_eq!(fixture.supervisor.retired(), vec![id.clone(), id]);
        assert!(!recorded(&fixture.root, "s-353"));
    }

    #[tokio::test]
    async fn removing_a_possibly_live_runtime_without_a_generation_is_refused() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let mut record = persist_record(&fixture.root, "s-354", Some("runtime-s-354"));
        record.runtime.service_id = None;
        record.runtime.generation = None;
        record.runtime.executable = None;
        assert!(
            fixture
                .registry
                .insert_unavailable_record(record, RuntimeState::Conflict, IDENTITY_MISMATCH)
                .await
        );
        let session = SessionId("s-354".to_owned());

        let error = fixture
            .registry
            .remove(&session)
            .await
            .expect_err("nothing identifies the worker to retire");

        assert_eq!(error.code, "session_runtime_conflict");
        assert!(fixture.supervisor.retired().is_empty());
        assert!(recorded(&fixture.root, "s-354"));
        let runtime = runtime_of(&fixture.registry, "s-354").await;
        assert_eq!(runtime.state, RuntimeState::Conflict);
    }

    #[tokio::test]
    async fn removing_an_incompatible_session_retires_its_generation_first() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let runtime_root = fixture.root.join("runtime/workers");
        persist_record(&fixture.root, "s-355", Some("runtime-s-355"));
        let fake = spawn_incompatible_worker(&runtime_root, "s-355");
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        assert_eq!(
            runtime_of(&fixture.registry, "s-355").await.state,
            RuntimeState::Incompatible
        );

        let removed = fixture
            .registry
            .remove(&SessionId("s-355".to_owned()))
            .await
            .expect("remove the incompatible session");

        assert!(removed.removed);
        assert_eq!(
            fixture.supervisor.retired(),
            vec![service_id("s-355", TEST_GENERATION)]
        );
        assert!(!recorded(&fixture.root, "s-355"));
        fake.abort();
    }

    #[tokio::test]
    async fn ambiguous_generation_whose_job_ends_becomes_a_proven_crash() {
        let fixture = fixture_retrying(Arc::new(RetryInspector::default()));
        let marked = Marked::spawn(&fixture.root, "runtime-s-320");
        persist_record(&fixture.root, "s-320", Some("runtime-s-320"));
        write_live_journal(
            &fixture.root,
            "s-320",
            dead_worker_with_realistic_start(),
            Some("runtime-s-320"),
        );
        let id = service_id("s-320", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Running, None));

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        let runtime = runtime_of(&fixture.registry, "s-320").await;
        assert_eq!(runtime.state, RuntimeState::Conflict);
        assert_eq!(runtime.loss_reason.as_deref(), Some(SUPERVISION_AMBIGUOUS));
        assert!(marked.alive(), "nothing is swept while ambiguous");

        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Failed, None));
        let runtime = wait_state(&fixture.registry, "s-320", RuntimeState::Lost).await;
        assert_eq!(runtime.loss_reason.as_deref(), Some(RUNTIME_LOST));
        marked.wait_gone().await;
        assert_eq!(fixture.supervisor.retired(), vec![id]);
    }

    /// Counts the supervisor inspections of `id` so far.
    fn inspections(supervisor: &ScriptedSupervisor, id: &ServiceId) -> usize {
        supervisor
            .calls()
            .iter()
            .filter(|call| matches!(call, Call::Inspect(inspected) if inspected == id))
            .count()
    }

    /// Waits until `id` was inspected more than `seen` times.
    async fn wait_inspected_after(supervisor: &ScriptedSupervisor, id: &ServiceId, seen: usize) {
        let deadline = tokio::time::Instant::now() + HANG_GUARD;
        while inspections(supervisor, id) <= seen {
            assert!(
                tokio::time::Instant::now() < deadline,
                "{id} was never inspected again"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn panicking_retry_pass_keeps_its_session_pending_and_the_loop_serving() {
        let fixture = fixture_retrying(Arc::new(RetryInspector::default()));
        for session_id in ["s-321", "s-322"] {
            persist_record(&fixture.root, session_id, None);
            write_live_journal(&fixture.root, session_id, dead_worker(), None);
            fixture.supervisor.script_job(
                service_id(session_id, TEST_GENERATION),
                JobScript::Unavailable,
            );
        }
        fixture.supervisor.fail_discovery();
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        for session_id in ["s-321", "s-322"] {
            let runtime = runtime_of(&fixture.registry, session_id).await;
            assert_eq!(runtime.state, RuntimeState::Reconnecting);
            assert_eq!(
                runtime.loss_reason.as_deref(),
                Some(SUPERVISION_UNAVAILABLE)
            );
        }

        let broken = service_id("s-321", TEST_GENERATION);
        let healthy = service_id("s-322", TEST_GENERATION);
        let seen = inspections(&fixture.supervisor, &broken);
        fixture
            .supervisor
            .script_job(broken.clone(), JobScript::Panic);
        fixture
            .supervisor
            .script_job(healthy.clone(), present(ServiceState::Failed, None));

        let runtime = wait_state(&fixture.registry, "s-322", RuntimeState::Lost).await;
        assert_eq!(runtime.loss_reason.as_deref(), Some(RUNTIME_LOST));
        wait_inspected_after(&fixture.supervisor, &broken, seen).await;
        let panicked = inspections(&fixture.supervisor, &broken);
        wait_inspected_after(&fixture.supervisor, &broken, panicked).await;
        let runtime = runtime_of(&fixture.registry, "s-321").await;
        assert_eq!(runtime.state, RuntimeState::Reconnecting);
        assert_eq!(
            runtime.loss_reason.as_deref(),
            Some(SUPERVISION_UNAVAILABLE)
        );

        fixture
            .supervisor
            .script_job(broken.clone(), present(ServiceState::Failed, None));
        let runtime = wait_state(&fixture.registry, "s-321", RuntimeState::Lost).await;
        assert_eq!(runtime.loss_reason.as_deref(), Some(RUNTIME_LOST));
        assert_eq!(fixture.supervisor.retired(), vec![healthy, broken]);
    }

    #[tokio::test]
    async fn panicking_abandoned_create_settlement_is_handed_to_the_retry() {
        const INITIALIZE: Duration = Duration::from_secs(30);

        let fixture = fixture_with_retrying(Arc::new(RetryInspector::default()), Some(INITIALIZE));
        persist_preparing_record(&fixture.root, "s-323");
        let id = service_id("s-323", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Running, None));
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        let runtime = runtime_of(&fixture.registry, "s-323").await;
        assert_eq!(runtime.state, RuntimeState::Conflict);
        assert_eq!(runtime.loss_reason.as_deref(), Some(SUPERVISION_AMBIGUOUS));

        let seen = inspections(&fixture.supervisor, &id);
        fixture.supervisor.script_job(id.clone(), JobScript::Panic);
        wait_inspected_after(&fixture.supervisor, &id, seen).await;
        let panicked = inspections(&fixture.supervisor, &id);
        wait_inspected_after(&fixture.supervisor, &id, panicked).await;
        let runtime = runtime_of(&fixture.registry, "s-323").await;
        assert_eq!(runtime.state, RuntimeState::Conflict);
        assert_eq!(runtime.loss_reason.as_deref(), Some(SUPERVISION_AMBIGUOUS));
        assert!(fixture.supervisor.retired().is_empty(), "nothing is killed");

        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Failed, None));
        wait_removed(&fixture, "s-323").await;
        assert_eq!(fixture.supervisor.retired(), vec![id]);
        assert!(Store::new(fixture.root.join("data/metadata.jsonl"))
            .load_sessions()
            .expect("load store")
            .is_empty());
    }

    /// Sets the mode of `path`; a group- or world-accessible worker root
    /// fails the private-root check, so its scan or enumeration fails.
    fn set_mode(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .expect("change worker root mode");
    }

    /// Mode that makes a private worker root fail validation.
    const SHARED_ROOT_MODE: u32 = 0o750;
    /// Mode of a valid private worker root.
    const PRIVATE_ROOT_MODE: u32 = 0o700;

    #[tokio::test]
    async fn failed_journal_scan_is_ambiguous_until_a_scan_succeeds() {
        let fixture = fixture_retrying(Arc::new(RetryInspector::default()));
        let marked = Marked::spawn(&fixture.root, "runtime-s-330");
        persist_record(&fixture.root, "s-330", Some("runtime-s-330"));
        write_live_journal(
            &fixture.root,
            "s-330",
            dead_worker_with_realistic_start(),
            Some("runtime-s-330"),
        );
        let id = service_id("s-330", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Failed, None));
        let state_root = fixture.root.join("state/workers");
        set_mode(&state_root, SHARED_ROOT_MODE);

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-330").await;
        assert_eq!(runtime.state, RuntimeState::Conflict);
        assert_eq!(runtime.loss_reason.as_deref(), Some(SUPERVISION_AMBIGUOUS));
        assert!(
            fixture.supervisor.retired().is_empty(),
            "nothing is retired"
        );
        assert!(marked.alive(), "nothing is swept");

        set_mode(&state_root, PRIVATE_ROOT_MODE);
        let runtime = wait_state(&fixture.registry, "s-330", RuntimeState::Lost).await;
        assert_eq!(runtime.loss_reason.as_deref(), Some(RUNTIME_LOST));
        marked.wait_gone().await;
        assert_eq!(fixture.supervisor.retired(), vec![id]);
    }

    #[tokio::test]
    async fn failed_runtime_root_enumeration_is_ambiguous_until_it_succeeds() {
        let fixture = fixture_retrying(Arc::new(RetryInspector::default()));
        let marked = Marked::spawn(&fixture.root, "runtime-s-331");
        persist_record(&fixture.root, "s-331", Some("runtime-s-331"));
        write_live_journal(
            &fixture.root,
            "s-331",
            dead_worker_with_realistic_start(),
            Some("runtime-s-331"),
        );
        let id = service_id("s-331", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Failed, None));
        let runtime_root = fixture.root.join("runtime/workers");
        set_mode(&runtime_root, SHARED_ROOT_MODE);

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-331").await;
        assert_eq!(runtime.state, RuntimeState::Conflict);
        assert_eq!(runtime.loss_reason.as_deref(), Some(SUPERVISION_AMBIGUOUS));
        assert!(
            fixture.supervisor.retired().is_empty(),
            "nothing is retired"
        );
        assert!(marked.alive(), "nothing is swept");

        set_mode(&runtime_root, PRIVATE_ROOT_MODE);
        let runtime = wait_state(&fixture.registry, "s-331", RuntimeState::Lost).await;
        assert_eq!(runtime.loss_reason.as_deref(), Some(RUNTIME_LOST));
        marked.wait_gone().await;
        assert_eq!(fixture.supervisor.retired(), vec![id]);
    }

    #[tokio::test]
    async fn abandoned_create_is_not_settled_while_its_journals_cannot_be_scanned() {
        const INITIALIZE: Duration = Duration::from_millis(500);

        let fixture = fixture_with_retrying(Arc::new(RetryInspector::default()), Some(INITIALIZE));
        persist_preparing_record(&fixture.root, "s-332");
        let id = service_id("s-332", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Running, None));
        let state_root = fixture.root.join("state/workers");
        set_mode(&state_root, SHARED_ROOT_MODE);

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        tokio::time::sleep(INITIALIZE * 3).await;

        let runtime = runtime_of(&fixture.registry, "s-332").await;
        assert_eq!(runtime.state, RuntimeState::Conflict);
        assert_eq!(runtime.loss_reason.as_deref(), Some(SUPERVISION_AMBIGUOUS));
        assert!(
            fixture.supervisor.retired().is_empty(),
            "a create whose journals are unknown is never settled"
        );

        set_mode(&state_root, PRIVATE_ROOT_MODE);
        wait_removed(&fixture, "s-332").await;
        assert_eq!(fixture.supervisor.retired(), vec![id]);
    }

    #[test]
    fn unreadable_session_journal_directory_is_a_conflict() {
        let root = temp_root();
        let state_root = root.join("workers");
        let session_dir = state_root.join("s-333");
        std::fs::create_dir_all(&session_dir).expect("create journal directory");
        set_mode(&state_root, PRIVATE_ROOT_MODE);
        set_mode(&session_dir, SHARED_ROOT_MODE);

        let journals = super::super::scan_worker_journals(&state_root).expect("scan journals");

        let scan = journals.get("s-333").expect("the session is reported");
        assert!(scan.conflict);
        assert!(scan.evidence.is_empty());
    }

    #[tokio::test]
    async fn loaded_job_without_a_process_is_decided_by_its_journaled_worker() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let marked = Marked::spawn(&fixture.root, "runtime-s-334");
        persist_record(&fixture.root, "s-334", Some("runtime-s-334"));
        write_live_journal(
            &fixture.root,
            "s-334",
            dead_worker_with_realistic_start(),
            Some("runtime-s-334"),
        );
        persist_record(&fixture.root, "s-335", None);
        write_live_journal(&fixture.root, "s-335", own_identity(), None);
        persist_record(&fixture.root, "s-336", None);
        let crashed = service_id("s-334", TEST_GENERATION);
        for session_id in ["s-334", "s-335", "s-336"] {
            fixture.supervisor.script_job(
                service_id(session_id, TEST_GENERATION),
                present(ServiceState::Unknown, None),
            );
        }

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-334").await;
        assert_eq!(runtime.state, RuntimeState::Lost);
        assert_eq!(runtime.loss_reason.as_deref(), Some(RUNTIME_LOST));
        marked.wait_gone().await;
        for session_id in ["s-335", "s-336"] {
            let runtime = runtime_of(&fixture.registry, session_id).await;
            assert_eq!(runtime.state, RuntimeState::Conflict, "{session_id}");
            assert_eq!(
                runtime.loss_reason.as_deref(),
                Some(SUPERVISION_AMBIGUOUS),
                "{session_id}"
            );
        }
        assert_eq!(fixture.supervisor.retired(), vec![crashed]);
    }

    /// The initialization deadline is the behavior under test, so the clock
    /// is paused: only `advance` moves it, however slow the fsyncs of
    /// reconciliation are.
    #[tokio::test(start_paused = true)]
    async fn stale_job_without_a_process_is_retired_by_its_journal_or_its_deadline() {
        const CURRENT_GENERATION: &str = "zzzz3333";
        const INITIALIZE: Duration = Duration::from_millis(500);

        let fixture = fixture_with(Arc::new(RetryInspector::default()), Some(INITIALIZE));
        write_live_journal(&fixture.root, "s-337", dead_worker(), None);
        write_live_journal(&fixture.root, "s-339", own_identity(), None);
        let current = |session_id| service_id(session_id, CURRENT_GENERATION);
        for session_id in ["s-337", "s-338", "s-339"] {
            let mut record = identity_record();
            record.session_id = session_id.to_owned();
            record.info.id = SessionId(session_id.to_owned());
            record.recovery.as_mut().expect("recovery").session_id = session_id.to_owned();
            bind_test_generation(&mut record);
            record.runtime.generation = Some(CURRENT_GENERATION.to_owned());
            record.runtime.service_id = Some(current(session_id).to_string());
            Store::new(fixture.root.join("data/metadata.jsonl"))
                .record_session(&record)
                .expect("persist a record past the stale generation");
            fixture
                .supervisor
                .script_job(current(session_id), present(ServiceState::Failed, None));
        }
        let proven = service_id("s-337", TEST_GENERATION);
        let unjournaled = service_id("s-338", TEST_GENERATION);
        let running = service_id("s-339", TEST_GENERATION);
        for id in [&proven, &unjournaled, &running] {
            fixture
                .supervisor
                .script_job(id.clone(), present(ServiceState::Unknown, None));
        }
        let orphaned = |inventory: &crate::session::RuntimeInventorySnapshot, id: &ServiceId| {
            inventory.entries.iter().any(|entry| {
                entry.runtime_slot == id.as_str()
                    && entry.status == RuntimeInventoryStatus::Orphaned
                    && entry.reason.as_deref() == Some(STALE_GENERATION)
            })
        };

        let started = tokio::time::Instant::now();
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let retired = fixture.supervisor.retired();
        assert!(retired.contains(&proven), "{retired:?}");
        assert!(
            started.elapsed() < INITIALIZE,
            "the initialization deadline has not passed on the paused clock"
        );
        assert!(
            !retired.contains(&unjournaled),
            "an unjournaled stale job is kept until its initialization deadline"
        );
        let inventory = fixture.registry.runtime_inventory().await;
        assert!(orphaned(&inventory, &unjournaled), "{inventory:?}");
        assert!(orphaned(&inventory, &running), "{inventory:?}");

        tokio::time::advance(INITIALIZE).await;
        let deadline = tokio::time::Instant::now() + HANG_GUARD;
        while !fixture.supervisor.retired().contains(&unjournaled) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the unjournaled stale job was never re-checked"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            started.elapsed() >= INITIALIZE,
            "retired only after its initialization deadline"
        );
        tokio::time::sleep(INITIALIZE).await;
        let inventory = fixture.registry.runtime_inventory().await;
        assert!(
            !orphaned(&inventory, &unjournaled),
            "the retired job left the inventory: {inventory:?}"
        );
        assert!(orphaned(&inventory, &running), "{inventory:?}");
        assert!(
            !fixture.supervisor.retired().contains(&running),
            "a stale job whose journaled worker runs is never retired"
        );
    }

    /// Each re-check fires one initialization deadline after the previous
    /// one, so the clock is paused: the orphan observed between two
    /// re-checks cannot be settled by a slow host.
    #[tokio::test(start_paused = true)]
    async fn failed_stale_job_retirement_keeps_the_orphan_and_retries() {
        const CURRENT_GENERATION: &str = "zzzz4444";
        const INITIALIZE: Duration = Duration::from_millis(500);

        let fixture = fixture_with(Arc::new(RetryInspector::default()), Some(INITIALIZE));
        let current = |session_id| service_id(session_id, CURRENT_GENERATION);
        for session_id in ["s-341", "s-342"] {
            let mut record = identity_record();
            record.session_id = session_id.to_owned();
            record.info.id = SessionId(session_id.to_owned());
            record.recovery.as_mut().expect("recovery").session_id = session_id.to_owned();
            bind_test_generation(&mut record);
            record.runtime.generation = Some(CURRENT_GENERATION.to_owned());
            record.runtime.service_id = Some(current(session_id).to_string());
            Store::new(fixture.root.join("data/metadata.jsonl"))
                .record_session(&record)
                .expect("persist a record past the stale generation");
        }
        // s-341's stale job is proven ended, so reconciliation retires it
        // immediately; s-342's is unproven and settles at its deadline.
        let ended = service_id("s-341", TEST_GENERATION);
        write_live_journal(&fixture.root, "s-341", dead_worker(), None);
        fixture
            .supervisor
            .script_job(ended.clone(), present(ServiceState::Failed, None));
        let unproven = service_id("s-342", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(unproven.clone(), present(ServiceState::Unknown, None));
        // One transient supervisor failure per retirement.
        fixture.supervisor.script_retire_unavailable(ended.clone());
        fixture
            .supervisor
            .script_retire_unavailable(unproven.clone());
        let orphaned = |inventory: &crate::session::RuntimeInventorySnapshot, id: &ServiceId| {
            inventory.entries.iter().any(|entry| {
                entry.runtime_slot == id.as_str()
                    && entry.status == RuntimeInventoryStatus::Orphaned
                    && entry.reason.as_deref() == Some(STALE_GENERATION)
            })
        };
        let retire_count = |fixture: &Fixture, id: &ServiceId| {
            fixture
                .supervisor
                .retired()
                .into_iter()
                .filter(|retired| retired == id)
                .count()
        };

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let inventory = fixture.registry.runtime_inventory().await;
        assert!(orphaned(&inventory, &ended), "{inventory:?}");
        assert!(orphaned(&inventory, &unproven), "{inventory:?}");
        assert_eq!(
            retire_count(&fixture, &ended),
            1,
            "{:?}",
            fixture.supervisor.retired()
        );

        // The ended job's re-check retires it and drops its orphan.
        let deadline = tokio::time::Instant::now() + HANG_GUARD;
        while orphaned(&fixture.registry.runtime_inventory().await, &ended) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the ended stale job's orphan was never settled"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(retire_count(&fixture, &ended), 2);

        // The unproven job's first re-check also fails to retire: its
        // orphan entry must stay, and a further re-check must follow.
        let deadline = tokio::time::Instant::now() + HANG_GUARD;
        while retire_count(&fixture, &unproven) < 1 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the unproven stale job was never re-checked"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let inventory = fixture.registry.runtime_inventory().await;
        assert!(
            orphaned(&inventory, &unproven),
            "a failed retirement keeps the orphan: {inventory:?}"
        );
        let deadline = tokio::time::Instant::now() + HANG_GUARD;
        while orphaned(&fixture.registry.runtime_inventory().await, &unproven) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the unproven stale job was never retried after its failed retirement"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(retire_count(&fixture, &unproven), 2);
    }

    #[tokio::test]
    async fn ended_stale_job_is_kept_while_its_worker_is_not_proven_gone() {
        const INITIALIZE: Duration = Duration::from_millis(300);

        let fixture = fixture_with(Arc::new(RetryInspector::default()), Some(INITIALIZE));
        // s-392's stopped job journaled a worker that still runs (this
        // test process); s-393's failed job sits next to an unreadable
        // journal that could be its worker's.
        write_live_journal(&fixture.root, "s-392", own_identity(), None);
        let unreadable_dir = fixture.root.join("state/workers/s-393");
        std::fs::create_dir_all(&unreadable_dir).expect("create journal directory");
        std::fs::set_permissions(&unreadable_dir, std::fs::Permissions::from_mode(0o700))
            .expect("private journal directory");
        let unreadable_journal = unreadable_dir.join("worker-s-393.json");
        std::fs::write(&unreadable_journal, b"not json").expect("write unreadable journal");
        std::fs::set_permissions(&unreadable_journal, std::fs::Permissions::from_mode(0o600))
            .expect("private unreadable journal");
        let running = service_id("s-392", TEST_GENERATION);
        let unreadable = service_id("s-393", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(running.clone(), present(ServiceState::Stopped, None));
        fixture
            .supervisor
            .script_job(unreadable.clone(), present(ServiceState::Failed, None));
        let orphaned = |inventory: &crate::session::RuntimeInventorySnapshot, id: &ServiceId| {
            inventory.entries.iter().any(|entry| {
                entry.runtime_slot == id.as_str()
                    && entry.status == RuntimeInventoryStatus::Orphaned
                    && entry.reason.as_deref() == Some(STALE_GENERATION)
            })
        };

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let inventory = fixture.registry.runtime_inventory().await;
        assert!(orphaned(&inventory, &running), "{inventory:?}");
        assert!(orphaned(&inventory, &unreadable), "{inventory:?}");
        assert!(
            fixture.supervisor.retired().is_empty(),
            "an ended job is never retired while its worker may run"
        );

        // The unreadable journal's re-check after the initialization
        // deadline still proves nothing, so nothing is retired then either.
        tokio::time::sleep(INITIALIZE * 3).await;
        let inventory = fixture.registry.runtime_inventory().await;
        assert!(orphaned(&inventory, &running), "{inventory:?}");
        assert!(orphaned(&inventory, &unreadable), "{inventory:?}");
        assert!(
            fixture.supervisor.retired().is_empty(),
            "{:?}",
            fixture.supervisor.retired()
        );
    }

    /// A backend that discovers exactly one job, finds it absent on
    /// inspection, and retires it.
    #[derive(Debug)]
    struct OneStaleJob(ServiceId);

    impl Supervisor for OneStaleJob {
        fn start<'a>(
            &'a self,
            _id: &'a ServiceId,
            _definition: &'a JobDefinition,
        ) -> Operation<'a, ()> {
            Box::pin(async { Ok(()) })
        }

        fn discover(&self) -> Operation<'_, Vec<ServiceObservation>> {
            Box::pin(async move {
                Ok(vec![ServiceObservation {
                    id: self.0.clone(),
                    state: ServiceState::Unknown,
                    process: None,
                    definition: None,
                }])
            })
        }

        fn inspect<'a>(&'a self, id: &'a ServiceId) -> Operation<'a, ServiceObservation> {
            Box::pin(async move { Err(SupervisorError::NotFound(id.clone())) })
        }

        fn retire<'a>(&'a self, _id: &'a ServiceId) -> Operation<'a, ()> {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn uninspectable_stale_job_stays_orphaned_and_is_retired_by_a_re_check() {
        const INITIALIZE: Duration = Duration::from_millis(300);

        let stale = service_id("s-343", TEST_GENERATION);
        let supervisor = ScriptedSupervisor::over(OneStaleJob(stale.clone()));
        // The startup inspection and the first re-check fail; the second
        // re-check finds the job gone.
        supervisor.script_inspects([
            InspectStep::Unavailable,
            InspectStep::Unavailable,
            InspectStep::NotFound,
        ]);
        let fixture = fixture_over(
            Arc::new(RetryInspector::default()),
            Some(INITIALIZE),
            supervisor,
        );
        let orphaned = |inventory: &crate::session::RuntimeInventorySnapshot| {
            inventory.entries.iter().any(|entry| {
                entry.runtime_slot == stale.as_str()
                    && entry.status == RuntimeInventoryStatus::Orphaned
                    && entry.reason.as_deref() == Some(STALE_GENERATION)
            })
        };

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let inventory = fixture.registry.runtime_inventory().await;
        assert!(
            orphaned(&inventory),
            "an uninspectable stale job stays inventoried: {inventory:?}"
        );
        assert!(fixture.supervisor.retired().is_empty());

        let deadline = tokio::time::Instant::now() + HANG_GUARD;
        while !fixture.supervisor.retired().contains(&stale) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the uninspectable stale job was never re-checked to its end"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(
            inspections(&fixture.supervisor, &stale),
            3,
            "retired only once an inspection proved it ended"
        );
        assert_eq!(fixture.supervisor.retired(), vec![stale.clone()]);
        let deadline = tokio::time::Instant::now() + HANG_GUARD;
        while orphaned(&fixture.registry.runtime_inventory().await) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the retired job never left the inventory"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Binds `slot`'s worker socket, accepts every connection, and never
    /// answers, standing in for a worker that hangs mid-negotiation.
    fn spawn_silent_worker(runtime_root: &Path, slot: &str) -> tokio::task::JoinHandle<()> {
        let directory = runtime_root.join(slot);
        std::fs::create_dir_all(&directory).expect("create silent runtime directory");
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))
            .expect("private runtime directory");
        let socket = directory.join(pohunek_paths::WORKER_SOCKET_NAME);
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind silent endpoint");
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))
            .expect("private silent socket");
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        })
    }

    #[tokio::test]
    async fn unresponsive_worker_socket_is_unknown_evidence_within_the_connect_deadline() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let runtime_root = fixture.root.join("runtime/workers");
        let record = persist_record(&fixture.root, "s-361", Some("runtime-s-361"));
        let id = service_id("s-361", TEST_GENERATION);
        fixture
            .supervisor
            .script_job(id.clone(), present(ServiceState::Running, None));
        let silent = spawn_silent_worker(&runtime_root, "s-361");

        tokio::time::timeout(HANG_GUARD, Box::pin(fixture.registry.reconcile_workers()))
            .await
            .expect("startup reconciliation is bounded by the connect deadline")
            .expect("reconcile");
        let runtime = runtime_of(&fixture.registry, "s-361").await;
        assert_eq!(runtime.state, RuntimeState::Conflict);
        assert_eq!(runtime.loss_reason.as_deref(), Some(SUPERVISION_AMBIGUOUS));

        // The supervision retry runs both passes with the lock held.
        let session = SessionId("s-361".to_owned());
        let guard = fixture.registry.lock_lifecycle(&session).await;
        let pending = tokio::time::timeout(
            HANG_GUARD,
            fixture.registry.reconcile_single_session(record.clone()),
        )
        .await
        .expect("a retry pass is bounded by the connect deadline");
        assert!(pending, "unknown socket evidence keeps the session pending");
        let settled = tokio::time::timeout(
            HANG_GUARD,
            fixture.registry.retry_terminal_retirement(&record),
        )
        .await
        .expect("a retirement retry is bounded by the connect deadline");
        assert!(
            !settled,
            "unknown socket evidence keeps the retirement pending"
        );
        drop(guard);

        let runtime = runtime_of(&fixture.registry, "s-361").await;
        assert_eq!(runtime.state, RuntimeState::Conflict);
        assert_eq!(runtime.loss_reason.as_deref(), Some(SUPERVISION_AMBIGUOUS));
        assert!(
            fixture.supervisor.retired().is_empty(),
            "nothing is retired on unknown evidence"
        );
        silent.abort();
    }

    #[tokio::test]
    async fn reconciliation_waits_for_the_session_lifecycle_lock() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        persist_record(&fixture.root, "s-314", None);
        let guard = fixture
            .registry
            .lock_lifecycle(&SessionId("s-314".to_owned()))
            .await;
        let registry = fixture.registry.clone();
        let reconciling = tokio::spawn(async move { Box::pin(registry.reconcile_workers()).await });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !reconciling.is_finished(),
            "reconciliation ignored the lock"
        );
        drop(guard);
        reconciling
            .await
            .expect("reconciliation task")
            .expect("reconcile");
        assert_eq!(
            runtime_of(&fixture.registry, "s-314").await.state,
            RuntimeState::Lost
        );
    }

    /// Asserts that `session` logged exactly one WARN, and that it names
    /// the session, its worker and `reason`.
    fn assert_one_classification_warn(
        logs: &crate::runtime::lifecycle::tests::LogCapture,
        session: &str,
        reason: &str,
    ) {
        let warns = warn_lines(logs, session);
        assert_eq!(
            warns.len(),
            1,
            "{session}: exactly one WARN per classification: {warns:#?}"
        );
        let worker = format!("worker_id=worker-{session} ");
        assert!(
            warns[0].contains(&worker) && warns[0].contains(&format!("reason={reason}")),
            "{session}: the WARN names its worker and reason {reason}: {}",
            warns[0]
        );
    }

    #[tokio::test]
    async fn every_startup_classification_logs_one_warn_with_session_worker_and_reason() {
        let logs = crate::runtime::lifecycle::tests::LogCapture::default();
        let _subscriber = logs.install();
        let cases = [
            ("s-5221", RuntimeState::Conflict, SUPERVISION_AMBIGUOUS),
            ("s-5222", RuntimeState::Lost, RUNTIME_LOST),
            (
                "s-5223",
                RuntimeState::Reconnecting,
                SUPERVISION_UNAVAILABLE,
            ),
            ("s-5224", RuntimeState::Conflict, IDENTITY_MISMATCH),
        ];
        for (session, state, reason) in cases {
            let fixture = fixture(Arc::new(RetryInspector::default()));
            let instance = format!("runtime-{session}");
            persist_record(&fixture.root, session, Some(&instance));
            let id = service_id(session, TEST_GENERATION);
            match session {
                "s-5221" => {
                    write_live_journal(&fixture.root, session, dead_worker(), Some(&instance));
                    fixture
                        .supervisor
                        .script_job(id, present(ServiceState::Running, None));
                }
                "s-5222" => {
                    write_live_journal(
                        &fixture.root,
                        session,
                        dead_worker_with_realistic_start(),
                        Some(&instance),
                    );
                    fixture
                        .supervisor
                        .script_job(id, present(ServiceState::Failed, None));
                }
                "s-5223" => {
                    write_live_journal(&fixture.root, session, dead_worker(), Some(&instance));
                    fixture.supervisor.script_job(id, JobScript::Unavailable);
                }
                _ => {
                    write_worker_journal(
                        &fixture.root,
                        session,
                        "worker-another",
                        TEST_GENERATION,
                        dead_worker(),
                        Some(&instance),
                    );
                }
            }

            Box::pin(fixture.registry.reconcile_workers())
                .await
                .expect("reconcile");

            let runtime = runtime_of(&fixture.registry, session).await;
            assert_eq!(runtime.state, state, "{session}");
            assert_eq!(runtime.loss_reason.as_deref(), Some(reason), "{session}");
            assert_one_classification_warn(&logs, session, reason);
        }
    }

    /// A worker that answers but cannot be adopted leaves its session
    /// `conflict`; the session is watched and becomes `lost` once the
    /// worker is gone and its job has ended.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_conflicted_worker_that_dies_becomes_lost_without_a_restart() {
        use super::previous_release::{
            spawn_launch_worker, write_previous_store, Previous, STORED_REFERENCE,
        };

        let logs = crate::runtime::lifecycle::tests::LogCapture::default();
        let _subscriber = logs.install();
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let session = "s-5225";
        let worker_id = "worker-s-5225";
        let runtime_root = fixture.root.join("runtime/workers");
        let worker = spawn_launch_worker(
            &fixture.root,
            &runtime_root,
            session,
            worker_id,
            "native-contradicts-the-stored-one",
        )
        .await;
        let previous = Previous {
            generation: "v0.33.1-damaged",
            fixture: super::V0_33_1_DAMAGED_STORE,
            agent: "claude",
            profiles: &[],
        };
        write_previous_store(
            &fixture.root,
            &previous,
            session,
            worker_id,
            worker.worker_instance_id.as_str(),
            worker.child_pid,
        );
        let job = service_id(session, TEST_GENERATION);
        fixture
            .supervisor
            .script_job(job.clone(), present(ServiceState::Running, None));
        drop(worker.controller);

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        let runtime = runtime_of(&fixture.registry, session).await;
        assert_eq!(runtime.state, RuntimeState::Conflict);
        assert_eq!(
            runtime.loss_reason.as_deref(),
            Some("launch_identity_reference_mismatch")
        );
        let conflict_warns = |logs: &crate::runtime::lifecycle::tests::LogCapture| {
            super::warn_lines(logs, session)
                .into_iter()
                .filter(|line| line.contains("reason=launch_identity_reference_mismatch"))
                .count()
        };
        assert_eq!(conflict_warns(&logs), 1, "{}", logs.text());

        // The worker answers and the evidence is unchanged: the watch
        // keeps the conflict without announcing it again.
        let mut events = fixture.registry.subscribe();
        assert!(
            !fixture
                .registry
                .retry_supervised_session(&SessionId(session.to_owned()))
                .await,
            "a conflicted session whose worker answers stays watched"
        );
        assert!(events.try_recv().is_err(), "nothing is announced again");
        assert_eq!(conflict_warns(&logs), 1, "{}", logs.text());

        // The worker crashes: nothing answers on its socket any more, its
        // journal names a process that no longer runs, and its job has
        // ended. The loss sweep then takes down the PTY tree the stand-in
        // worker leaves behind.
        worker.server_task.finish().await;
        let journal = Journal::new(
            fixture
                .root
                .join("state/workers")
                .join(session)
                .join(format!("{worker_id}.json")),
        );
        let mut record = journal.load().expect("load the worker journal");
        let (pid, start) = dead_worker_with_realistic_start();
        record.worker_pid = pid;
        record.worker_start_identity = start.to_string();
        journal.write(&record).expect("rewrite the worker journal");
        fixture
            .supervisor
            .script_job(job, present(ServiceState::Failed, None));

        let runtime = wait_state(&fixture.registry, session, RuntimeState::Lost).await;
        assert_eq!(runtime.loss_reason.as_deref(), Some(RUNTIME_LOST));
        // The conflicting worker's reference never replaces the stored one.
        let session_info = fixture
            .registry
            .inspect(&SessionId(session.to_owned()))
            .await
            .expect("the lost session stays listed");
        assert_eq!(
            session_info.native_session_id.as_deref(),
            Some(STORED_REFERENCE)
        );
        assert_eq!(
            durable_record(&fixture.root, session)
                .recovery
                .and_then(|binding| binding.native_session_id)
                .as_deref(),
            Some(STORED_REFERENCE)
        );
    }

    /// The durable record of `session_id`.
    fn durable_record(root: &Path, session_id: &str) -> SessionRecord {
        Store::new(root.join("data/metadata.jsonl"))
            .load_sessions()
            .expect("load store")
            .into_iter()
            .find(|record| record.session_id == session_id)
            .expect("the session is recorded")
    }

    /// Process identity of `pid` as the host reports it.
    fn host_identity(pid: u32) -> crate::procwatch::ProcessIdentity {
        HostInspector::new()
            .identity(pid)
            .expect("inspect the stand-in worker")
            .expect("the stand-in worker runs")
    }

    /// A session left `conflict` over a worker that is alive and
    /// journal-proven: the stand-in worker process is the recorded
    /// worker's, the supervisor shows its job with that process, and
    /// retiring the job ends it.
    struct ConflictedSession {
        worker: Marked,
        job: ServiceId,
        id: SessionId,
    }

    async fn conflicted_session(fixture: &Fixture, session: &str) -> ConflictedSession {
        conflicted_session_with(fixture, session, true).await
    }

    /// A [`conflicted_session`] whose job the supervisor shows only when
    /// `supervised`.
    async fn conflicted_session_with(
        fixture: &Fixture,
        session: &str,
        supervised: bool,
    ) -> ConflictedSession {
        conflicted_session_recording(fixture, session, supervised, None).await
    }

    /// A [`conflicted_session_with`] whose record names the runtime
    /// `recorded` instead of the journaled one.
    async fn conflicted_session_recording(
        fixture: &Fixture,
        session: &str,
        supervised: bool,
        recorded: Option<&str>,
    ) -> ConflictedSession {
        let instance = format!("runtime-{session}");
        let worker = Marked::spawn(&fixture.root, &instance);
        let identity = host_identity(worker.0);
        let record = persist_record(&fixture.root, session, Some(recorded.unwrap_or(&instance)));
        write_live_journal(
            &fixture.root,
            session,
            (identity.pid, identity.start_identity.get()),
            Some(&instance),
        );
        let job = service_id(session, TEST_GENERATION);
        if supervised {
            fixture.supervisor.script_job(
                job.clone(),
                JobScript::Present {
                    state: ServiceState::Running,
                    process: Some(identity),
                    definition: None,
                },
            );
            fixture.supervisor.script_retire_ends(job.clone(), worker.0);
        }
        assert!(
            fixture
                .registry
                .insert_unavailable_record(
                    record,
                    RuntimeState::Conflict,
                    "launch_identity_reference_mismatch",
                )
                .await
        );
        ConflictedSession {
            worker,
            job,
            id: SessionId(session.to_owned()),
        }
    }

    /// What the store holds of the session's stop intent and runtime.
    fn stop_intent_of(root: &Path, session: &str) -> (DesiredState, bool, RuntimeState) {
        let record = durable_record(root, session);
        (
            record.desired_state,
            record.transaction.is_some(),
            record.runtime.state,
        )
    }

    #[tokio::test]
    async fn stop_of_a_conflicted_runtime_stops_its_job_by_the_recorded_identity() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let conflicted = conflicted_session(&fixture, "s-5226").await;
        assert_eq!(
            runtime_of(&fixture.registry, "s-5226").await.state,
            RuntimeState::Conflict
        );

        let stopped = fixture
            .registry
            .stop(&conflicted.id)
            .await
            .expect("a journal-proven conflicted runtime is stopped");

        assert!(stopped.stopped);
        let session = fixture
            .registry
            .inspect(&conflicted.id)
            .await
            .expect("the session stays listed");
        assert_eq!(session.state, protocol::SessionState::Stopped);
        assert_eq!(
            session.runtime.expect("runtime").state,
            RuntimeState::Terminal
        );
        assert_eq!(fixture.supervisor.retired(), vec![conflicted.job.clone()]);
        conflicted.worker.wait_gone().await;
        let durable = durable_record(&fixture.root, "s-5226");
        assert_eq!(durable.desired_state, DesiredState::Stopped);
        assert_eq!(durable.info.state, protocol::SessionState::Stopped);
        assert_eq!(durable.runtime.state, RuntimeState::Terminal);
        assert!(
            durable.transaction.is_none(),
            "the stop transaction is committed: {:?}",
            durable.transaction
        );
        assert!(
            !fixture
                .registry
                .stop(&conflicted.id)
                .await
                .expect("a second stop is idempotent")
                .stopped
        );
        let removed = fixture
            .registry
            .remove(&conflicted.id)
            .await
            .expect("a stopped session is removable");
        assert!(removed.removed);
    }

    #[tokio::test]
    async fn a_failed_stop_of_a_conflicted_runtime_leaves_no_durable_intent() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let conflicted = conflicted_session(&fixture, "s-5227").await;
        let before = stop_intent_of(&fixture.root, "s-5227");
        assert_eq!(
            before,
            (DesiredState::Running, false, RuntimeState::Conflict)
        );
        fixture
            .supervisor
            .script_retire_unavailable(conflicted.job.clone());

        let error = fixture
            .registry
            .stop(&conflicted.id)
            .await
            .expect_err("the supervisor cannot retire the job");

        assert_eq!(error.code, SUPERVISION_UNAVAILABLE, "{error:?}");
        assert_eq!(
            stop_intent_of(&fixture.root, "s-5227"),
            before,
            "the failed stop leaves the record as it was"
        );
        let session = fixture
            .registry
            .inspect(&conflicted.id)
            .await
            .expect("the session stays listed");
        assert_eq!(session.state, protocol::SessionState::Running);
        assert_eq!(
            session.runtime.expect("runtime").state,
            RuntimeState::Conflict
        );
        assert!(conflicted.worker.alive(), "nothing was stopped");

        // The rollback leaves the session stoppable: the next stop retires.
        fixture
            .registry
            .stop(&conflicted.id)
            .await
            .expect("the retried stop succeeds");
        conflicted.worker.wait_gone().await;
    }

    /// A [`conflicted_session`] whose stop was interrupted after its job
    /// was retired: the durable record holds the stop intent, the job is
    /// gone, and the worker is dead.
    async fn interrupted_stop(fixture: &Fixture, session: &str) -> ConflictedSession {
        let conflicted = conflicted_session(fixture, session).await;
        let mut record = durable_record(&fixture.root, session);
        record.desired_state = DesiredState::Stopped;
        record.transaction = Some(crate::store::SessionTransaction {
            id: format!("stop-{session}"),
            kind: crate::store::TransactionKind::Stop,
            phase: "requested".to_owned(),
            previous_worker_id: None,
            previous_worker_instance_id: None,
            daemon_instance_id: None,
        });
        Store::new(fixture.root.join("data/metadata.jsonl"))
            .record_session(&record)
            .expect("persist the stop intent");
        fixture
            .supervisor
            .retire(&conflicted.job)
            .await
            .expect("retire the job of the interrupted stop");
        conflicted.worker.wait_gone().await;
        conflicted
    }

    /// Asserts the session ended as a committed stop, in memory and durably.
    async fn assert_stopped(fixture: &Fixture, session: &str) {
        let id = SessionId(session.to_owned());
        let listed = fixture
            .registry
            .inspect(&id)
            .await
            .expect("the session stays listed");
        assert_eq!(listed.state, protocol::SessionState::Stopped);
        assert_eq!(
            listed.runtime.expect("runtime").state,
            RuntimeState::Terminal
        );
        let durable = durable_record(&fixture.root, session);
        assert_eq!(durable.desired_state, DesiredState::Stopped);
        assert_eq!(durable.info.state, protocol::SessionState::Stopped);
        assert_eq!(durable.runtime.state, RuntimeState::Terminal);
        assert!(
            durable.transaction.is_none(),
            "the stop transaction is committed: {:?}",
            durable.transaction
        );
    }

    /// The job retirement of a stop kills the worker without a terminal
    /// journal, so a completed stop must survive reconciliation.
    #[tokio::test]
    async fn a_completed_stop_of_a_conflicted_runtime_survives_a_restart() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let conflicted = conflicted_session(&fixture, "s-5230").await;
        fixture
            .registry
            .stop(&conflicted.id)
            .await
            .expect("the conflicted runtime is stopped");
        conflicted.worker.wait_gone().await;
        assert_stopped(&fixture, "s-5230").await;

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile after the restart");

        assert_stopped(&fixture, "s-5230").await;
        assert!(
            !fixture
                .registry
                .stop(&conflicted.id)
                .await
                .expect("a second stop is idempotent")
                .stopped
        );
    }

    #[tokio::test]
    async fn an_interrupted_stop_of_a_conflicted_runtime_is_finished_after_a_restart() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let conflicted = interrupted_stop(&fixture, "s-5231").await;

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile after the restart");

        assert_stopped(&fixture, "s-5231").await;
        assert!(
            !fixture
                .registry
                .stop(&conflicted.id)
                .await
                .expect("a further stop is idempotent")
                .stopped
        );
    }

    /// A stop interrupted after its job was retired keeps the conversation
    /// its dead worker journaled: the startup replay reads that journal.
    #[tokio::test]
    async fn a_stop_replayed_at_startup_keeps_the_switch_the_dead_worker_journaled() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let session = "s-5241";
        interrupted_stop(&fixture, session).await;
        let mut record = durable_record(&fixture.root, session);
        let instance = record
            .runtime
            .worker_instance_id
            .clone()
            .expect("the record names its worker instance");
        record.info.native_session_id = Some("assigned-ref".to_owned());
        let binding = record.recovery.as_mut().expect("recovery binding");
        binding.native_session_id = Some("assigned-ref".to_owned());
        binding.native_reference_provenance = crate::agent::NativeReferenceProvenance::Assigned;
        binding.native_launch = Some(
            crate::agent::NativeSessionLaunch::from_templates(
                crate::agent::SessionRefKind::Id,
                &["--session", "{reference}"],
            )
            .expect("resume template")
            .with_assigned(crate::agent::AssignedReference::new(
                crate::agent::NativeArgs::from_template(&["--session-id", "{reference}"])
                    .expect("launch template"),
                crate::agent::ReferenceExistence::Unchecked,
            ))
            .expect("an id spec accepts an assignment"),
        );
        Store::new(fixture.root.join("data/metadata.jsonl"))
            .record_session(&record)
            .expect("persist the assigned record");
        let existing: serde_json::Value = serde_json::from_slice(
            &std::fs::read(
                fixture
                    .root
                    .join("state/workers")
                    .join(session)
                    .join(format!("worker-{session}.json")),
            )
            .expect("read the worker journal"),
        )
        .expect("decode the worker journal");
        let worker = (
            u32::try_from(existing["worker_pid"].as_u64().expect("worker pid")).expect("pid fits"),
            existing["worker_start_identity"]
                .as_str()
                .expect("worker start identity")
                .parse::<u64>()
                .expect("start identity number"),
        );
        let provider = crate::session::agent_kind_label(&record.info.agent_base).to_owned();
        let process = pohunek_session_worker::ChildIdentity {
            pid: 50,
            process_group: 50,
            start_identity: "500".to_owned(),
        };
        write_journal_record(
            &fixture.root,
            session,
            &format!("worker-{session}"),
            TEST_GENERATION,
            worker,
            Some(&instance),
            |journal| {
                journal.child = Some(process.clone());
                journal.launch_identity = Some(pohunek_session_worker::LaunchIdentity {
                    provider: provider.clone(),
                    process: process.clone(),
                    reference_kind: "id".to_owned(),
                    native_reference: "assigned-ref".to_owned(),
                });
                journal.native_reference_claim =
                    Some(pohunek_session_worker::NativeReferenceClaim {
                        provider: provider.clone(),
                        process,
                        sequence: 7,
                        reference_kind: "id".to_owned(),
                        native_reference: "switched-before-the-stop".to_owned(),
                    });
            },
        );
        // The restart starts from an empty registry.
        fixture.registry.inner.sessions.lock().await.clear();

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile after the restart");

        assert_stopped(&fixture, session).await;
        let durable = durable_record(&fixture.root, session);
        assert_eq!(
            durable.info.native_session_id.as_deref(),
            Some("switched-before-the-stop")
        );
    }

    /// A stop interrupted after its job was retired keeps the conversation
    /// a previous-release worker journaled: it keeps a switch only as its
    /// leased active identity claim, with no separate native reference,
    /// so the startup replay reads that claim.
    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "the legacy restart scenario constructs and verifies durable worker evidence"
    )]
    async fn a_stop_replayed_at_startup_keeps_the_switch_the_legacy_worker_journaled() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let session = "s-5242";
        interrupted_stop(&fixture, session).await;
        let mut record = durable_record(&fixture.root, session);
        let instance = record
            .runtime
            .worker_instance_id
            .clone()
            .expect("the record names its worker instance");
        super::pin_official_codex(&mut record);
        record.info.native_session_id = Some("assigned-ref".to_owned());
        let binding = record.recovery.as_mut().expect("recovery binding");
        binding.native_session_id = Some("assigned-ref".to_owned());
        binding.native_reference_provenance = crate::agent::NativeReferenceProvenance::Assigned;
        binding.native_launch = Some(
            crate::agent::NativeSessionLaunch::from_templates(
                crate::agent::SessionRefKind::Id,
                &["--session", "{reference}"],
            )
            .expect("resume template")
            .with_assigned(crate::agent::AssignedReference::new(
                crate::agent::NativeArgs::from_template(&["--session-id", "{reference}"])
                    .expect("launch template"),
                crate::agent::ReferenceExistence::Unchecked,
            ))
            .expect("an id spec accepts an assignment"),
        );
        Store::new(fixture.root.join("data/metadata.jsonl"))
            .record_session(&record)
            .expect("persist the assigned record");
        let existing: serde_json::Value = serde_json::from_slice(
            &std::fs::read(
                fixture
                    .root
                    .join("state/workers")
                    .join(session)
                    .join(format!("worker-{session}.json")),
            )
            .expect("read the worker journal"),
        )
        .expect("decode the worker journal");
        let worker = (
            u32::try_from(existing["worker_pid"].as_u64().expect("worker pid")).expect("pid fits"),
            existing["worker_start_identity"]
                .as_str()
                .expect("worker start identity")
                .parse::<u64>()
                .expect("start identity number"),
        );
        let provider = crate::session::agent_kind_label(&record.info.agent_base).to_owned();
        let process = pohunek_session_worker::ChildIdentity {
            pid: 50,
            process_group: 50,
            start_identity: "500".to_owned(),
        };
        let expires_at = (OffsetDateTime::now_utc() + std::time::Duration::from_secs(30))
            .format(&Rfc3339)
            .expect("format identity expiry");
        write_journal_record(
            &fixture.root,
            session,
            &format!("worker-{session}"),
            TEST_GENERATION,
            worker,
            Some(&instance),
            |journal| {
                journal.child = Some(process.clone());
                journal.launch_identity = Some(pohunek_session_worker::LaunchIdentity {
                    provider: provider.clone(),
                    process: process.clone(),
                    reference_kind: "id".to_owned(),
                    native_reference: "assigned-ref".to_owned(),
                });
                // A v0.33.1 worker journals a conversation switch only as
                // the active identity claim, never as a separate native
                // reference, so the durable claim is the switch.
                journal.active_identity = Some(pohunek_session_worker::ActiveIdentity {
                    provider,
                    process,
                    sequence: 7,
                    expires_at,
                    reference_kind: Some("id".to_owned()),
                    native_reference: Some("switched-before-the-stop".to_owned()),
                    agent: None,
                    origin: None,
                    reported_session: None,
                });
            },
        );
        // The restart starts from an empty registry.
        fixture.registry.inner.sessions.lock().await.clear();

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile after the restart");

        assert_stopped(&fixture, session).await;
        let durable = durable_record(&fixture.root, session);
        assert_eq!(
            durable.info.native_session_id.as_deref(),
            Some("switched-before-the-stop")
        );
        assert_eq!(
            durable
                .recovery
                .as_ref()
                .and_then(|binding| binding.native_session_id.as_deref()),
            Some("switched-before-the-stop")
        );
    }

    /// A store write that fails while a settled stop is committed keeps
    /// the session pending: its stop intent and conflicted runtime stay
    /// unresolved until a retry commits them.
    #[tokio::test]
    async fn a_failed_commit_of_a_settled_stop_keeps_the_retry_pending() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let conflicted = interrupted_stop(&fixture, "s-5234").await;
        fixture
            .registry
            .inner
            .store
            .as_ref()
            .expect("registry store")
            .fail_next_write_before_rename();

        assert!(
            !fixture
                .registry
                .retry_supervised_session(&conflicted.id)
                .await,
            "an uncommitted stop keeps the session pending"
        );
        assert_eq!(
            runtime_of(&fixture.registry, "s-5234").await.state,
            RuntimeState::Conflict
        );
        let durable = durable_record(&fixture.root, "s-5234");
        assert_eq!(durable.desired_state, DesiredState::Stopped);
        assert!(durable.transaction.is_some(), "the stop intent is kept");

        assert!(
            fixture
                .registry
                .retry_supervised_session(&conflicted.id)
                .await,
            "the next pass commits the stop"
        );
        assert_stopped(&fixture, "s-5234").await;
    }

    /// At startup a failed commit leaves the session listed and pending,
    /// never absent from the registry.
    #[tokio::test]
    async fn a_failed_startup_commit_of_a_settled_stop_lists_the_session_as_pending() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let conflicted = interrupted_stop(&fixture, "s-5235").await;
        // The restart starts from an empty registry.
        fixture.registry.inner.sessions.lock().await.clear();
        fixture
            .registry
            .inner
            .store
            .as_ref()
            .expect("registry store")
            .fail_next_write_before_rename();

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile after the restart");

        let runtime = runtime_of(&fixture.registry, "s-5235").await;
        assert_eq!(runtime.state, RuntimeState::Reconnecting);
        assert_eq!(
            runtime.loss_reason.as_deref(),
            Some(SUPERVISION_UNAVAILABLE)
        );
        assert!(
            durable_record(&fixture.root, "s-5235")
                .transaction
                .is_some(),
            "the stop intent is kept"
        );
        assert!(
            fixture
                .registry
                .retry_supervised_session(&conflicted.id)
                .await,
            "the retry commits the stop"
        );
        assert_stopped(&fixture, "s-5235").await;
    }

    /// A sweep that cannot confirm its processes after the job was
    /// retired keeps the stop intent and its retry, never rolls back.
    #[tokio::test]
    async fn a_sweep_failure_after_the_job_was_retired_keeps_the_stop_intent() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let conflicted = conflicted_session(&fixture, "s-5236").await;
        // A worker child of the session without a worker-instance marker
        // cannot be attributed, so the sweep leaves it unconfirmed.
        let unmarked = Marked::spawn_with(
            &fixture.root,
            &[
                ("POHUNEK_SESSION_ID", "s-5236"),
                ("POHUNEK_WORKER_ID", "worker-s-5236"),
            ],
        );

        let error = fixture
            .registry
            .stop(&conflicted.id)
            .await
            .expect_err("the sweep cannot confirm the marked process");

        assert_eq!(error.code, SUPERVISION_AMBIGUOUS, "{error:?}");
        conflicted.worker.wait_gone().await;
        let durable = durable_record(&fixture.root, "s-5236");
        assert_eq!(durable.desired_state, DesiredState::Stopped);
        assert!(durable.transaction.is_some(), "the stop intent is kept");

        assert!(
            !fixture
                .registry
                .retry_supervised_session(&conflicted.id)
                .await,
            "the cleanup is retried while it is unconfirmed"
        );
        assert_eq!(
            durable_record(&fixture.root, "s-5236").info.state,
            protocol::SessionState::Running,
            "the stop is not committed"
        );

        drop(unmarked);
        assert!(
            fixture
                .registry
                .retry_supervised_session(&conflicted.id)
                .await,
            "the confirmed cleanup finishes the stop"
        );
        assert_stopped(&fixture, "s-5236").await;
    }

    /// A record naming a runtime the journal does not is refused before
    /// anything is written, and the runtime it names is never swept.
    #[tokio::test]
    async fn a_stop_never_sweeps_a_runtime_the_journal_does_not_name() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let victim = Marked::spawn(&fixture.root, "runtime-s-5260-other-session");
        let conflicted = conflicted_session_recording(
            &fixture,
            "s-5260",
            true,
            Some("runtime-s-5260-other-session"),
        )
        .await;
        let before = stop_intent_of(&fixture.root, "s-5260");

        let error = fixture
            .registry
            .stop(&conflicted.id)
            .await
            .expect_err("the recorded runtime is not the journaled one");

        assert_eq!(error.code, IDENTITY_MISMATCH, "{error:?}");
        assert_eq!(stop_intent_of(&fixture.root, "s-5260"), before);
        assert!(fixture.supervisor.retired().is_empty());
        assert!(conflicted.worker.alive(), "nothing was stopped");
        assert!(victim.alive(), "the other runtime's process is untouched");
    }

    /// A retirement that stopped the worker before it failed is a partial
    /// stop: the intent is kept and the retry finishes it.
    #[tokio::test]
    async fn a_retirement_that_stops_the_worker_and_then_fails_keeps_the_stop_intent() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let conflicted = conflicted_session(&fixture, "s-5261").await;
        fixture
            .supervisor
            .script_retire_ends_then_fails(conflicted.job.clone(), conflicted.worker.0);

        let error = fixture
            .registry
            .stop(&conflicted.id)
            .await
            .expect_err("the supervisor reports the retirement as failed");

        assert_eq!(error.code, SUPERVISION_UNAVAILABLE, "{error:?}");
        conflicted.worker.wait_gone().await;
        let durable = durable_record(&fixture.root, "s-5261");
        assert_eq!(durable.desired_state, DesiredState::Stopped);
        assert!(durable.transaction.is_some(), "the stop intent is kept");

        assert!(
            fixture
                .registry
                .retry_supervised_session(&conflicted.id)
                .await,
            "the retry finishes the stop"
        );
        assert_stopped(&fixture, "s-5261").await;
    }

    /// Quarantines `session` over a resume binding that contradicts its
    /// record, both in the registry and in the store.
    async fn quarantine_over_resume_binding(fixture: &Fixture, session: &str) {
        let record = durable_record(&fixture.root, session);
        let mut binding = record.recovery.clone().expect("the record has a binding");
        binding.agent = "another-agent".to_owned();
        Store::new(fixture.root.join("data/metadata.jsonl"))
            .record_resume(&binding)
            .expect("persist the contradicting binding");
        assert!(
            fixture
                .registry
                .insert_unavailable_record(
                    record,
                    RuntimeState::Conflict,
                    "resume_binding_agent_mismatch",
                )
                .await
        );
    }

    #[tokio::test]
    async fn the_retry_finishes_an_interrupted_stop_over_a_resume_binding_conflict() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let conflicted = interrupted_stop(&fixture, "s-5262").await;
        quarantine_over_resume_binding(&fixture, "s-5262").await;

        assert!(
            fixture
                .registry
                .retry_supervised_session(&conflicted.id)
                .await,
            "the retry finishes the stop"
        );

        assert_stopped(&fixture, "s-5262").await;
    }

    #[tokio::test]
    async fn a_restart_finishes_an_interrupted_stop_over_a_resume_binding_conflict() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let _conflicted = interrupted_stop(&fixture, "s-5263").await;
        quarantine_over_resume_binding(&fixture, "s-5263").await;
        fixture.registry.inner.sessions.lock().await.clear();

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile after the restart");

        assert_stopped(&fixture, "s-5263").await;
    }

    /// A worker that exits with a terminal journal after its job was
    /// retired still leaves a stop pending until the cleanup is confirmed.
    #[tokio::test]
    async fn a_pending_stop_with_a_terminal_journal_waits_for_confirmed_cleanup() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        // A worker child of the session without a worker-instance marker
        // cannot be attributed, so the sweep leaves it unconfirmed.
        let unmarked = Marked::spawn_with(
            &fixture.root,
            &[
                ("POHUNEK_SESSION_ID", "s-5270"),
                ("POHUNEK_WORKER_ID", "worker-s-5270"),
            ],
        );
        persist_stop_intent(&fixture.root, "s-5270", Some("runtime-s-5270"));
        write_terminal_journal(&fixture.root, "s-5270", "runtime-s-5270");

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, "s-5270").await;
        assert_eq!(runtime.state, RuntimeState::Conflict);
        assert_eq!(runtime.loss_reason.as_deref(), Some(SUPERVISION_AMBIGUOUS));
        assert!(unmarked.alive(), "an ambiguous process is never signalled");
        let durable = durable_record(&fixture.root, "s-5270");
        assert!(durable.transaction.is_some(), "the stop intent is kept");
        assert_ne!(durable.info.state, protocol::SessionState::Stopped);

        drop(unmarked);
        assert!(
            fixture
                .registry
                .retry_supervised_session(&SessionId("s-5270".to_owned()))
                .await,
            "the confirmed cleanup finishes the stop"
        );
        assert_stopped(&fixture, "s-5270").await;
    }

    /// A quarantine whose classification could not be written is judged
    /// again by the retry, which never adopts over the contradiction.
    #[tokio::test]
    async fn a_resume_binding_quarantine_that_could_not_be_written_survives_the_retry() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let runtime_root = fixture.root.join("runtime/workers");
        let (controller, instance, _child, server_task) =
            spawn_initialized_worker(&fixture.root, &runtime_root, "s-5271", "worker-s-5271").await;
        let record = persist_record(&fixture.root, "s-5271", Some(instance.as_str()));
        drop(controller);
        let mut binding = record.recovery.clone().expect("the record has a binding");
        binding.agent = "another-agent".to_owned();
        Store::new(fixture.root.join("data/metadata.jsonl"))
            .record_resume(&binding)
            .expect("persist the contradicting binding");
        fixture
            .registry
            .inner
            .store
            .as_ref()
            .expect("registry store")
            .fail_next_write_before_rename();

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        assert_eq!(
            runtime_of(&fixture.registry, "s-5271").await.state,
            RuntimeState::Reconnecting
        );

        assert!(
            fixture
                .registry
                .retry_supervised_session(&SessionId("s-5271".to_owned()))
                .await,
            "the quarantine is not retried"
        );

        let runtime = runtime_of(&fixture.registry, "s-5271").await;
        assert_eq!(runtime.state, RuntimeState::Conflict);
        assert_eq!(
            runtime.loss_reason.as_deref(),
            Some("resume_binding_agent_mismatch")
        );
        server_task.abort();
    }

    /// A conflict that became adoptable stays pending when the live record
    /// cannot be written, and a later pass adopts it.
    #[tokio::test]
    async fn a_failed_adoption_write_keeps_the_conflict_pending_for_a_later_retry() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let runtime_root = fixture.root.join("runtime/workers");
        let session = "s-5272";
        let (controller, instance, _child, server_task) =
            spawn_initialized_worker(&fixture.root, &runtime_root, session, "worker-s-5272").await;
        let record = persist_record(&fixture.root, session, Some(instance.as_str()));
        drop(controller);
        fixture.supervisor.script_job(
            service_id(session, TEST_GENERATION),
            present(ServiceState::Running, None),
        );
        assert!(
            fixture
                .registry
                .insert_unavailable_record(
                    record,
                    RuntimeState::Conflict,
                    "launch_identity_reference_mismatch",
                )
                .await
        );
        let id = SessionId(session.to_owned());
        fixture
            .registry
            .inner
            .store
            .as_ref()
            .expect("registry store")
            .fail_next_write_before_rename();

        assert!(
            !fixture.registry.retry_supervised_session(&id).await,
            "an unwritten adoption keeps the session pending"
        );
        assert_eq!(
            runtime_of(&fixture.registry, session).await.state,
            RuntimeState::Conflict
        );

        assert!(fixture.registry.retry_supervised_session(&id).await);
        assert_eq!(
            runtime_of(&fixture.registry, session).await.state,
            RuntimeState::Live
        );
        fixture
            .registry
            .stop(&id)
            .await
            .expect("stop adopted worker");
        server_task.abort();
    }

    /// At startup a failed adoption write lists the session and leaves it
    /// pending, and the retry adopts it.
    #[tokio::test]
    async fn a_failed_startup_adoption_write_lists_the_session_for_the_retry() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let runtime_root = fixture.root.join("runtime/workers");
        let session = "s-5273";
        let (controller, instance, _child, server_task) =
            spawn_initialized_worker(&fixture.root, &runtime_root, session, "worker-s-5273").await;
        persist_record(&fixture.root, session, Some(instance.as_str()));
        drop(controller);
        fixture
            .registry
            .inner
            .store
            .as_ref()
            .expect("registry store")
            .fail_next_write_before_rename();

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");
        assert_eq!(
            runtime_of(&fixture.registry, session).await.state,
            RuntimeState::Reconnecting
        );

        let id = SessionId(session.to_owned());
        assert!(fixture.registry.retry_supervised_session(&id).await);
        assert_eq!(
            runtime_of(&fixture.registry, session).await.state,
            RuntimeState::Live
        );
        fixture
            .registry
            .stop(&id)
            .await
            .expect("stop adopted worker");
        server_task.abort();
    }

    /// A session that newly joins the pending set is re-checked after the
    /// initial delay, however far the backoff of the others has grown.
    #[tokio::test(start_paused = true)]
    async fn a_session_scheduled_later_is_rechecked_after_the_initial_delay() {
        // Pins the production delay: this scenario checks the schedule itself.
        let fixture = fixture_over_retrying(
            Arc::new(RetryInspector::default()),
            None,
            ScriptedSupervisor::scripted(),
            crate::session::supervision::SUPERVISION_RETRY_INITIAL,
        );
        let record = persist_record(&fixture.root, "s-5280", None);
        assert!(
            fixture
                .registry
                .insert_unavailable_record(
                    record,
                    RuntimeState::Conflict,
                    "launch_identity_reference_mismatch",
                )
                .await
        );
        // The record cannot be read, so no pass settles the session.
        let store_path = fixture.root.join("data/metadata.jsonl");
        std::fs::remove_file(&store_path).expect("remove the store file");
        std::fs::create_dir(&store_path).expect("a directory cannot be read as the store");
        let (barrier, mut finished) = tokio::sync::mpsc::unbounded_channel();
        fixture
            .registry
            .inner
            .supervision_retries
            .state
            .lock()
            .expect("supervision retry state is never poisoned")
            .pass_finished = Some(barrier);
        let first = SessionId("s-5280".to_owned());
        let started = tokio::time::Instant::now();
        fixture.registry.schedule_supervision_retry(&first);

        // The delay doubles from the initial value with every pass.
        let mut expected = crate::session::supervision::SUPERVISION_RETRY_INITIAL;
        let mut elapsed = Duration::ZERO;
        for _ in 0..6 {
            let (id, resume) = finished.recv().await.expect("a pass runs");
            assert_eq!(id, first);
            elapsed += expected;
            assert_eq!(started.elapsed(), elapsed);
            expected *= 2;
            resume.send(()).expect("the loop waits at the barrier");
        }

        let second = SessionId("s-5281".to_owned());
        let scheduled = tokio::time::Instant::now();
        fixture.registry.schedule_supervision_retry(&second);
        loop {
            let (id, resume) = finished.recv().await.expect("a pass runs");
            resume.send(()).expect("the loop waits at the barrier");
            if id == second {
                break;
            }
        }
        assert_eq!(
            scheduled.elapsed(),
            crate::session::supervision::SUPERVISION_RETRY_INITIAL,
            "the new session is re-checked after the initial delay"
        );
    }

    /// A classification that could not be written logs its one WARN when
    /// its placeholder is listed, is persisted by a retry pass, and is not
    /// logged again.
    #[tokio::test]
    async fn an_unpersisted_classification_logs_once_and_is_persisted_by_the_retry() {
        let logs = crate::runtime::lifecycle::tests::LogCapture::default();
        let _subscriber = logs.install();
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let session = "s-5290";
        persist_record(&fixture.root, session, None);
        write_live_journal(&fixture.root, session, dead_worker(), None);
        fixture
            .supervisor
            .script_job(service_id(session, TEST_GENERATION), JobScript::Unavailable);
        fixture.supervisor.fail_discovery();
        fixture
            .registry
            .inner
            .store
            .as_ref()
            .expect("registry store")
            .fail_next_write_before_rename();

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile");

        let runtime = runtime_of(&fixture.registry, session).await;
        assert_eq!(runtime.state, RuntimeState::Reconnecting);
        let classified = |logs: &crate::runtime::lifecycle::tests::LogCapture| {
            super::warn_lines(logs, session)
                .into_iter()
                .filter(|line| line.contains("session runtime is"))
                .count()
        };
        assert_eq!(classified(&logs), 1, "{}", logs.text());
        assert_ne!(
            durable_record(&fixture.root, session).runtime.state,
            RuntimeState::Reconnecting,
            "the classification is not persisted yet"
        );

        assert!(
            !fixture
                .registry
                .retry_supervised_session(&SessionId(session.to_owned()))
                .await,
            "the supervisor is still unavailable"
        );

        assert_eq!(
            durable_record(&fixture.root, session).runtime.state,
            RuntimeState::Reconnecting,
            "the retry persisted the classification"
        );
        assert_eq!(classified(&logs), 1, "{}", logs.text());
    }

    /// Lists `session`, whose stop is interrupted, as a placeholder after
    /// a failed startup write.
    async fn placeholder_listed_session(fixture: &Fixture, session: &str) -> SessionId {
        let conflicted = interrupted_stop(fixture, session).await;
        fixture.registry.inner.sessions.lock().await.clear();
        fixture
            .registry
            .inner
            .store
            .as_ref()
            .expect("registry store")
            .fail_next_write_before_rename();
        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile after the restart");
        assert!(fixture.registry.classification_unpersisted(session));
        conflicted.id
    }

    /// A placeholder flag lives exactly as long as the placeholder entry.
    #[tokio::test]
    async fn a_placeholder_flag_ends_with_its_entry() {
        let first = fixture(Arc::new(RetryInspector::default()));
        let installed = placeholder_listed_session(&first, "s-5300").await;
        assert!(
            first.registry.retry_supervised_session(&installed).await,
            "the retry commits the stop"
        );
        assert!(
            !first.registry.classification_unpersisted("s-5300"),
            "a real install clears the flag"
        );

        let second = fixture(Arc::new(RetryInspector::default()));
        let removed = placeholder_listed_session(&second, "s-5301").await;
        second
            .registry
            .remove(&removed)
            .await
            .expect("the placeholder-listed session is removed");
        assert!(
            !second.registry.classification_unpersisted("s-5301"),
            "a removal leaves no flag"
        );
    }

    /// A stop whose marked processes cannot be proven gone is not finished.
    #[tokio::test]
    async fn an_interrupted_stop_with_unconfirmed_cleanup_stays_pending() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        // A worker child of the session without a worker-instance marker
        // cannot be attributed, so the sweep leaves it unconfirmed.
        let unmarked = Marked::spawn_with(
            &fixture.root,
            &[
                ("POHUNEK_SESSION_ID", "s-5233"),
                ("POHUNEK_WORKER_ID", "worker-s-5233"),
            ],
        );
        let conflicted = interrupted_stop(&fixture, "s-5233").await;

        Box::pin(fixture.registry.reconcile_workers())
            .await
            .expect("reconcile after the restart");

        let runtime = runtime_of(&fixture.registry, "s-5233").await;
        assert_eq!(runtime.state, RuntimeState::Conflict);
        assert_eq!(runtime.loss_reason.as_deref(), Some(SUPERVISION_AMBIGUOUS));
        assert!(unmarked.alive(), "an ambiguous process is never signalled");
        assert_eq!(
            durable_record(&fixture.root, "s-5233").info.state,
            protocol::SessionState::Running,
            "the stop is not committed"
        );
        assert_eq!(conflicted.id.0, "s-5233");
    }

    #[tokio::test]
    async fn a_stop_that_cannot_prove_the_recorded_runtime_refuses_and_writes_nothing() {
        let fixture = fixture(Arc::new(RetryInspector::default()));

        // The job under the service id is another executable's.
        let foreign = conflicted_session(&fixture, "s-5228").await;
        fixture.supervisor.script_job(
            foreign.job.clone(),
            JobScript::Present {
                state: ServiceState::Running,
                process: None,
                definition: Some(DefinitionFacts {
                    executable: PathBuf::from("/opt/other/pohunek-sessiond"),
                    arguments: Vec::new(),
                }),
            },
        );
        // The journal of the generation names another worker.
        let other_worker = conflicted_session(&fixture, "s-5229").await;
        write_worker_journal(
            &fixture.root,
            "s-5229",
            "worker-another",
            TEST_GENERATION,
            (
                other_worker.worker.0,
                host_identity(other_worker.worker.0).start_identity.get(),
            ),
            Some("runtime-s-5229"),
        );
        std::fs::remove_file(fixture.root.join("state/workers/s-5229/worker-s-5229.json"))
            .expect("remove the recorded worker's journal");

        // No job holds the worker process, which still runs.
        let unsupervised = conflicted_session_with(&fixture, "s-5233", false).await;
        for (session, conflicted) in [
            ("s-5228", &foreign),
            ("s-5229", &other_worker),
            ("s-5233", &unsupervised),
        ] {
            let before = stop_intent_of(&fixture.root, session);
            let error = fixture
                .registry
                .stop(&conflicted.id)
                .await
                .expect_err("an unproven runtime is not stopped");
            let expected = if session == "s-5233" {
                SUPERVISION_AMBIGUOUS
            } else {
                IDENTITY_MISMATCH
            };
            assert_eq!(error.code, expected, "{session}: {error:?}");
            assert_eq!(stop_intent_of(&fixture.root, session), before, "{session}");
            assert!(conflicted.worker.alive(), "{session}: nothing was stopped");
        }
        assert!(
            fixture.supervisor.retired().is_empty(),
            "nothing is retired on unproven identity"
        );
    }

    /// A conflict between a record and its resume binding is decided at
    /// startup from stored data; the watch never re-adopts the runtime it
    /// quarantined, while a conflict decided from worker evidence is
    /// re-checked and adopts a worker that has become adoptable.
    #[tokio::test]
    async fn the_watch_never_re_adopts_a_resume_binding_conflict() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let runtime_root = fixture.root.join("runtime/workers");
        let cases = [
            (
                "s-5234",
                "resume_binding_shape_mismatch",
                RuntimeState::Conflict,
            ),
            (
                "s-5235",
                "launch_identity_reference_mismatch",
                RuntimeState::Live,
            ),
        ];
        for (session, reason, after_recheck) in cases {
            let (controller, instance, _child, server_task) = spawn_initialized_worker(
                &fixture.root,
                &runtime_root,
                session,
                &format!("worker-{session}"),
            )
            .await;
            let record = persist_record(&fixture.root, session, Some(instance.as_str()));
            drop(controller);
            fixture.supervisor.script_job(
                service_id(session, TEST_GENERATION),
                present(ServiceState::Running, None),
            );
            assert!(
                fixture
                    .registry
                    .insert_unavailable_record(record, RuntimeState::Conflict, reason)
                    .await
            );

            assert!(
                fixture
                    .registry
                    .retry_supervised_session(&SessionId(session.to_owned()))
                    .await,
                "{session}: the pass settles the session"
            );

            let runtime = runtime_of(&fixture.registry, session).await;
            assert_eq!(runtime.state, after_recheck, "{session}: {runtime:?}");
            if after_recheck == RuntimeState::Conflict {
                assert_eq!(runtime.loss_reason.as_deref(), Some(reason));
            } else {
                fixture
                    .registry
                    .stop(&SessionId(session.to_owned()))
                    .await
                    .expect("stop the adopted worker");
            }
            server_task.abort();
        }
    }

    /// A conflict that names no generation because a worker still answers on
    /// the session's slot is refused under the consent and keeps its record.
    #[tokio::test]
    async fn the_consent_does_not_remove_a_conflict_whose_slot_still_answers() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        let runtime_root = fixture.root.join("runtime/workers");
        let session = "s-5236";
        let (controller, instance, _child, server_task) = spawn_initialized_worker(
            &fixture.root,
            &runtime_root,
            session,
            &format!("worker-{session}"),
        )
        .await;
        let mut record = persist_record(&fixture.root, session, Some(instance.as_str()));
        record.runtime.service_id = None;
        record.runtime.generation = None;
        record.runtime.executable = None;
        drop(controller);
        assert!(
            fixture
                .registry
                .insert_unavailable_record(record, RuntimeState::Conflict, IDENTITY_MISMATCH)
                .await
        );

        let error = fixture
            .registry
            .remove_with(
                &SessionId(session.to_owned()),
                crate::session::UnconfirmedCleanup::Accept,
            )
            .await
            .expect_err("an answering worker is never removed under the consent");
        assert_eq!(error.code, IDENTITY_MISMATCH, "{error:?}");
        assert!(
            Store::new(fixture.root.join("data/metadata.jsonl"))
                .load_sessions()
                .expect("read durable sessions")
                .iter()
                .any(|record| record.session_id == session),
            "the record survives"
        );
        server_task.abort();
    }

    #[tokio::test]
    async fn a_refused_stop_of_an_unavailable_runtime_leaves_no_durable_intent() {
        let fixture = fixture(Arc::new(RetryInspector::default()));
        // A conflict whose record names no worker generation, as observed
        // in the field, and the other unavailable states.
        let cases = [
            (
                "s-5230",
                RuntimeState::Conflict,
                IDENTITY_MISMATCH,
                "session_runtime_conflict",
            ),
            (
                "s-5231",
                RuntimeState::Lost,
                RUNTIME_LOST,
                "session_runtime_lost",
            ),
            (
                "s-5232",
                RuntimeState::Reconnecting,
                SUPERVISION_UNAVAILABLE,
                "session_runtime_reconnecting",
            ),
        ];
        for (session, state, reason, code) in cases {
            let record = persist_record(&fixture.root, session, Some("runtime-unbound"));
            let mut unbound = record.clone();
            unbound.runtime.service_id = None;
            unbound.runtime.generation = None;
            unbound.runtime.executable = None;
            // A lost runtime that is not proven ended keeps its session
            // state, so a stop is still refused with the runtime's code.
            let mut events = fixture.registry.subscribe();
            let committed = if state == RuntimeState::Lost {
                fixture
                    .registry
                    .insert_lost_record(
                        unbound.clone(),
                        reason,
                        crate::session::LossProof::Unproven,
                        None,
                    )
                    .await
            } else {
                fixture
                    .registry
                    .insert_unavailable_record(unbound.clone(), state, reason)
                    .await
            };
            assert!(committed);
            if state == RuntimeState::Conflict {
                let mut announced = false;
                while let Ok(event) = events.try_recv() {
                    if event.event() == protocol::event::SESSION_RUNTIME_CONFLICT {
                        let session: SessionInfo =
                            serde_json::from_value(event.payload()["session"].clone())
                                .expect("decode the announced session");
                        let runtime = session.runtime.as_ref().expect("runtime");
                        assert_eq!(runtime.generation_recorded, Some(false));
                        assert!(!session.can_stop() && !session.can_remove());
                        announced = true;
                    }
                }
                assert!(
                    announced,
                    "{session}: the conflict is announced to subscribers"
                );
            }
            let before = stop_intent_of(&fixture.root, session);

            let error = fixture
                .registry
                .stop(&SessionId(session.to_owned()))
                .await
                .expect_err("the runtime cannot be stopped");

            assert_eq!(error.code, code, "{session}: {error:?}");
            assert_eq!(
                stop_intent_of(&fixture.root, session),
                before,
                "{session}: no `desired_state = stopped` or `requested` transaction is left"
            );
            let entry_stopping = fixture
                .registry
                .inner
                .sessions
                .lock()
                .await
                .get(&SessionId(session.to_owned()))
                .map(|entry| (entry.stopping, entry.desired_state));
            assert_eq!(
                entry_stopping,
                Some((false, DesiredState::Running)),
                "{session}"
            );
        }
    }
}

/// A running daemon classifies a crashed worker through its supervisor.
///
/// These fixtures run the real `pohunek-sessiond` under the subprocess
/// launcher, so the journal records a real worker process that the test
/// kills, and the PTY runs a hangup-ignoring marked descendant.
mod running_loss {
    use std::collections::BTreeSet;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use nix::sys::signal::{kill, Signal};
    use nix::unistd::Pid;
    use pohunek_platform::supervisor::{DefinitionFacts, ServiceId, ServiceState};
    use pohunek_test_support::wait::wait_until;
    use pohunek_test_support::worker_binary;
    use protocol::{RuntimeState, SessionId, SessionInfo};

    use super::super::super::supervision::{
        WorkerBounds, RUNTIME_LOST, RUNTIME_LOST_CLEANUP_UNCONFIRMED,
    };
    use super::temp_root;
    use crate::procwatch::readable_host::ReadableHost;
    use crate::procwatch::scoped_host::{ScopeReaper, ScopedHost};
    use crate::procwatch::{Error, HostInspector, ProcessInspector};
    use crate::runtime::lifecycle::tests::{JobScript, ScriptedSupervisor};
    use crate::runtime::lifecycle::{
        IDENTITY_MISMATCH, SUPERVISION_AMBIGUOUS, SUPERVISION_UNAVAILABLE,
    };
    use crate::runtime::{SubprocessWorkerEnvironment, SubprocessWorkerLauncher};
    use crate::session::{SessionRegistry, SessionRegistryConfig, ShellCommand};
    use crate::store::Store;

    /// Connect deadline that a proven crash must not wait for.
    const LONG_CONNECT: Duration = Duration::from_secs(120);
    /// Connect deadline of fixtures whose classification needs it.
    const SHORT_CONNECT: Duration = Duration::from_millis(300);
    /// Bound of the forwards before a worker is stopped; the forwards after
    /// it end at [`SHORT_CONNECT`].
    const FORWARD_CONNECT: Duration = Duration::from_secs(10);
    /// Sweep grace; short so the `SIGKILL` fallback stays fast.
    const SWEEP_GRACE: Duration = Duration::from_millis(300);
    use pohunek_test_support::wait::HANG_GUARD;
    struct Fixture {
        root: crate::test_support::ScopedDir,
        registry: SessionRegistry,
        launcher: SubprocessWorkerLauncher,
        supervisor: Arc<ScriptedSupervisor>,
        marker_pid_file: PathBuf,
    }

    fn fixture(connect: Duration) -> Fixture {
        fixture_over(connect, Workload::Held, |_root| {
            Arc::new(ReadableHost::new())
        })
    }

    /// A [`fixture`] whose supervision retries run on the short test delay.
    fn fixture_retrying(connect: Duration) -> Fixture {
        fixture_over_retrying(
            connect,
            Workload::Held,
            |_root| Arc::new(ReadableHost::new()),
            crate::session::TEST_SUPERVISION_RETRY_INITIAL,
        )
    }

    /// What the PTY of a fixture runs: a hangup-ignoring descendant that
    /// records its PID, and the main process that stays alive beside it.
    #[derive(Clone, Copy)]
    enum Workload {
        /// The test binary re-run as the holding image. The kernel exposes
        /// its environment on every host, so the sweep selects it by the
        /// runtime marker even where it withholds the environment of
        /// platform binaries.
        Held,
        /// A platform binary (`program` is its absolute path), for the
        /// scenarios whose subject is the sweep of processes whose
        /// environment the kernel may withhold.
        Platform(&'static str),
    }

    impl Workload {
        /// The shell script the PTY runs, recording the descendant's PID in
        /// `pid_file`.
        fn script(self, pid_file: &std::path::Path) -> String {
            let (descendant, main) = match self {
                Self::Held => {
                    let hold = pohunek_test_support::hold::shell_words();
                    (format!("exec {hold}"), format!("exec {hold}"))
                }
                Self::Platform(program) => (
                    format!("exec {program} 300"),
                    format!("while :; do {program} 1; done"),
                ),
            };
            format!(
                "trap '' HUP; (trap '' HUP; {descendant}) & echo $! > {}; {main}",
                pid_file.display()
            )
        }
    }

    /// A fixture whose registry observes the host through the inspector
    /// `host` builds for the fixture's directory.
    fn fixture_over(
        connect: Duration,
        workload: Workload,
        host: impl FnOnce(&std::path::Path) -> Arc<dyn ProcessInspector>,
    ) -> Fixture {
        fixture_over_retrying(
            connect,
            workload,
            host,
            crate::session::supervision::SUPERVISION_RETRY_INITIAL,
        )
    }

    /// A [`fixture_over`] whose supervision retries start after
    /// `supervision_retry_initial`.
    fn fixture_over_retrying(
        connect: Duration,
        workload: Workload,
        host: impl FnOnce(&std::path::Path) -> Arc<dyn ProcessInspector>,
        supervision_retry_initial: Duration,
    ) -> Fixture {
        fixture_with_agents(connect, workload, host, supervision_retry_initial, None)
    }

    /// A [`fixture_over_retrying`] whose registry also reads the agent
    /// profiles of `agents_dir`.
    fn fixture_with_agents(
        connect: Duration,
        workload: Workload,
        host: impl FnOnce(&std::path::Path) -> Arc<dyn ProcessInspector>,
        supervision_retry_initial: Duration,
        agents_dir: Option<PathBuf>,
    ) -> Fixture {
        let root = temp_root();
        let inspector = host(&root);
        let environment = SubprocessWorkerEnvironment {
            runtime_home: root.join("r"),
            state_home: root.join("s"),
            data_home: root.join("d"),
            config_home: root.join("c"),
            cache_home: root.join("k"),
            home: root.clone(),
            daemon_socket: root.join("daemon.sock"),
        };
        let mut supervision = environment
            .supervision(worker_binary())
            .with_environment_source(crate::test_support::thread_environment_source());
        supervision.sweep_grace = SWEEP_GRACE;
        let marker_pid_file = root.join("descendant.pid");
        let script = workload.script(&marker_pid_file);
        let launcher = SubprocessWorkerLauncher::new();
        let supervisor = Arc::new(ScriptedSupervisor::over(launcher.clone()));
        let official_runtimes = agents_dir.is_some();
        let config = SessionRegistryConfig {
            shell_command: ShellCommand::new("/bin/sh", ["-c".to_owned(), script]),
            store_path: Some(root.join("data/metadata.jsonl")),
            worker_runtime_root: Some(root.join("r/pohunek/workers")),
            worker_state_root: Some(root.join("s/pohunek/workers")),
            worker_connect_deadline: connect,
            supervision: Some(supervision),
            supervision_retry_initial,
            agents_dir,
            ..SessionRegistryConfig::default()
        };
        let launcher_backend = Arc::clone(&supervisor) as Arc<dyn crate::runtime::WorkerLauncher>;
        let registry = if official_runtimes {
            SessionRegistry::new_with_runtimes_and_launcher(
                config,
                crate::agent::host::fixture::official_host_over(
                    &crate::agent::host::BuiltinSource::from_host_environment(),
                ),
                launcher_backend,
                inspector,
            )
        } else {
            SessionRegistry::new_with_launcher_and_inspector(config, launcher_backend, inspector)
        };
        Fixture {
            root,
            registry,
            launcher,
            supervisor,
            marker_pid_file,
        }
    }

    impl Fixture {
        /// Creates one shell session and returns it with its job and the
        /// PID of its hangup-ignoring marked descendant.
        async fn create(&self) -> (SessionInfo, ServiceId, u32) {
            self.create_agent("shell").await
        }

        /// Creates one session of `agent`.
        async fn create_agent(&self, agent: &str) -> (SessionInfo, ServiceId, u32) {
            let created = self
                .registry
                .create(protocol::SessionNewParams {
                    client_request_id: None,
                    name: None,
                    agent: agent.to_owned(),
                    cwd: Some(self.root.clone()),
                    cols: 80,
                    rows: 24,
                    project: None,
                    repo: None,
                    branch: None,
                    base_branch: None,
                    input: None,
                    extended_input_ready_wait: None,
                    branch_source: None,
                    on_diverged: None,
                    input_ack_timeout_ms: None,
                    metadata: std::collections::BTreeMap::new(),
                    secret_env: protocol::SessionSecretEnv::default(),
                    context_package_digest: None,
                    fetch_ref: None,
                    agent_options: std::collections::BTreeMap::new(),
                    skip_repo_hooks: false,
                })
                .await
                .expect("create a supervised session");
            let service_id = Store::new(self.root.join("data/metadata.jsonl"))
                .load_sessions()
                .expect("load store")
                .into_iter()
                .find(|record| record.session_id == created.id.0)
                .and_then(|record| record.runtime.service_id)
                .expect("the record names its job");
            if agent != "shell" {
                return (
                    created,
                    ServiceId::parse(service_id).expect("service id"),
                    0,
                );
            }
            let deadline = tokio::time::Instant::now() + HANG_GUARD;
            let descendant = loop {
                if let Some(pid) = std::fs::read_to_string(&self.marker_pid_file)
                    .ok()
                    .and_then(|text| text.trim().parse().ok())
                {
                    break pid;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "PTY never started its descendant"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            };
            (
                created,
                ServiceId::parse(service_id).expect("service id"),
                descendant,
            )
        }

        async fn crash(&self, id: &SessionId) {
            assert!(
                self.launcher
                    .kill_worker(&id.0)
                    .await
                    .expect("kill the worker process"),
                "the worker was running"
            );
        }

        /// Waits until the session's runtime leaves `live`/`reconnecting`
        /// for `state`.
        async fn wait_for(&self, id: &SessionId, state: RuntimeState) -> protocol::SessionRuntime {
            let deadline = tokio::time::Instant::now() + HANG_GUARD;
            loop {
                let runtime = self
                    .registry
                    .inspect(id)
                    .await
                    .expect("session stays visible")
                    .runtime
                    .expect("runtime");
                if runtime.state == state {
                    return runtime;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "runtime never became {state:?}: {runtime:?}"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }

    fn alive(pid: u32) -> bool {
        HostInspector::new()
            .identity(pid)
            .is_ok_and(|identity| identity.is_some())
    }

    async fn wait_gone(pid: u32) {
        let deadline = tokio::time::Instant::now() + HANG_GUARD;
        while alive(pid) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "marked descendant {pid} survived"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn proven_crash_is_swept_retired_and_lost_before_the_connect_deadline() {
        let fixture = fixture(LONG_CONNECT);
        let (created, job, descendant) = fixture.create().await;
        let started = tokio::time::Instant::now();

        fixture.crash(&created.id).await;
        let runtime = fixture.wait_for(&created.id, RuntimeState::Lost).await;

        assert!(
            started.elapsed() < LONG_CONNECT,
            "a proven crash is classified without waiting for the connect deadline"
        );
        assert_eq!(runtime.loss_reason.as_deref(), Some(RUNTIME_LOST));
        wait_gone(descendant).await;
        assert_eq!(fixture.supervisor.retired(), vec![job]);
        let stored = Store::new(fixture.root.join("data/metadata.jsonl"))
            .load_sessions()
            .expect("load store")
            .into_iter()
            .find(|record| record.session_id == created.id.0)
            .expect("the logical record is kept");
        assert_eq!(stored.runtime.state, RuntimeState::Lost);
        assert_eq!(stored.runtime.reason.as_deref(), Some(RUNTIME_LOST));
    }

    #[tokio::test]
    async fn a_proven_loss_presents_a_failed_session_that_still_reports_the_lost_runtime() {
        let fixture = fixture(LONG_CONNECT);
        let (created, _job, descendant) = fixture.create().await;
        let mut sessions = fixture.registry.inner.sessions.lock().await;
        sessions
            .get_mut(&created.id)
            .expect("session entry")
            .info
            .activity = Some(protocol::AgentActivity::Working);
        drop(sessions);
        let ids = vec![created.id.clone()];
        let wait = protocol::SessionWaitTurnParams::new(
            ids,
            vec![protocol::SessionTurnEventKind::Exited],
            None,
            Some(u32::try_from(HANG_GUARD.as_millis()).expect("guard fits")),
        )
        .expect("wait params");
        let turn_wait = {
            let registry = fixture.registry.clone();
            tokio::spawn(async move { registry.wait_turn(&wait).await })
        };
        let mut events = fixture.registry.subscribe();

        fixture.crash(&created.id).await;
        let runtime = fixture.wait_for(&created.id, RuntimeState::Lost).await;

        assert_eq!(runtime.loss_reason.as_deref(), Some(RUNTIME_LOST));
        let info = fixture
            .registry
            .inspect(&created.id)
            .await
            .expect("inspect");
        assert_eq!(info.state, protocol::SessionState::Failed);
        assert_eq!(info.state_source, protocol::StateSource::Process);
        assert_eq!(info.activity, None);
        assert_eq!(info.exit_code, None);
        let listed = fixture
            .registry
            .list()
            .await
            .into_iter()
            .find(|session| session.id == created.id)
            .expect("listed");
        assert_eq!(listed.state, protocol::SessionState::Failed);
        assert_eq!(listed.activity, None);
        let stored = Store::new(fixture.root.join("data/metadata.jsonl"))
            .load_sessions()
            .expect("load store")
            .into_iter()
            .find(|record| record.session_id == created.id.0)
            .expect("the logical record is kept");
        assert_eq!(stored.info.state, protocol::SessionState::Failed);
        assert_eq!(stored.info.activity, None);

        let lost_event = loop {
            let event = tokio::time::timeout(HANG_GUARD, events.recv())
                .await
                .expect("the lost event arrives")
                .expect("event stream");
            let text = serde_json::to_string(&*event).expect("event json");
            if text.contains(crate::session::event::SESSION_RUNTIME_LOST) {
                break text;
            }
        };
        assert!(
            lost_event.contains("\"state\":\"failed\""),
            "the lost event carries the failed session: {lost_event}"
        );

        let turn = tokio::time::timeout(HANG_GUARD, turn_wait)
            .await
            .expect("wait-turn ends")
            .expect("join")
            .expect("wait-turn result");
        assert_eq!(
            turn.event.map(|event| event.kind),
            Some(protocol::SessionTurnEventKind::Exited)
        );

        let stopped = fixture.registry.stop(&created.id).await.expect("stop");
        assert!(!stopped.stopped, "an ended session has nothing to stop");
        let resize = fixture
            .registry
            .resize(&created.id, 100, 30)
            .await
            .expect_err("resize is refused");
        assert_eq!(resize.code, "session_runtime_lost");
        let input = fixture
            .registry
            .input(protocol::SessionInputParams {
                session_id: created.id.clone(),
                text: "x".to_owned(),
                wait: None,
            })
            .await
            .expect_err("input is refused");
        assert_eq!(input.code, "session_runtime_lost");
        wait_gone(descendant).await;
    }

    /// Crashes a fresh session whose failed job reports `evidence`, and
    /// returns the lost session once it is shown.
    async fn lose_with_evidence(
        fixture: &Fixture,
        evidence: crate::runtime::lifecycle::tests::EvidenceScript,
    ) -> (SessionInfo, u32) {
        let (created, job, descendant) = fixture.create().await;
        fixture.supervisor.script_exit_evidence(job, evidence);
        fixture.crash(&created.id).await;
        fixture.wait_for(&created.id, RuntimeState::Lost).await;
        let info = fixture
            .registry
            .inspect(&created.id)
            .await
            .expect("inspect");
        (info, descendant)
    }

    fn failed(
        result: &str,
        exit: Option<pohunek_platform::supervisor::JobExit>,
    ) -> crate::runtime::lifecycle::tests::EvidenceScript {
        crate::runtime::lifecycle::tests::EvidenceScript::Failed(
            pohunek_platform::supervisor::ExitEvidence::new(result.to_owned(), exit),
        )
    }

    #[tokio::test]
    async fn an_oom_killed_worker_job_reports_its_exit_on_every_surface() {
        let fixture = fixture(LONG_CONNECT);
        let mut events = fixture.registry.subscribe();
        let (info, descendant) = lose_with_evidence(&fixture, failed("oom-kill", None)).await;

        let expected = protocol::RuntimeExit {
            cause: "oom_kill".to_owned(),
            signal: None,
            code: None,
            oom_killer: None,
            memory_peak_bytes: None,
            ended_at: None,
        };
        assert_eq!(info.state, protocol::SessionState::Failed);
        assert_eq!(info.activity, None);
        let runtime = info.runtime.expect("runtime");
        assert_eq!(runtime.state, RuntimeState::Lost);
        assert_eq!(runtime.exit.as_ref(), Some(&expected));
        let listed = fixture
            .registry
            .list()
            .await
            .into_iter()
            .find(|session| session.id == info.id)
            .expect("listed");
        assert_eq!(
            listed.runtime.and_then(|runtime| runtime.exit),
            Some(expected.clone())
        );
        let stored = Store::new(fixture.root.join("data/metadata.jsonl"))
            .load_sessions()
            .expect("load store")
            .into_iter()
            .find(|record| record.session_id == info.id.0)
            .expect("the logical record is kept");
        assert_eq!(
            stored.info.runtime.and_then(|runtime| runtime.exit),
            Some(expected)
        );
        let lost_event = loop {
            let event = tokio::time::timeout(HANG_GUARD, events.recv())
                .await
                .expect("the lost event arrives")
                .expect("event stream");
            let text = serde_json::to_string(&*event).expect("event json");
            if text.contains(crate::session::event::SESSION_RUNTIME_LOST) {
                break text;
            }
        };
        assert!(
            lost_event.contains("\"exit\":{\"cause\":\"oom_kill\"}"),
            "the lost event carries the exit: {lost_event}"
        );
        wait_gone(descendant).await;
    }

    #[tokio::test]
    async fn a_worker_job_that_exited_by_code_reports_the_code() {
        let fixture = fixture(LONG_CONNECT);
        let (info, descendant) = lose_with_evidence(
            &fixture,
            failed(
                "exit-code",
                Some(pohunek_platform::supervisor::JobExit::Code(3)),
            ),
        )
        .await;

        assert_eq!(
            info.runtime.and_then(|runtime| runtime.exit),
            Some(protocol::RuntimeExit {
                cause: "exit_code".to_owned(),
                signal: None,
                code: Some(3),
                oom_killer: None,
                memory_peak_bytes: None,
                ended_at: None,
            })
        );
        wait_gone(descendant).await;
    }

    #[tokio::test]
    async fn a_worker_job_killed_by_a_signal_reports_the_signal() {
        let fixture = fixture(LONG_CONNECT);
        let (info, descendant) = lose_with_evidence(
            &fixture,
            failed(
                "signal",
                Some(pohunek_platform::supervisor::JobExit::Signal(9)),
            ),
        )
        .await;

        assert_eq!(
            info.runtime.and_then(|runtime| runtime.exit),
            Some(protocol::RuntimeExit {
                cause: "signal".to_owned(),
                signal: Some(9),
                code: None,
                oom_killer: None,
                memory_peak_bytes: None,
                ended_at: None,
            })
        );
        wait_gone(descendant).await;
    }

    #[tokio::test]
    async fn a_result_outside_the_documented_set_is_the_other_cause() {
        let fixture = fixture(LONG_CONNECT);
        let (info, descendant) =
            lose_with_evidence(&fixture, failed("start-limit-hit", None)).await;

        assert_eq!(
            info.runtime.and_then(|runtime| runtime.exit),
            Some(protocol::RuntimeExit {
                cause: "other".to_owned(),
                signal: None,
                code: None,
                oom_killer: None,
                memory_peak_bytes: None,
                ended_at: None,
            })
        );
        wait_gone(descendant).await;
    }

    #[tokio::test]
    async fn a_job_without_a_verdict_is_lost_without_an_exit() {
        let fixture = fixture(LONG_CONNECT);
        let (created, _job, descendant) = fixture.create().await;
        fixture.crash(&created.id).await;
        fixture.wait_for(&created.id, RuntimeState::Lost).await;

        let info = fixture
            .registry
            .inspect(&created.id)
            .await
            .expect("inspect");
        assert_eq!(info.state, protocol::SessionState::Failed);
        assert_eq!(info.runtime.expect("runtime").exit, None);
        wait_gone(descendant).await;
    }

    #[tokio::test]
    async fn an_unreadable_verdict_never_blocks_the_loss() {
        let fixture = fixture(LONG_CONNECT);
        let (info, descendant) = lose_with_evidence(
            &fixture,
            crate::runtime::lifecycle::tests::EvidenceScript::Unavailable,
        )
        .await;

        assert_eq!(info.state, protocol::SessionState::Failed);
        let runtime = info.runtime.expect("runtime");
        assert_eq!(runtime.state, RuntimeState::Lost);
        assert_eq!(runtime.exit, None);
        wait_gone(descendant).await;
    }

    #[tokio::test]
    async fn a_proven_loss_after_a_stop_intent_presents_a_stopped_session() {
        let fixture = fixture(LONG_CONNECT);
        let (created, job, descendant) = fixture.create().await;
        fixture
            .supervisor
            .script_exit_evidence(job, failed("oom-kill", None));
        // A stop that gave up waiting leaves its intent behind.
        let mut sessions = fixture.registry.inner.sessions.lock().await;
        sessions
            .get_mut(&created.id)
            .expect("session entry")
            .desired_state = crate::store::DesiredState::Stopped;
        drop(sessions);

        fixture.crash(&created.id).await;
        fixture.wait_for(&created.id, RuntimeState::Lost).await;

        let info = fixture
            .registry
            .inspect(&created.id)
            .await
            .expect("inspect");
        assert_eq!(info.state, protocol::SessionState::Stopped);
        assert_eq!(info.activity, None);
        assert_eq!(
            info.runtime
                .and_then(|runtime| runtime.exit)
                .map(|exit| exit.cause),
            Some("oom_kill".to_owned()),
            "a loss that settles as a stop still reports how the worker ended"
        );
        wait_gone(descendant).await;
    }

    #[tokio::test]
    async fn every_runtime_classification_logs_one_warn_with_session_worker_and_reason() {
        let logs = crate::runtime::lifecycle::tests::LogCapture::default();
        let _subscriber = logs.install();
        let fixture = fixture(LONG_CONNECT);
        let (created, _job, descendant) = fixture.create().await;
        let worker_id = created
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.worker_id.clone())
            .expect("created worker id");

        fixture.crash(&created.id).await;
        fixture.wait_for(&created.id, RuntimeState::Lost).await;

        let warns = super::warn_lines(&logs, &created.id.0);
        let reasons = ["worker_connection_lost", RUNTIME_LOST];
        assert_eq!(
            warns.len(),
            reasons.len(),
            "one WARN per classification: {warns:#?}"
        );
        for (warn, reason) in warns.iter().zip(reasons) {
            assert!(
                warn.contains(&format!("worker_id={worker_id} "))
                    && warn.contains(&format!("reason={reason}")),
                "the WARN names the worker and {reason}: {warn}"
            );
        }
        wait_gone(descendant).await;
    }

    /// A job the supervisor shows under the session's service id but that
    /// runs another executable: the crashed worker's job is not provably
    /// the recorded generation's.
    fn foreign_job() -> JobScript {
        JobScript::Present {
            state: ServiceState::Running,
            process: None,
            definition: Some(DefinitionFacts {
                executable: PathBuf::from("/opt/other/pohunek-sessiond"),
                arguments: Vec::new(),
            }),
        }
    }

    #[tokio::test]
    async fn a_conflicted_runtime_becomes_lost_when_its_job_ends_without_a_restart() {
        let logs = crate::runtime::lifecycle::tests::LogCapture::default();
        let _subscriber = logs.install();
        let fixture = fixture(SHORT_CONNECT);
        let (created, job, descendant) = fixture.create().await;
        fixture.supervisor.script_job(job.clone(), foreign_job());

        fixture.crash(&created.id).await;
        let runtime = fixture.wait_for(&created.id, RuntimeState::Conflict).await;
        assert_eq!(runtime.loss_reason.as_deref(), Some(IDENTITY_MISMATCH));
        assert!(
            fixture.supervisor.retired().is_empty(),
            "a foreign job is never retired"
        );
        assert!(alive(descendant), "nothing is swept while conflicted");

        // The watcher keeps the classification while the evidence holds:
        // no new WARN, no new event.
        let mut events = fixture.registry.subscribe();
        for _ in 0..2 {
            assert!(
                !fixture.registry.retry_supervised_session(&created.id).await,
                "an unchanged conflict stays watched"
            );
        }
        assert!(
            events.try_recv().is_err(),
            "an unchanged conflict announces nothing"
        );
        let conflict_warns = super::warn_lines(&logs, &created.id.0)
            .into_iter()
            .filter(|line| line.contains(&format!("reason={IDENTITY_MISMATCH}")))
            .count();
        assert_eq!(conflict_warns, 1, "{}", logs.text());

        fixture.supervisor.script_job(
            job.clone(),
            JobScript::Present {
                state: ServiceState::Failed,
                process: None,
                definition: None,
            },
        );
        let runtime = fixture.wait_for(&created.id, RuntimeState::Lost).await;
        assert_eq!(runtime.loss_reason.as_deref(), Some(RUNTIME_LOST));
        wait_gone(descendant).await;
        assert_eq!(fixture.supervisor.retired(), vec![job]);
    }

    #[tokio::test]
    async fn unavailable_manager_keeps_the_crashed_session_reconnecting_until_it_answers() {
        let fixture = fixture_retrying(SHORT_CONNECT);
        let (created, job, descendant) = fixture.create().await;
        fixture
            .supervisor
            .script_job(job.clone(), JobScript::Unavailable);

        fixture.crash(&created.id).await;
        let runtime = fixture
            .wait_for(&created.id, RuntimeState::Reconnecting)
            .await;
        let deadline = tokio::time::Instant::now() + HANG_GUARD;
        let mut runtime = runtime;
        while runtime.loss_reason.as_deref() != Some(SUPERVISION_UNAVAILABLE) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "runtime never recorded the unavailable supervisor: {runtime:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
            runtime = fixture
                .wait_for(&created.id, RuntimeState::Reconnecting)
                .await;
        }
        assert!(
            fixture.supervisor.retired().is_empty(),
            "nothing is retired"
        );
        assert!(alive(descendant), "nothing is swept while unavailable");

        fixture.supervisor.script_job(
            job.clone(),
            JobScript::Present {
                state: ServiceState::Failed,
                process: None,
                definition: None,
            },
        );
        let runtime = fixture.wait_for(&created.id, RuntimeState::Lost).await;
        assert_eq!(runtime.loss_reason.as_deref(), Some(RUNTIME_LOST));
        wait_gone(descendant).await;
        assert_eq!(fixture.supervisor.retired(), vec![job]);
    }

    #[tokio::test]
    async fn crashed_session_is_lost_only_after_its_job_is_retired() {
        let fixture = fixture(SHORT_CONNECT);
        let (created, job, descendant) = fixture.create().await;
        fixture.supervisor.script_retire_unavailable(job.clone());

        fixture.crash(&created.id).await;
        let deadline = tokio::time::Instant::now() + HANG_GUARD;
        loop {
            let runtime = fixture
                .registry
                .inspect(&created.id)
                .await
                .expect("session stays visible")
                .runtime
                .expect("runtime");
            assert_ne!(
                runtime.state,
                RuntimeState::Lost,
                "a crash whose job survived is never lost"
            );
            if runtime.state == RuntimeState::Reconnecting
                && runtime.loss_reason.as_deref() == Some(SUPERVISION_UNAVAILABLE)
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "runtime never waited for the failed retirement: {runtime:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(fixture.supervisor.retired(), vec![job.clone()]);

        let runtime = fixture.wait_for(&created.id, RuntimeState::Lost).await;
        assert_eq!(runtime.loss_reason.as_deref(), Some(RUNTIME_LOST));
        assert_eq!(fixture.supervisor.retired(), vec![job.clone(), job]);
        wait_gone(descendant).await;
    }

    #[tokio::test]
    async fn a_verdict_survives_a_failed_write_of_the_loss() {
        let fixture = fixture(SHORT_CONNECT);
        let (created, job, descendant) = fixture.create().await;
        fixture
            .supervisor
            .script_exit_evidence(job, failed("oom-kill", None));
        fixture
            .registry
            .inner
            .store
            .as_ref()
            .expect("registry store")
            .fail_next_write_before_rename();

        fixture.crash(&created.id).await;
        let runtime = fixture.wait_for(&created.id, RuntimeState::Lost).await;

        assert_eq!(
            runtime.exit,
            Some(protocol::RuntimeExit {
                cause: "oom_kill".to_owned(),
                signal: None,
                code: None,
                oom_killer: None,
                memory_peak_bytes: None,
                ended_at: None,
            }),
            "the pass that wrote the loss found the job already retired"
        );
        wait_gone(descendant).await;
    }

    #[tokio::test]
    async fn a_failed_retirement_keeps_the_verdict_for_the_pass_that_loses_the_session() {
        let fixture = fixture(SHORT_CONNECT);
        let (created, job, descendant) = fixture.create().await;
        fixture.supervisor.script_retire_unavailable(job.clone());
        fixture
            .supervisor
            .script_exit_evidence(job.clone(), failed("oom-kill", None));

        fixture.crash(&created.id).await;
        let runtime = fixture.wait_for(&created.id, RuntimeState::Lost).await;

        assert_eq!(runtime.loss_reason.as_deref(), Some(RUNTIME_LOST));
        assert_eq!(
            runtime.exit,
            Some(protocol::RuntimeExit {
                cause: "oom_kill".to_owned(),
                signal: None,
                code: None,
                oom_killer: None,
                memory_peak_bytes: None,
                ended_at: None,
            }),
            "the failed retirement did not reset the verdict"
        );
        assert_eq!(fixture.supervisor.retired(), vec![job.clone(), job]);
        wait_gone(descendant).await;
    }

    impl Fixture {
        /// Journal directory of `id`'s workers.
        fn journal_dir(&self, id: &SessionId) -> PathBuf {
            self.root.join("s/pohunek/workers").join(&id.0)
        }

        /// Reaps the hangup-ignoring PTY tree of a session left alone.
        async fn reap(&self, created: &SessionInfo, descendant: u32) {
            let worker_instance_id = created
                .runtime
                .as_ref()
                .and_then(|runtime| runtime.worker_instance_id.clone())
                .expect("created runtime id");
            self.registry
                .sweep_lost_runtime(&created.id.0, &worker_instance_id, WorkerBounds::NONE)
                .await;
            wait_gone(descendant).await;
        }
    }

    #[tokio::test]
    async fn crash_without_a_journal_retires_the_job_and_sweeps_nothing() {
        let fixture = fixture(SHORT_CONNECT);
        let (created, job, descendant) = fixture.create().await;
        for entry in std::fs::read_dir(fixture.journal_dir(&created.id)).expect("list journals") {
            std::fs::remove_file(entry.expect("journal entry").path()).expect("remove journal");
        }

        fixture.crash(&created.id).await;
        let runtime = fixture.wait_for(&created.id, RuntimeState::Lost).await;

        assert_eq!(runtime.loss_reason.as_deref(), Some("worker_unavailable"));
        assert_eq!(fixture.supervisor.retired(), vec![job]);
        assert!(
            alive(descendant),
            "nothing proves which runtime ran, so nothing is swept"
        );
        fixture.reap(&created, descendant).await;
    }

    #[tokio::test]
    async fn crash_next_to_an_unreadable_journal_is_ambiguous_and_untouched() {
        let fixture = fixture(SHORT_CONNECT);
        let (created, _job, descendant) = fixture.create().await;
        let unreadable = fixture
            .journal_dir(&created.id)
            .join("worker-unreadable.json");
        std::fs::write(&unreadable, b"not json").expect("write unreadable journal");
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o600))
            .expect("private unreadable journal");

        fixture.crash(&created.id).await;
        let runtime = fixture.wait_for(&created.id, RuntimeState::Conflict).await;

        assert!(
            matches!(
                runtime.loss_reason.as_deref(),
                Some(SUPERVISION_AMBIGUOUS | "worker_journal_identity_mismatch")
            ),
            "{runtime:?}"
        );
        assert!(
            fixture.supervisor.retired().is_empty(),
            "nothing is retired"
        );
        assert!(alive(descendant), "nothing is swept");
        fixture.reap(&created, descendant).await;
    }

    #[tokio::test]
    async fn present_job_with_an_unreachable_worker_is_ambiguous_and_untouched() {
        let fixture = fixture(SHORT_CONNECT);
        let (created, job, descendant) = fixture.create().await;
        fixture.supervisor.script_job(
            job,
            JobScript::Present {
                state: ServiceState::Running,
                process: None,
                definition: None,
            },
        );

        fixture.crash(&created.id).await;
        let runtime = fixture.wait_for(&created.id, RuntimeState::Conflict).await;

        assert_eq!(runtime.loss_reason.as_deref(), Some(SUPERVISION_AMBIGUOUS));
        assert!(
            fixture.supervisor.retired().is_empty(),
            "nothing is retired"
        );
        assert!(alive(descendant), "nothing is swept");
        // The fixture's PTY tree ignores hangup; reap it explicitly.
        let worker_instance_id = created
            .runtime
            .and_then(|runtime| runtime.worker_instance_id)
            .expect("created runtime id");
        fixture
            .registry
            .sweep_lost_runtime(&created.id.0, &worker_instance_id, WorkerBounds::NONE)
            .await;
        wait_gone(descendant).await;
    }

    // A lost worker's runtime is swept on the real host, whose kernel may
    // withhold the environment of platform binaries such as `/bin/sh` and
    // `/bin/sleep`. The real worker runs a PTY of platform binaries and
    // journals its own kernel creation number. Each scenario sees only the
    // processes working in its own directory (`ScopedHost`), so the sweep
    // decides the runtime and the bystanders started beside it, never the
    // processes of a loaded host.

    /// Child processes a scenario starts as bystanders; they are killed
    /// and reaped when the scenario ends, also while a panic unwinds.
    #[derive(Default)]
    struct Bystanders(Vec<std::process::Child>);

    impl Bystanders {
        /// Starts `program` working in `directory` with an empty
        /// environment and returns its PID.
        fn start(&mut self, directory: &std::path::Path, program: &str, args: &[&str]) -> u32 {
            let child = std::process::Command::new(program)
                .args(args)
                .current_dir(directory)
                .env_clear()
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("start a bystander");
            let pid = child.id();
            self.0.push(child);
            pid
        }
    }

    impl Drop for Bystanders {
        fn drop(&mut self) {
            for child in &mut self.0 {
                let _killed = child.kill();
                let _reaped = child.wait();
            }
        }
    }

    /// A scenario's real-host registry with its bystanders: one started
    /// before the worker, and a tree (a shell and its child) started after
    /// it by the test process, which is older than the worker.
    ///
    /// Fields drop in declaration order, which is the teardown order: the
    /// reaper first, because it finds the runtime and the bystanders' children
    /// by the fixture's directory; then the bystanders; then the fixture,
    /// which removes the directory.
    struct Scene {
        scope: ScopeReaper,
        _bystanders: Bystanders,
        fixture: Fixture,
        earlier: u32,
        tree: u32,
        tree_child: u32,
        session: protocol::SessionInfo,
        job: ServiceId,
        descendant: u32,
    }

    impl Scene {
        async fn start() -> Self {
            let fixture = fixture_over(LONG_CONNECT, Workload::Platform("/bin/sleep"), |root| {
                Arc::new(ScopedHost::new(root))
            });
            let scope = ScopeReaper::new(&fixture.root);
            let mut bystanders = Bystanders::default();
            let earlier = bystanders.start(&fixture.root, "/bin/sleep", &["300"]);
            let (session, job, descendant) = fixture.create().await;
            let tree = bystanders.start(&fixture.root, "/bin/sh", &["-c", "/bin/sleep 300 & wait"]);
            let tree_child = wait_until("the sibling tree's child", || async {
                HostInspector::new()
                    .descendants(tree)
                    .ok()?
                    .first()
                    .map(|fact| fact.pid)
            })
            .await;
            Self {
                fixture,
                scope,
                _bystanders: bystanders,
                earlier,
                tree,
                tree_child,
                session,
                job,
                descendant,
            }
        }

        fn bystander_pids(&self) -> BTreeSet<u32> {
            BTreeSet::from([self.earlier, self.tree, self.tree_child])
        }

        fn assert_bystanders_alive(&self) {
            for pid in self.bystander_pids() {
                assert!(alive(pid), "bystander {pid} was signalled");
            }
        }

        /// Whether the host withholds the environment of the runtime's own
        /// platform binaries, read from a live process of the runtime.
        fn environment_withheld(&self) -> bool {
            matches!(
                HostInspector::new().ownership_markers(self.descendant),
                Err(Error::Unobservable { .. } | Error::PermissionDenied { .. })
            )
        }

        /// Rewrites the only journal of the session while its worker is
        /// stopped, so the worker cannot write the file back over the edit.
        async fn rewrite_journal(
            &self,
            edit: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>),
        ) {
            let worker = self
                .fixture
                .launcher
                .worker_process_id(&self.session.id.0)
                .await
                .expect("the worker runs");
            kill(
                Pid::from_raw(i32::try_from(worker).expect("worker pid")),
                Signal::SIGSTOP,
            )
            .expect("stop the worker");
            self.fixture.edit_journal(&self.session.id, edit);
        }
    }

    impl Fixture {
        /// Stops the worker `pid` and bounds every later forward of the
        /// fixture at [`SHORT_CONNECT`]; the setup before the stop runs
        /// under [`FORWARD_CONNECT`].
        fn stop_worker(&self, pid: u32) -> StoppedWorker {
            *self
                .registry
                .inner
                .forward_bound
                .lock()
                .expect("forward bound is never poisoned") = Some(SHORT_CONNECT);
            StoppedWorker::stop(pid)
        }

        /// Applies `edit` to the session's only journal in place.
        fn edit_journal(
            &self,
            id: &SessionId,
            edit: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>),
        ) {
            let mut journals = std::fs::read_dir(self.journal_dir(id))
                .expect("list journals")
                .map(|entry| entry.expect("journal entry").path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "json"));
            let path = journals.next().expect("the session journals");
            assert!(journals.next().is_none(), "exactly one journal");
            let mut value: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).expect("read journal"))
                    .expect("journal is JSON");
            edit(value.as_object_mut().expect("journal is an object"));
            std::fs::write(&path, serde_json::to_vec(&value).expect("encode journal"))
                .expect("write journal");
        }
    }

    /// A fixture whose sessions can run a `codex` agent whose root process the
    /// real worker supervises.
    fn codex_fixture(connect: Duration) -> Fixture {
        let agents_dir = crate::session::tests::temp_agents_dir_with(
            "forward-stopped-worker",
            "codex-agent",
            &format!(
                "base = \"codex\"\nprogram = \"/bin/sh\"\nargs = [\"-c\", {:?}]\n",
                format!("exec {}", pohunek_test_support::hold::shell_words())
            ),
        );
        fixture_with_agents(
            connect,
            Workload::Held,
            |_root| Arc::new(ReadableHost::new()),
            crate::session::supervision::SUPERVISION_RETRY_INITIAL,
            Some(agents_dir),
        )
    }

    /// How a forward to the stopped worker ends: the bound elapses, or the
    /// connection is lost after the request was sent.
    #[derive(PartialEq, Eq, Clone, Copy)]
    enum Answer {
        Timeout,
        Lost,
        /// Another request holds the stopped worker's connection, so the
        /// forward times out before its request is written.
        Busy,
    }

    /// Starts a request on the stopped worker's connection that nothing
    /// answers and returns once it holds the connection, so a later
    /// request waits behind it.
    async fn hold_worker_connection(
        worker: crate::runtime::Worker,
    ) -> tokio::task::JoinHandle<
        Result<pohunek_worker_protocol::InspectSnapshot, crate::runtime::WorkerError>,
    > {
        let holder = worker.clone();
        let busy = tokio::spawn(async move { worker.inspect().await });
        wait_until("the request to hold the worker connection", || async {
            holder.connection_is_held().then_some(())
        })
        .await;
        busy
    }

    /// Whether every thread of process `pid` is in the stopped state.
    #[cfg(target_os = "linux")]
    fn all_threads_stopped(pid: i32) -> bool {
        let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
            return false;
        };
        tasks.flatten().all(|task| {
            std::fs::read_to_string(task.path().join("stat")).is_ok_and(|stat| {
                // The state is the first field after the parenthesized name.
                stat.rsplit_once(')')
                    .and_then(|(_, rest)| rest.split_whitespace().next())
                    == Some("T")
            })
        })
    }

    /// A worker stopped with `SIGSTOP` answers nothing until it is continued.
    struct StoppedWorker(i32);

    impl StoppedWorker {
        /// Stops the worker and returns once every thread of it has stopped.
        ///
        /// `SIGSTOP` stops a multi-threaded process only when one thread
        /// dequeues it and wakes the others, so on a loaded host the
        /// threads that did not dequeue it may still answer a request.
        fn stop(pid: u32) -> Self {
            let pid = i32::try_from(pid).expect("worker pid");
            kill(Pid::from_raw(pid), Signal::SIGSTOP).expect("stop the worker");
            // No procfs elsewhere: the stop is then only as prompt as the signal.
            #[cfg(target_os = "linux")]
            pohunek_test_support::wait::poll_until("every worker thread to stop", || {
                all_threads_stopped(pid).then_some(())
            });
            Self(pid)
        }
    }

    impl Drop for StoppedWorker {
        fn drop(&mut self) {
            let _continued = kill(Pid::from_raw(self.0), Signal::SIGCONT);
        }
    }

    /// A bound report of the session's root process, which the real worker
    /// can journal.
    fn forwardable_report(created: &SessionInfo) -> protocol::SessionReportAgentParams {
        let start = HostInspector::new()
            .identity(created.pid)
            .expect("read the root process")
            .expect("the root process runs")
            .start_identity
            .get();
        protocol::SessionReportAgentParams {
            session_id: created.id.clone(),
            source: "pohunek:codex".to_owned(),
            agent: "codex".to_owned(),
            activity: None,
            seq: Some(protocol::ReportSequence::new(2_000)),
            pid: Some(created.pid),
            agent_session_id: Some("native-one".to_owned()),
            agent_session_path: None,
            pid_start_identity: Some(protocol::ProcessStartIdentity::new(start)),
            monotonic_sequence: Some(protocol::ReportSequence::new(1)),
            retryable_admission: false,
        }
    }

    async fn claim_is_journaled(fixture: &Fixture, id: &SessionId) -> bool {
        fixture
            .registry
            .inner
            .sessions
            .lock()
            .await
            .get(id)
            .and_then(|entry| entry.active_agent.as_ref())
            .is_some_and(|active| {
                matches!(
                    active.origin,
                    crate::session::claim::ClaimOrigin::Journaled { .. }
                )
            })
    }

    /// A forward to a worker that answers nothing ends at the configured
    /// worker bound: the report stays a memory-only claim and is accepted.
    #[tokio::test]
    async fn a_report_forwarded_to_a_stopped_worker_stays_in_memory_at_the_bound() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        let worker = fixture
            .launcher
            .worker_process_id(&created.id.0)
            .await
            .expect("the worker runs");
        let stopped = fixture.stop_worker(worker);

        let result = tokio::time::timeout(
            HANG_GUARD,
            fixture.registry.report_agent(forwardable_report(&created)),
        )
        .await
        .expect("the report is answered at the worker bound");

        assert!(result.recorded, "the daemon's own rules accept the report");
        assert!(
            !claim_is_journaled(&fixture, &created.id).await,
            "nothing was journaled"
        );
        drop(stopped);
        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    /// A request to a stopped worker that no deadline bounds (a periodic
    /// sync, another operation) keeps the worker connection busy; a forward
    /// still ends at the worker bound.
    #[tokio::test]
    async fn a_report_forwarded_over_a_busy_worker_connection_stays_in_memory_at_the_bound() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        let worker = fixture
            .launcher
            .worker_process_id(&created.id.0)
            .await
            .expect("the worker runs");
        let handle = crate::session::tests::session_worker(&fixture.registry, &created.id).await;
        let stopped = fixture.stop_worker(worker);
        let busy = hold_worker_connection(handle).await;

        let result = tokio::time::timeout(
            HANG_GUARD,
            fixture.registry.report_agent(forwardable_report(&created)),
        )
        .await
        .expect("the report is answered at the worker bound");

        assert!(result.recorded);
        assert!(!claim_is_journaled(&fixture, &created.id).await);
        assert_eq!(
            pending_state_of(&fixture, &created.id).await,
            (None, None),
            "a request that never left leaves nothing the worker may hold"
        );
        drop(stopped);
        let _ = busy.await;
        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    /// Runs `operation` until it is about to call the worker (`points` is the
    /// number of parking points it passes), stops the worker there and lets
    /// the operation go on. The worker has the operation's request in its
    /// socket and answers it once it is continued.
    async fn stop_worker_at_forward<T: Send + 'static>(
        fixture: &Fixture,
        created: &SessionInfo,
        points: usize,
        answer: Answer,
        operation: impl std::future::Future<Output = T> + Send + 'static,
    ) -> (T, StoppedWorker) {
        stop_worker_at_forward_then(fixture, created, points, answer, async {}, operation).await
    }

    /// [`stop_worker_at_forward`] that runs `between` once the worker is
    /// stopped and before the operation goes on.
    fn stop_worker_at_forward_then<'a, T: Send + 'static>(
        fixture: &'a Fixture,
        created: &'a SessionInfo,
        points: usize,
        answer: Answer,
        between: impl std::future::Future<Output = ()> + 'a,
        operation: impl std::future::Future<Output = T> + Send + 'static,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = (T, StoppedWorker)> + 'a>> {
        Box::pin(stop_worker_at_forward_boxed(
            fixture, created, points, answer, between, operation,
        ))
    }

    /// The body of [`stop_worker_at_forward_then`], boxed by it so its
    /// callers' futures stay small.
    async fn stop_worker_at_forward_boxed<T: Send + 'static>(
        fixture: &Fixture,
        created: &SessionInfo,
        points: usize,
        answer: Answer,
        between: impl std::future::Future<Output = ()>,
        operation: impl std::future::Future<Output = T> + Send + 'static,
    ) -> (T, StoppedWorker) {
        let worker = fixture
            .launcher
            .worker_process_id(&created.id.0)
            .await
            .expect("the worker runs");
        let gate = crate::runtime::lifecycle::tests::StartGate {
            session_id: None,
            entered: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
        };
        let arm = |hold: Option<crate::runtime::lifecycle::tests::StartGate>| {
            *fixture
                .registry
                .inner
                .report_hold
                .lock()
                .expect("report hold is never poisoned") = hold;
        };
        // The worker watcher polls the worker connection every
        // `WORKER_CONNECT_RETRY`; a poll on the wire when the worker stops
        // holds the connection, so the forward would time out before its
        // request is written and leave nothing tracked. Parked after a
        // snapshot, the watcher has no request in flight.
        let parked_watcher = if matches!(answer, Answer::Timeout | Answer::Lost) {
            Box::pin(park_worker_watcher(fixture, created)).await
        } else {
            None
        };
        arm(Some(gate.clone()));
        let operation = tokio::spawn(operation);
        for point in 0..points {
            tokio::time::timeout(HANG_GUARD, gate.entered.notified())
                .await
                .expect("the operation reaches its parking point");
            if point + 1 < points {
                gate.release.notify_waiters();
            }
        }
        // A lost answer needs the connection to close before the bound.
        let stopped = if answer == Answer::Lost {
            StoppedWorker::stop(worker)
        } else {
            fixture.stop_worker(worker)
        };
        arm(None);
        between.await;
        if answer == Answer::Busy {
            let handle =
                crate::session::tests::session_worker(&fixture.registry, &created.id).await;
            drop(hold_worker_connection(handle).await);
        }
        gate.release.notify_waiters();
        if answer == Answer::Lost {
            // The stopped worker holds the request in its socket; killing it
            // closes the connection before the bound elapses.
            wait_until("the forward to hold the worker connection", || async {
                crate::session::tests::session_worker(&fixture.registry, &created.id)
                    .await
                    .connection_is_held()
                    .then_some(())
            })
            .await;
            kill(
                Pid::from_raw(i32::try_from(worker).expect("worker pid")),
                Signal::SIGKILL,
            )
            .expect("kill the worker");
        }
        let result = tokio::time::timeout(HANG_GUARD, operation)
            .await
            .expect("the operation ends at the worker bound")
            .expect("the operation finishes");
        if let Some(parked) = parked_watcher {
            parked.release.notify_one();
        }
        (result, stopped)
    }

    /// Parks the session's worker watcher after a snapshot, or returns `None`
    /// when a scenario cancelled the watchers. A parked watcher has no
    /// request in flight on the worker connection; release the returned gate
    /// to let it go on.
    async fn park_worker_watcher(
        fixture: &Fixture,
        created: &SessionInfo,
    ) -> Option<crate::runtime::lifecycle::tests::StartGate> {
        let watcher_runs = !fixture
            .registry
            .inner
            .sessions
            .lock()
            .await
            .get(&created.id)
            .expect("the session")
            .runtime_watch_cancel
            .is_cancelled();
        if !watcher_runs {
            return None;
        }
        let parked = fixture
            .registry
            .hold_next_input(&created.id, "worker_snapshot");
        pohunek_test_support::wait::guard(
            "the worker watcher to park after a snapshot",
            parked.entered.notified(),
        )
        .await;
        Some(parked)
    }

    fn unbound_report(created: &SessionInfo, seq: u64) -> protocol::SessionReportAgentParams {
        protocol::SessionReportAgentParams {
            activity: Some(protocol::AgentActivity::Blocked),
            seq: Some(protocol::ReportSequence::new(seq)),
            pid_start_identity: None,
            monotonic_sequence: None,
            ..forwardable_report(created)
        }
    }

    async fn sync_after_continue(fixture: &Fixture, created: &SessionInfo) {
        let worker = crate::session::tests::session_worker(&fixture.registry, &created.id).await;
        crate::session::tests::sync_from(&fixture.registry, &created.id, &worker).await;
    }

    async fn claim_state(
        fixture: &Fixture,
        id: &SessionId,
    ) -> (bool, Option<protocol::AgentActivity>) {
        let sessions = fixture.registry.inner.sessions.lock().await;
        let entry = sessions.get(id).expect("the session");
        (
            entry.active_agent.as_ref().is_some_and(|active| {
                matches!(
                    active.origin,
                    crate::session::claim::ClaimOrigin::Memory { .. }
                )
            }),
            entry.info.activity,
        )
    }

    /// Stops a session whose worker the scenario killed in transit, once the
    /// exit watcher has classified the loss.
    ///
    /// The watcher ends the session as failed on its own schedule, so a stop
    /// racing it either reaches the dead worker or finds the session ended.
    /// The loss is awaited first so the stop meets the one settled state: the
    /// session already ended, and the stop reports that it stopped nothing.
    async fn stop_after_the_killed_worker_is_lost(fixture: &Fixture, id: &SessionId) {
        wait_until("the killed worker's session to end as lost", || async {
            let info = fixture.registry.inspect(id).await.expect("the session");
            (info.state == protocol::SessionState::Failed
                && info.runtime.as_ref().map(|runtime| runtime.state) == Some(RuntimeState::Lost))
            .then_some(())
        })
        .await;
        fixture.registry.settled(id).await;
        let stop = fixture
            .registry
            .stop(id)
            .await
            .expect("the stop of an ended session is answered");
        assert!(!stop.stopped, "a session that ended is not stopped");
    }

    async fn pending_state_of(fixture: &Fixture, id: &SessionId) -> (Option<bool>, Option<bool>) {
        let sessions = fixture.registry.inner.sessions.lock().await;
        let entry = sessions.get(id).expect("the session");
        (
            entry
                .pending_activity
                .as_ref()
                .map(|pending| pending.acknowledged),
            entry
                .pending_release
                .as_ref()
                .map(|pending| pending.acknowledged),
        )
    }

    /// The unacknowledged and accepted operations the session tracks,
    /// including the ones that lost their slot.
    async fn tracked_operations(fixture: &Fixture, id: &SessionId) -> usize {
        let sessions = fixture.registry.inner.sessions.lock().await;
        let entry = sessions.get(id).expect("the session");
        usize::from(entry.pending_activity.is_some())
            + usize::from(entry.pending_release.is_some())
            + entry.displaced_pending.len()
    }

    /// V-A: a report that timed out before its request was written leaves no
    /// pending the worker could be thought to hold.
    #[tokio::test]
    async fn an_unsent_report_leaves_no_pending() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        let (result, stopped) = {
            let registry = fixture.registry.clone();
            let report = forwardable_report(&created);
            stop_worker_at_forward(&fixture, &created, 2, Answer::Busy, async move {
                registry.report_agent(report).await
            })
            .await
        };
        assert!(result.recorded);
        assert_eq!(pending_state_of(&fixture, &created.id).await, (None, None));
        drop(stopped);
        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    /// V-B: a release that timed out before it was written leaves no pending,
    /// so the journal still holds the claim and a memory report of another
    /// process is refused (D2).
    #[tokio::test]
    async fn an_unsent_release_leaves_the_journaled_claim_held() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        assert!(
            fixture
                .registry
                .report_agent(forwardable_report(&created))
                .await
                .recorded
        );
        assert!(claim_is_journaled(&fixture, &created.id).await);
        let release = protocol::SessionReleaseAgentParams {
            session_id: created.id.clone(),
            source: "pohunek:codex".to_owned(),
            agent: "codex".to_owned(),
            seq: Some(protocol::ReportSequence::new(2_010)),
            pid: Some(created.pid),
            pid_start_identity: forwardable_report(&created).pid_start_identity,
            monotonic_sequence: Some(protocol::ReportSequence::new(2)),
            retryable_admission: false,
        };
        let (released, stopped) = {
            let registry = fixture.registry.clone();
            stop_worker_at_forward(&fixture, &created, 1, Answer::Busy, async move {
                registry.release_agent(release).await
            })
            .await
        };
        assert!(!released.released);
        assert_eq!(
            pending_state_of(&fixture, &created.id).await.1,
            None,
            "an unsent release is not pending"
        );
        let other = protocol::SessionReportAgentParams {
            source: "pohunek:codex-other".to_owned(),
            pid: Some(std::process::id()),
            pid_start_identity: None,
            monotonic_sequence: None,
            ..forwardable_report(&created)
        };
        assert!(
            !tokio::time::timeout(HANG_GUARD, fixture.registry.report_agent(other))
                .await
                .expect("the report is answered")
                .recorded,
            "the claim the worker holds is not replaced by another process"
        );
        drop(stopped);
        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    /// X001: a report whose answer was lost after the request was sent may
    /// be journaled, so it stays pending like one that timed out, and a
    /// memory report made after it holds against it.
    #[tokio::test]
    async fn a_report_whose_answer_was_lost_leaves_an_unacknowledged_pending() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        let (first, stopped) = {
            let registry = fixture.registry.clone();
            let report = forwardable_report(&created);
            stop_worker_at_forward(&fixture, &created, 2, Answer::Lost, async move {
                registry.report_agent(report).await
            })
            .await
        };
        assert!(first.recorded);
        assert_eq!(
            pending_state_of(&fixture, &created.id).await,
            (Some(false), None),
            "the report the worker may hold stays pending"
        );
        drop(stopped);
        stop_after_the_killed_worker_is_lost(&fixture, &created.id).await;
    }

    /// X001: the same for a release.
    #[tokio::test]
    async fn a_release_whose_answer_was_lost_leaves_an_unacknowledged_pending() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        assert!(
            fixture
                .registry
                .report_agent(forwardable_report(&created))
                .await
                .recorded
        );
        let release = protocol::SessionReleaseAgentParams {
            session_id: created.id.clone(),
            source: "pohunek:codex".to_owned(),
            agent: "codex".to_owned(),
            seq: Some(protocol::ReportSequence::new(2_010)),
            pid: Some(created.pid),
            pid_start_identity: forwardable_report(&created).pid_start_identity,
            monotonic_sequence: Some(protocol::ReportSequence::new(2)),
            retryable_admission: false,
        };
        let (released, stopped) = {
            let registry = fixture.registry.clone();
            stop_worker_at_forward(&fixture, &created, 1, Answer::Lost, async move {
                registry.release_agent(release).await
            })
            .await
        };
        assert!(!released.released);
        assert_eq!(
            pending_state_of(&fixture, &created.id).await.1,
            Some(false),
            "the release the worker may hold stays pending"
        );
        drop(stopped);
        stop_after_the_killed_worker_is_lost(&fixture, &created.id).await;
    }

    /// The `session.active_identity.forward_failed` events logged on the
    /// test thread, by message.
    ///
    /// The scenarios run on a current-thread runtime, so the forward task
    /// logs on the thread whose default subscriber this installs.
    #[derive(Clone, Default)]
    struct ForwardFailedLog(
        Arc<std::sync::Mutex<Vec<String>>>,
        Arc<std::sync::Mutex<Vec<String>>>,
    );

    /// Name of the event a failed forward of an active-agent operation logs.
    const FORWARD_FAILED_EVENT: &str = "session.active_identity.forward_failed";

    impl ForwardFailedLog {
        /// Installs this capture as the thread's default subscriber, after
        /// the process-wide anchor dispatcher that
        /// `crate::runtime::lifecycle::tests::LogCapture` explains.
        fn install(&self) -> tracing::subscriber::DefaultGuard {
            use tracing_subscriber::layer::SubscriberExt as _;
            static ANCHOR: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
            ANCHOR.get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new()));
            tracing::subscriber::set_default(tracing_subscriber::registry().with(self.clone()))
        }

        /// The messages logged so far, in order.
        fn messages(&self) -> Vec<String> {
            self.0.lock().expect("forward failure log").clone()
        }

        /// Every event the subscriber saw, with the thread that emitted it,
        /// to tell a missing event from one emitted elsewhere.
        fn trace(&self) -> String {
            let events = self.1.lock().expect("event trace").join("\n  ");
            format!(
                "test thread {:?}; events seen:\n  {events}",
                std::thread::current().id()
            )
        }
    }

    /// The `message` field of a logged event.
    #[derive(Default)]
    struct LoggedMessage(String);

    impl tracing::field::Visit for LoggedMessage {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                self.0 = format!("{value:?}");
            }
        }
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for ForwardFailedLog {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _context: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let mut message = LoggedMessage::default();
            event.record(&mut message);
            self.1.lock().expect("event trace").push(format!(
                "{} {} on {:?}: {}",
                event.metadata().level(),
                event.metadata().name(),
                std::thread::current().id(),
                message.0
            ));
            if event.metadata().name() != FORWARD_FAILED_EVENT {
                return;
            }
            self.0.lock().expect("forward failure log").push(message.0);
        }
    }

    /// A bound release of the session's root process; `monotonic` orders it
    /// at the worker and `seq` against the public reports.
    fn forwardable_release(
        created: &SessionInfo,
        seq: u64,
        monotonic: u64,
    ) -> protocol::SessionReleaseAgentParams {
        protocol::SessionReleaseAgentParams {
            session_id: created.id.clone(),
            source: "pohunek:codex".to_owned(),
            agent: "codex".to_owned(),
            seq: Some(protocol::ReportSequence::new(seq)),
            pid: Some(created.pid),
            pid_start_identity: forwardable_report(created).pid_start_identity,
            monotonic_sequence: Some(protocol::ReportSequence::new(monotonic)),
            retryable_admission: false,
        }
    }

    /// Message of the event a failed release forward logs when the worker's
    /// connection broke after the request left.
    const RELEASE_FORWARD_FAILED: &str = "forwarding an active-agent release failed; the daemon ends a memory claim and leaves a claim the worker journaled to the worker's journal";

    /// Message of the event a release forward logs when the worker did not
    /// answer within the bound.
    const RELEASE_FORWARD_TIMED_OUT: &str = "the worker did not answer a forwarded active-agent release in time; the daemon ends a memory claim and leaves a claim the worker journaled to the worker's journal";

    /// Message of the event a release the daemon cannot forward logs over a
    /// journaled claim.
    const RELEASE_NOT_FORWARDABLE: &str =
        "a release could not be forwarded and does not end a claim the worker journaled; ignoring";

    /// Fails the forward of a bound release over a claim the worker journaled
    /// (`journaled`) or the daemon holds in memory, and returns the release's
    /// answer with the `forward_failed` events it logged.
    async fn failed_release_forward(
        answer: Answer,
        journaled: bool,
    ) -> (protocol::SessionReleaseAgentResult, Vec<String>, String) {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        let report = if journaled {
            forwardable_report(&created)
        } else {
            unbound_report(&created, 2_000)
        };
        assert!(fixture.registry.report_agent(report).await.recorded);
        assert_eq!(claim_is_journaled(&fixture, &created.id).await, journaled);
        let logs = ForwardFailedLog::default();
        let _subscriber = logs.install();
        let release = forwardable_release(&created, 2_010, 2);
        let (released, stopped) = {
            let registry = fixture.registry.clone();
            stop_worker_at_forward(&fixture, &created, 1, answer, async move {
                registry.release_agent(release).await
            })
            .await
        };
        drop(stopped);
        // The forwarding task logs the failure; read the capture only
        // once every forward and acknowledgement in flight is done.
        fixture.registry.settle_transactions().await;
        let events = (released, logs.messages(), logs.trace());
        if answer == Answer::Lost {
            stop_after_the_killed_worker_is_lost(&fixture, &created.id).await;
        } else {
            fixture
                .registry
                .stop(&created.id)
                .await
                .expect("stop the session");
        }
        events
    }

    /// A release whose forward failed over a memory claim ends it, and the
    /// failure is logged once without naming the worker's journal as the
    /// decider.
    #[tokio::test]
    async fn a_release_lost_in_transit_over_a_memory_claim_logs_one_true_event() {
        let (released, events, trace) = failed_release_forward(Answer::Lost, false).await;
        assert!(released.released, "the daemon ends its own memory claim");
        assert_eq!(events, [RELEASE_FORWARD_FAILED], "{trace}");
    }

    /// The same release over a claim the worker journaled leaves the claim
    /// and still logs the failure once.
    #[tokio::test]
    async fn a_release_lost_in_transit_over_a_journaled_claim_logs_one_event() {
        let (released, events, trace) = failed_release_forward(Answer::Lost, true).await;
        assert!(!released.released, "the journal keeps the claim");
        assert_eq!(events, [RELEASE_FORWARD_FAILED], "{trace}");
    }

    /// A release that timed out over a memory claim ends it and logs the
    /// timeout once.
    #[tokio::test]
    async fn a_release_that_timed_out_over_a_memory_claim_logs_one_true_event() {
        let (released, events, trace) = failed_release_forward(Answer::Busy, false).await;
        assert!(released.released);
        assert_eq!(events, [RELEASE_FORWARD_TIMED_OUT], "{trace}");
    }

    /// A release that timed out over a journaled claim leaves the claim and
    /// logs the timeout once.
    #[tokio::test]
    async fn a_release_that_timed_out_over_a_journaled_claim_logs_one_event() {
        let (released, events, trace) = failed_release_forward(Answer::Busy, true).await;
        assert!(!released.released);
        assert_eq!(events, [RELEASE_FORWARD_TIMED_OUT], "{trace}");
    }

    /// A release the daemon never offers to the worker logs its own event
    /// when it cannot end a journaled claim.
    #[tokio::test]
    async fn an_unforwardable_release_over_a_journaled_claim_logs_one_event() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        assert!(
            fixture
                .registry
                .report_agent(forwardable_report(&created))
                .await
                .recorded
        );
        let logs = ForwardFailedLog::default();
        let _subscriber = logs.install();
        let unbound = protocol::SessionReleaseAgentParams {
            pid: None,
            pid_start_identity: None,
            monotonic_sequence: None,
            ..forwardable_release(&created, 2_010, 2)
        };

        assert!(!fixture.registry.release_agent(unbound).await.released);

        assert_eq!(logs.messages(), [RELEASE_NOT_FORWARDABLE]);
        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    /// T1 / V6: a forwarded report whose answer timed out and that the worker
    /// journaled afterwards does not replace the newer memory report made
    /// after it.
    #[tokio::test]
    async fn a_newer_memory_report_holds_against_a_report_the_worker_journaled_after_the_bound() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        let (first, stopped) = {
            let registry = fixture.registry.clone();
            let report = protocol::SessionReportAgentParams {
                seq: Some(protocol::ReportSequence::new(2_010)),
                ..forwardable_report(&created)
            };
            stop_worker_at_forward(&fixture, &created, 2, Answer::Timeout, async move {
                registry.report_agent(report).await
            })
            .await
        };
        assert!(first.recorded, "the report stays in memory at the bound");
        assert!(
            tokio::time::timeout(
                HANG_GUARD,
                fixture
                    .registry
                    .report_agent(unbound_report(&created, 2_020)),
            )
            .await
            .expect("the newer report is answered")
            .recorded
        );
        drop(stopped);

        Box::pin(sync_after_continue(&fixture, &created)).await;

        assert_eq!(
            claim_state(&fixture, &created.id).await,
            (true, Some(protocol::AgentActivity::Blocked))
        );
        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    /// T2 / journal-snapshot: a forwarded release whose answer timed out and
    /// that the worker journaled afterwards does not clear the newer memory
    /// report made after it.
    #[tokio::test]
    async fn a_newer_memory_report_holds_against_a_release_the_worker_journaled_after_the_bound() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        assert!(
            fixture
                .registry
                .report_agent(protocol::SessionReportAgentParams {
                    seq: Some(protocol::ReportSequence::new(2_005)),
                    ..forwardable_report(&created)
                })
                .await
                .recorded
        );
        let release = protocol::SessionReleaseAgentParams {
            session_id: created.id.clone(),
            source: "pohunek:codex".to_owned(),
            agent: "codex".to_owned(),
            seq: Some(protocol::ReportSequence::new(2_010)),
            pid: Some(created.pid),
            pid_start_identity: forwardable_report(&created).pid_start_identity,
            monotonic_sequence: Some(protocol::ReportSequence::new(2)),
            retryable_admission: false,
        };
        let (released, stopped) = {
            let registry = fixture.registry.clone();
            stop_worker_at_forward(&fixture, &created, 1, Answer::Timeout, async move {
                registry.release_agent(release).await
            })
            .await
        };
        assert!(
            !released.released,
            "a release that could not be answered does not end the journaled claim"
        );
        assert!(
            tokio::time::timeout(
                HANG_GUARD,
                fixture
                    .registry
                    .report_agent(unbound_report(&created, 2_030)),
            )
            .await
            .expect("the newer report is answered")
            .recorded
        );
        drop(stopped);

        Box::pin(sync_after_continue(&fixture, &created)).await;

        assert_eq!(
            claim_state(&fixture, &created.id).await,
            (true, Some(protocol::AgentActivity::Blocked))
        );
        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    /// A release whose answer timed out is ordered after a report the worker
    /// accepted and the daemon has not committed: a report older than the
    /// release is refused, as it is once the release committed.
    #[tokio::test]
    async fn a_timed_out_release_is_ordered_after_a_report_waiting_for_its_commit() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        fixture
            .registry
            .inner
            .worker_imports_blocked
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(
            fixture
                .registry
                .report_agent(forwardable_report(&created))
                .await
                .recorded
        );
        let release = protocol::SessionReleaseAgentParams {
            session_id: created.id.clone(),
            source: "pohunek:codex".to_owned(),
            agent: "codex".to_owned(),
            seq: Some(protocol::ReportSequence::new(2_010)),
            pid: Some(created.pid),
            pid_start_identity: forwardable_report(&created).pid_start_identity,
            monotonic_sequence: Some(protocol::ReportSequence::new(2)),
            retryable_admission: false,
        };
        let (released, stopped) = {
            let registry = fixture.registry.clone();
            stop_worker_at_forward(&fixture, &created, 1, Answer::Timeout, async move {
                registry.release_agent(release).await
            })
            .await
        };
        assert!(!released.released);

        assert!(
                !tokio::time::timeout(
                    HANG_GUARD,
                    fixture.registry.report_agent(unbound_report(&created, 2_005)),
                )
                .await
                .expect("the report is answered")
                .recorded,
                "a report older than the release is judged against the release, not against the waiting report"
            );
        drop(stopped);
        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    fn report_at(
        created: &SessionInfo,
        monotonic: u64,
        seq: u64,
    ) -> protocol::SessionReportAgentParams {
        protocol::SessionReportAgentParams {
            seq: Some(protocol::ReportSequence::new(seq)),
            monotonic_sequence: Some(protocol::ReportSequence::new(monotonic)),
            ..forwardable_report(created)
        }
    }

    fn release_at(
        created: &SessionInfo,
        monotonic: u64,
        seq: u64,
    ) -> protocol::SessionReleaseAgentParams {
        protocol::SessionReleaseAgentParams {
            session_id: created.id.clone(),
            source: "pohunek:codex".to_owned(),
            agent: "codex".to_owned(),
            seq: Some(protocol::ReportSequence::new(seq)),
            pid: Some(created.pid),
            pid_start_identity: forwardable_report(created).pid_start_identity,
            monotonic_sequence: Some(protocol::ReportSequence::new(monotonic)),
            retryable_admission: false,
        }
    }

    /// A release of the memory claim `unbound_report` makes.
    fn unbound_release(created: &SessionInfo, seq: u64) -> protocol::SessionReleaseAgentParams {
        protocol::SessionReleaseAgentParams {
            pid_start_identity: None,
            monotonic_sequence: None,
            ..release_at(created, 0, seq)
        }
    }

    /// Reports the session's root process to its worker, which journals the
    /// claim; the daemon commits it only once imports are allowed again, so
    /// no sync moves the identity fence while the scenario goes on.
    async fn defer_a_claim(
        fixture: &Fixture,
        created: &SessionInfo,
        activity: Option<protocol::AgentActivity>,
    ) {
        allow_imports(fixture, false);
        assert!(
            fixture
                .registry
                .report_agent(protocol::SessionReportAgentParams {
                    activity,
                    ..report_at(created, 1, 2_000)
                })
                .await
                .recorded
        );
        assert_eq!(
            pending_state_of(fixture, &created.id).await.0,
            Some(true),
            "the worker accepted the report and the commit waits"
        );
    }

    fn allow_imports(fixture: &Fixture, allowed: bool) {
        fixture
            .registry
            .inner
            .worker_imports_blocked
            .store(!allowed, std::sync::atomic::Ordering::Relaxed);
    }

    /// Forwards `operation` to a worker stopped at the forward, so it times
    /// out after its request was sent, then continues the worker and waits
    /// until it has handled the request without the daemon applying it.
    async fn lose_and_settle<T: Send + 'static>(
        fixture: &Fixture,
        created: &SessionInfo,
        points: usize,
        operation: impl std::future::Future<Output = T> + Send + 'static,
    ) -> T {
        let (result, stopped) =
            stop_worker_at_forward(fixture, created, points, Answer::Timeout, operation).await;
        drop(stopped);
        crate::session::tests::session_worker(&fixture.registry, &created.id)
            .await
            .inspect()
            .await
            .expect("the continued worker answers");
        result
    }

    async fn lose_report(
        fixture: &Fixture,
        created: &SessionInfo,
        report: protocol::SessionReportAgentParams,
    ) -> protocol::SessionReportAgentResult {
        let registry = fixture.registry.clone();
        lose_and_settle(fixture, created, 2, async move {
            Box::pin(registry.report_agent(report)).await
        })
        .await
    }

    async fn lose_release(
        fixture: &Fixture,
        created: &SessionInfo,
        release: protocol::SessionReleaseAgentParams,
    ) -> protocol::SessionReleaseAgentResult {
        let registry = fixture.registry.clone();
        lose_and_settle(fixture, created, 1, async move {
            registry.release_agent(release).await
        })
        .await
    }

    async fn memory_report_is_recorded(
        fixture: &Fixture,
        report: protocol::SessionReportAgentParams,
    ) -> bool {
        tokio::time::timeout(HANG_GUARD, fixture.registry.report_agent(report))
            .await
            .expect("the report is answered")
            .recorded
    }

    async fn active_agent_name(fixture: &Fixture, id: &SessionId) -> Option<String> {
        fixture
            .registry
            .inspect(id)
            .await
            .expect("inspect the session")
            .active_agent
    }

    /// M1: a release and then a report, both sent and answered by nobody the
    /// daemon heard, are both journaled by the worker; a memory report made
    /// after both holds against the snapshot that carries them.
    #[tokio::test]
    async fn a_memory_report_holds_against_a_lost_release_and_a_lost_report() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        defer_a_claim(&fixture, &created, None).await;
        assert!(
            !lose_release(&fixture, &created, release_at(&created, 2, 2_010))
                .await
                .released
        );
        assert!(
            Box::pin(lose_report(
                &fixture,
                &created,
                report_at(&created, 3, 2_020)
            ))
            .await
            .recorded
        );
        assert_eq!(
            pending_state_of(&fixture, &created.id).await,
            (Some(true), Some(false))
        );
        assert!(memory_report_is_recorded(&fixture, unbound_report(&created, 2_030)).await);

        allow_imports(&fixture, true);
        Box::pin(sync_after_continue(&fixture, &created)).await;

        assert_eq!(
            claim_state(&fixture, &created.id).await,
            (true, Some(protocol::AgentActivity::Blocked))
        );
        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    /// M2: the same when the worker rejects the newest of the two (its
    /// sequence is stale), so it journals only the release; the memory
    /// report holds against the older one.
    #[tokio::test]
    async fn a_memory_report_holds_against_the_older_of_two_lost_operations() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        defer_a_claim(&fixture, &created, None).await;
        assert!(
            !lose_release(&fixture, &created, release_at(&created, 2, 2_010))
                .await
                .released
        );
        assert!(
            Box::pin(lose_report(
                &fixture,
                &created,
                report_at(&created, 1, 2_020)
            ))
            .await
            .recorded
        );
        assert!(memory_report_is_recorded(&fixture, unbound_report(&created, 2_030)).await);

        allow_imports(&fixture, true);
        Box::pin(sync_after_continue(&fixture, &created)).await;

        assert_eq!(
            claim_state(&fixture, &created.id).await,
            (true, Some(protocol::AgentActivity::Blocked))
        );
        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    /// M3: a memory release of the report made after two lost operations
    /// ends it, and the snapshot that carries them does not bring a claim
    /// back.
    #[tokio::test]
    async fn a_memory_release_ends_a_report_made_after_two_lost_operations() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        defer_a_claim(&fixture, &created, None).await;
        assert!(
            !lose_release(&fixture, &created, release_at(&created, 2, 2_010))
                .await
                .released
        );
        assert!(
            Box::pin(lose_report(
                &fixture,
                &created,
                report_at(&created, 3, 2_020)
            ))
            .await
            .recorded
        );
        assert!(memory_report_is_recorded(&fixture, unbound_report(&created, 2_030)).await);

        let released = fixture
            .registry
            .release_agent(unbound_release(&created, 2_040))
            .await;

        assert!(released.released);
        allow_imports(&fixture, true);
        Box::pin(sync_after_continue(&fixture, &created)).await;
        assert_eq!(active_agent_name(&fixture, &created.id).await, None);
        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    /// H1: a report the worker accepted and the daemon has not committed
    /// keeps its activity when a report of another process whose answer was
    /// lost is refused by the daemon's own rules and then rejected by the
    /// worker.
    #[tokio::test]
    async fn an_accepted_report_keeps_its_activity_when_a_later_lost_report_is_rejected() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        defer_a_claim(&fixture, &created, Some(protocol::AgentActivity::Blocked)).await;
        let other_process = protocol::SessionReportAgentParams {
            pid: Some(std::process::id()),
            pid_start_identity: None,
            ..report_at(&created, 5, 2_020)
        };
        assert!(
            !Box::pin(lose_report(&fixture, &created, other_process))
                .await
                .recorded,
            "the claim the worker accepted is not replaced by another process"
        );
        allow_imports(&fixture, true);

        Box::pin(sync_after_continue(&fixture, &created)).await;

        assert!(claim_is_journaled(&fixture, &created.id).await);
        assert_eq!(
            claim_state(&fixture, &created.id).await.1,
            Some(protocol::AgentActivity::Blocked),
            "the accepted report keeps the activity it applies once adopted"
        );
        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    /// A release that lost the release slot to a later lost release still
    /// supplies its public order when the snapshot that carries it is
    /// adopted: a report older than it is refused.
    #[tokio::test]
    async fn a_release_that_lost_its_slot_still_orders_the_snapshot_that_carries_it() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        defer_a_claim(&fixture, &created, None).await;
        assert!(
            !lose_release(&fixture, &created, release_at(&created, 2, 2_010))
                .await
                .released
        );
        assert!(
            !lose_release(&fixture, &created, release_at(&created, 3, 2_020))
                .await
                .released
        );

        allow_imports(&fixture, true);
        Box::pin(sync_after_continue(&fixture, &created)).await;

        assert!(
            !memory_report_is_recorded(&fixture, unbound_report(&created, 2_005)).await,
            "a report older than the journaled release is refused"
        );
        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    fn stored_activity(fixture: &Fixture, id: &SessionId) -> Option<protocol::AgentActivity> {
        Store::new(fixture.root.join("data/metadata.jsonl"))
            .load_sessions()
            .expect("load the store")
            .into_iter()
            .find(|record| record.session_id == id.0)
            .expect("the session is stored")
            .info
            .activity
    }

    /// The activity a forwarded claim reported ends with the claim in the
    /// stored record too, not only in memory.
    #[tokio::test]
    async fn a_forwarded_release_ends_the_reported_activity_in_the_stored_record() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        assert!(
            fixture
                .registry
                .report_agent(protocol::SessionReportAgentParams {
                    activity: Some(protocol::AgentActivity::Blocked),
                    ..report_at(&created, 1, 2_000)
                })
                .await
                .recorded
        );
        assert_eq!(
            claim_state(&fixture, &created.id).await.1,
            Some(protocol::AgentActivity::Blocked)
        );

        let released = fixture
            .registry
            .release_agent(release_at(&created, 2, 2_010))
            .await;

        assert!(released.released);
        assert_eq!(active_agent_name(&fixture, &created.id).await, None);
        assert_eq!(claim_state(&fixture, &created.id).await.1, None);
        assert_eq!(
            stored_activity(&fixture, &created.id),
            None,
            "a restart does not restore the activity of a released claim"
        );
        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    /// A forward lost after it was sent stays pending although the report
    /// is then refused for a reason that arises while it waits for the
    /// worker: the session's pin is replaced and the report names a runtime
    /// the daemon no longer serves. A memory report made after it holds.
    #[tokio::test]
    async fn a_lost_forward_stays_pending_when_the_report_is_then_refused() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        let pin = fixture
            .registry
            .inner
            .sessions
            .lock()
            .await
            .get(&created.id)
            .and_then(|entry| entry.pinned.clone())
            .expect("the session is pinned");
        let (lost, stopped) = {
            let registry = fixture.registry.clone();
            let report = report_at(&created, 1, 2_010);
            stop_worker_at_forward_then(
                &fixture,
                &created,
                2,
                Answer::Timeout,
                async {
                    fixture
                        .registry
                        .inner
                        .sessions
                        .lock()
                        .await
                        .get_mut(&created.id)
                        .expect("the session")
                        .pinned = None;
                },
                async move { registry.report_agent(report).await },
            )
            .await
        };
        fixture
            .registry
            .inner
            .sessions
            .lock()
            .await
            .get_mut(&created.id)
            .expect("the session")
            .pinned = Some(pin);

        assert!(
            !lost.recorded,
            "the report names a runtime that is not served"
        );
        assert_eq!(
            pending_state_of(&fixture, &created.id).await,
            (Some(false), None),
            "the request the worker may journal stays pending"
        );
        assert!(memory_report_is_recorded(&fixture, unbound_report(&created, 2_020)).await);
        drop(stopped);

        Box::pin(sync_after_continue(&fixture, &created)).await;

        assert_eq!(
            claim_state(&fixture, &created.id).await,
            (true, Some(protocol::AgentActivity::Blocked))
        );
        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    /// M4 / V-A: two reports that time out before their request is written
    /// leave nothing pending; the report that was sent before them is the
    /// only one the worker journals, and a memory report made after all
    /// three holds against it.
    #[tokio::test]
    async fn a_memory_report_holds_against_a_lost_report_followed_by_unsent_ones() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        let (first, stopped) = {
            let registry = fixture.registry.clone();
            let report = report_at(&created, 1, 2_010);
            stop_worker_at_forward(&fixture, &created, 2, Answer::Timeout, async move {
                registry.report_agent(report).await
            })
            .await
        };
        assert!(first.recorded);
        let handle = crate::session::tests::session_worker(&fixture.registry, &created.id).await;
        let busy = hold_worker_connection(handle).await;
        for (monotonic, seq) in [(2, 2_020), (3, 2_030)] {
            assert!(memory_report_is_recorded(&fixture, report_at(&created, monotonic, seq)).await);
        }
        assert_eq!(
            tracked_operations(&fixture, &created.id).await,
            1,
            "only the report that was sent is tracked"
        );
        assert!(memory_report_is_recorded(&fixture, unbound_report(&created, 2_040)).await);
        drop(stopped);
        let _ = busy.await;

        Box::pin(sync_after_continue(&fixture, &created)).await;

        assert_eq!(
            claim_state(&fixture, &created.id).await,
            (true, Some(protocol::AgentActivity::Blocked))
        );
        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    /// The claim of the session's root process the worker journaled and the
    /// daemon committed, with nothing left pending.
    async fn hold_a_committed_claim(fixture: &Fixture, created: &SessionInfo) {
        assert!(
            fixture
                .registry
                .report_agent(report_at(created, 5, 2_000))
                .await
                .recorded
        );
        assert!(claim_is_journaled(fixture, &created.id).await);
        assert_eq!(tracked_operations(fixture, &created.id).await, 0);
    }

    /// A report of a process outside the session's PTY tree, which the
    /// worker rejects after the daemon forwarded it.
    fn report_of_another_process(created: &SessionInfo) -> protocol::SessionReportAgentParams {
        protocol::SessionReportAgentParams {
            source: "pohunek:codex-other".to_owned(),
            pid: Some(std::process::id()),
            pid_start_identity: None,
            monotonic_sequence: Some(protocol::ReportSequence::new(1)),
            seq: Some(protocol::ReportSequence::new(2_020)),
            ..forwardable_report(created)
        }
    }

    /// Reads a snapshot of the session's worker the way the periodic sync
    /// does and hands it to the registry.
    async fn observe_worker(fixture: &Fixture, created: &SessionInfo) {
        let worker = crate::session::tests::session_worker(&fixture.registry, &created.id).await;
        let (snapshot, order) = worker.inspect_ordered().await.expect("the worker answers");
        fixture
            .registry
            .observe_worker_identity(&created.id, &snapshot, order)
            .await;
    }

    async fn journaled_claim_sequence(fixture: &Fixture, id: &SessionId) -> Option<u64> {
        let sessions = fixture.registry.inner.sessions.lock().await;
        match &sessions.get(id)?.active_agent.as_ref()?.origin {
            crate::session::claim::ClaimOrigin::Journaled { key, .. } => Some(key.sequence),
            crate::session::claim::ClaimOrigin::Memory { .. } => None,
        }
    }

    async fn worker_instance_of(fixture: &Fixture, id: &SessionId) -> Option<String> {
        fixture
            .registry
            .inspect(id)
            .await
            .expect("inspect the session")
            .runtime
            .and_then(|runtime| runtime.worker_instance_id)
    }

    async fn newest_observation(
        fixture: &Fixture,
        id: &SessionId,
    ) -> Option<crate::runtime::ExchangeOrder> {
        let sessions = fixture.registry.inner.sessions.lock().await;
        sessions
            .get(id)?
            .identity_observed
            .as_ref()
            .map(|observed| observed.order)
    }

    /// Waits until the periodic sync read the worker twice, so it applied
    /// the metadata of the committed claim once and the next snapshot is
    /// the same as the one it applied.
    async fn wait_for_two_syncs(fixture: &Fixture, id: &SessionId) {
        for _ in 0..2 {
            let before = newest_observation(fixture, id).await;
            wait_until("the periodic sync to read the worker", || async {
                (newest_observation(fixture, id).await > before).then_some(())
            })
            .await;
        }
    }

    async fn wait_until_nothing_is_tracked(fixture: &Fixture, id: &SessionId) {
        wait_until("the forwarded operation to be settled", || async {
            (tracked_operations(fixture, id).await == 0).then_some(())
        })
        .await;
    }

    /// A report the worker rejects after the daemon gave up waiting for the
    /// answer, in a worker that is stopped when it is forwarded.
    async fn lose_a_rejected_report(fixture: &Fixture, created: &SessionInfo) -> StoppedWorker {
        let registry = fixture.registry.clone();
        let report = report_of_another_process(created);
        let (lost, stopped) =
            stop_worker_at_forward(fixture, created, 2, Answer::Timeout, async move {
                registry.report_agent(report).await
            })
            .await;
        assert!(
            !lost.recorded,
            "the claim the worker holds is not replaced by another process"
        );
        assert_eq!(tracked_operations(fixture, &created.id).await, 1);
        stopped
    }

    /// 1418 row 1: while the worker has not handled the forward, the
    /// request may still be queued, so the journal stays held by it.
    #[tokio::test]
    async fn a_forward_the_worker_has_not_handled_keeps_the_journal_held() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        hold_a_committed_claim(&fixture, &created).await;

        let stopped = lose_a_rejected_report(&fixture, &created).await;

        assert!(
            !memory_report_is_recorded(&fixture, unbound_report(&created, 2_010)).await,
            "a report for the claim the worker holds waits for the forward"
        );
        assert_eq!(tracked_operations(&fixture, &created.id).await, 1);
        drop(stopped);
        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    /// 1418 rows 2 and 7: the periodic sync reads the worker after it
    /// rejected the forward; the snapshot changes nothing the daemon
    /// projects, yet it drops the forward, so a memory report for the claim
    /// the worker holds is admitted.
    #[tokio::test]
    async fn a_report_the_worker_rejected_after_the_bound_stops_holding_the_journal() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        hold_a_committed_claim(&fixture, &created).await;
        wait_for_two_syncs(&fixture, &created.id).await;
        let stopped = lose_a_rejected_report(&fixture, &created).await;

        drop(stopped);
        wait_until_nothing_is_tracked(&fixture, &created.id).await;

        assert!(memory_report_is_recorded(&fixture, unbound_report(&created, 2_010)).await);
        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    /// 1418 row 14: the same for a release the worker rejects, which held
    /// the journal as released.
    #[tokio::test]
    async fn a_release_the_worker_rejected_after_the_bound_stops_holding_the_journal() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        hold_a_committed_claim(&fixture, &created).await;
        let registry = fixture.registry.clone();
        let release = release_at(&created, 1, 2_010);
        let (released, stopped) =
            stop_worker_at_forward(&fixture, &created, 1, Answer::Timeout, async move {
                registry.release_agent(release).await
            })
            .await;
        assert!(!released.released);
        assert_eq!(tracked_operations(&fixture, &created.id).await, 1);
        assert!(
            !memory_report_is_recorded(&fixture, unbound_report(&created, 2_005)).await,
            "the journal counts as released while the release may be queued"
        );

        drop(stopped);
        wait_until_nothing_is_tracked(&fixture, &created.id).await;

        assert!(memory_report_is_recorded(&fixture, unbound_report(&created, 2_005)).await);
        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    /// 1418 row 5: a snapshot read before the forward was sent says nothing
    /// about it, wherever it is applied.
    #[tokio::test]
    async fn a_snapshot_read_before_the_forward_does_not_drop_it() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        hold_a_committed_claim(&fixture, &created).await;
        let worker = crate::session::tests::session_worker(&fixture.registry, &created.id).await;
        let (before, before_order) = worker.inspect_ordered().await.expect("a snapshot");
        let stopped = lose_a_rejected_report(&fixture, &created).await;

        fixture
            .registry
            .observe_worker_identity(&created.id, &before, before_order)
            .await;

        assert_eq!(tracked_operations(&fixture, &created.id).await, 1);
        assert!(!memory_report_is_recorded(&fixture, unbound_report(&created, 2_010)).await);
        drop(stopped);
        wait_until_nothing_is_tracked(&fixture, &created.id).await;
        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    /// 1418 row 6: a snapshot read before the forward that shows a newer
    /// revision is not the worker rejecting it either.
    #[tokio::test]
    async fn an_older_snapshot_with_a_newer_revision_does_not_drop_the_forward() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        hold_a_committed_claim(&fixture, &created).await;
        let worker = crate::session::tests::session_worker(&fixture.registry, &created.id).await;
        let (mut before, before_order) = worker.inspect_ordered().await.expect("a snapshot");
        let stopped = lose_a_rejected_report(&fixture, &created).await;
        before.active_identity_revision = before.active_identity_revision.map(|r| r + 3);

        fixture
            .registry
            .observe_worker_identity(&created.id, &before, before_order)
            .await;

        assert_eq!(tracked_operations(&fixture, &created.id).await, 1);
        drop(stopped);
        wait_until_nothing_is_tracked(&fixture, &created.id).await;
        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    /// 1418 row 4: the worker journaled the forward after the bound, so the
    /// snapshot shows a newer revision. The forward is not dropped, and the
    /// claim is adopted once the daemon commits it.
    #[tokio::test]
    async fn a_forward_the_worker_journaled_after_the_bound_is_adopted_not_dropped() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        hold_a_committed_claim(&fixture, &created).await;
        allow_imports(&fixture, false);
        let registry = fixture.registry.clone();
        let report = report_at(&created, 6, 2_020);
        let (lost, stopped) =
            stop_worker_at_forward(&fixture, &created, 2, Answer::Timeout, async move {
                registry.report_agent(report).await
            })
            .await;
        assert!(lost.recorded);
        drop(stopped);

        observe_worker(&fixture, &created).await;

        assert_eq!(tracked_operations(&fixture, &created.id).await, 1);
        assert!(!memory_report_is_recorded(&fixture, unbound_report(&created, 2_015)).await);
        allow_imports(&fixture, true);
        Box::pin(sync_after_continue(&fixture, &created)).await;
        assert_eq!(tracked_operations(&fixture, &created.id).await, 0);
        assert_eq!(
            journaled_claim_sequence(&fixture, &created.id).await,
            Some(6)
        );
        // The adopted claim carries the caller's public order (2020).
        assert!(!memory_report_is_recorded(&fixture, unbound_report(&created, 2_015)).await);
        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    /// 1418 row 8: the snapshot that shows the rejection is read before the
    /// timed-out forward is attached to its session; the forward is dropped
    /// as soon as it is attached, without another snapshot.
    #[tokio::test]
    async fn a_rejection_observed_before_the_forward_is_attached_drops_it() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        hold_a_committed_claim(&fixture, &created).await;
        fixture
            .registry
            .inner
            .sessions
            .lock()
            .await
            .get(&created.id)
            .expect("the session")
            .cancel_runtime_watchers();
        let worker = fixture
            .launcher
            .worker_process_id(&created.id.0)
            .await
            .expect("the worker runs");
        let gate = crate::runtime::lifecycle::tests::StartGate {
            session_id: None,
            entered: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
        };
        let attach = crate::runtime::lifecycle::tests::StartGate {
            session_id: None,
            entered: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
        };
        *fixture
            .registry
            .inner
            .attach_hold
            .lock()
            .expect("attach hold is never poisoned") = Some(attach.clone());
        *fixture
            .registry
            .inner
            .report_hold
            .lock()
            .expect("report hold is never poisoned") = Some(gate.clone());
        let registry = fixture.registry.clone();
        let report = report_of_another_process(&created);
        let operation = tokio::spawn(async move { registry.report_agent(report).await });
        for point in 0..2 {
            tokio::time::timeout(HANG_GUARD, gate.entered.notified())
                .await
                .expect("the report reaches its parking point");
            if point == 0 {
                gate.release.notify_waiters();
            }
        }
        let stopped = fixture.stop_worker(worker);
        *fixture
            .registry
            .inner
            .report_hold
            .lock()
            .expect("report hold is never poisoned") = None;
        gate.release.notify_waiters();
        tokio::time::timeout(HANG_GUARD, attach.entered.notified())
            .await
            .expect("the timed-out forward waits to be attached");
        drop(stopped);

        observe_worker(&fixture, &created).await;
        assert_eq!(tracked_operations(&fixture, &created.id).await, 0);
        attach.release.notify_waiters();
        let lost = tokio::time::timeout(HANG_GUARD, operation)
            .await
            .expect("the report ends")
            .expect("the report finishes");

        assert!(!lost.recorded);
        assert!(memory_report_is_recorded(&fixture, unbound_report(&created, 2_010)).await);
        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    /// 1418 row 7: a snapshot that is read after the worker rejected an
    /// attached forward and is not applied still drops it.
    #[tokio::test]
    async fn a_rejection_read_without_applying_a_snapshot_drops_the_forward() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        hold_a_committed_claim(&fixture, &created).await;
        fixture
            .registry
            .inner
            .sessions
            .lock()
            .await
            .get(&created.id)
            .expect("the session")
            .cancel_runtime_watchers();
        let stopped = lose_a_rejected_report(&fixture, &created).await;
        drop(stopped);

        observe_worker(&fixture, &created).await;

        assert_eq!(tracked_operations(&fixture, &created.id).await, 0);
        assert!(memory_report_is_recorded(&fixture, unbound_report(&created, 2_010)).await);
        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    /// 1418: a snapshot of another worker instance says nothing about a
    /// forward sent to this one, even at the same revision.
    #[tokio::test]
    async fn a_snapshot_of_another_worker_instance_does_not_drop_the_forward() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        hold_a_committed_claim(&fixture, &created).await;
        fixture
            .registry
            .inner
            .sessions
            .lock()
            .await
            .get(&created.id)
            .expect("the session")
            .cancel_runtime_watchers();
        let stopped = lose_a_rejected_report(&fixture, &created).await;
        drop(stopped);
        let worker = crate::session::tests::session_worker(&fixture.registry, &created.id).await;
        let (mut other, order) = worker.inspect_ordered().await.expect("a snapshot");
        other.worker_instance_id = Some(
            pohunek_worker_protocol::WorkerInstanceId::new("another-instance")
                .expect("an instance id"),
        );

        fixture
            .registry
            .observe_worker_identity(&created.id, &other, order)
            .await;
        assert_eq!(tracked_operations(&fixture, &created.id).await, 1);

        observe_worker(&fixture, &created).await;
        assert_eq!(tracked_operations(&fixture, &created.id).await, 0);
        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    /// 1418 row 9: the connection to the worker is lost after the request
    /// was written. The worker rejects it and ends the connection; the
    /// daemon reconnects to the same worker instance, and the first
    /// snapshot of the new connection drops the forward.
    #[tokio::test]
    async fn a_rejection_is_read_after_the_daemon_reconnects_to_the_worker() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        hold_a_committed_claim(&fixture, &created).await;
        let instance = worker_instance_of(&fixture, &created.id).await;
        let stopped = lose_a_rejected_report(&fixture, &created).await;
        crate::session::tests::session_worker(&fixture.registry, &created.id)
            .await
            .sever_connection();

        drop(stopped);
        wait_until_nothing_is_tracked(&fixture, &created.id).await;

        assert_eq!(worker_instance_of(&fixture, &created.id).await, instance);
        assert!(memory_report_is_recorded(&fixture, unbound_report(&created, 2_010)).await);
        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    /// 1418 row 10: the same when the worker journaled the forward: the
    /// first snapshot of the new connection shows a newer revision, so the
    /// forward is adopted.
    #[tokio::test]
    async fn a_forward_journaled_before_the_daemon_reconnects_is_adopted() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        hold_a_committed_claim(&fixture, &created).await;
        let registry = fixture.registry.clone();
        let report = report_at(&created, 6, 2_020);
        let (lost, stopped) =
            stop_worker_at_forward(&fixture, &created, 2, Answer::Timeout, async move {
                registry.report_agent(report).await
            })
            .await;
        assert!(lost.recorded);
        crate::session::tests::session_worker(&fixture.registry, &created.id)
            .await
            .sever_connection();

        drop(stopped);
        wait_until_nothing_is_tracked(&fixture, &created.id).await;

        assert_eq!(
            journaled_claim_sequence(&fixture, &created.id).await,
            Some(6)
        );
        // The adopted claim carries the caller's public order (2020).
        assert!(!memory_report_is_recorded(&fixture, unbound_report(&created, 2_015)).await);
        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    /// 1418 row 3: the worker answers the forward with a journal fault, so
    /// nothing is journaled and the revision stays; the forward is dropped
    /// like any other rejection.
    #[tokio::test]
    async fn a_forward_the_worker_failed_to_journal_is_dropped() {
        use std::os::unix::fs::PermissionsExt as _;

        /// Restores the permissions of the journal directory when dropped.
        struct Writable(PathBuf);
        impl Drop for Writable {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
            }
        }

        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        hold_a_committed_claim(&fixture, &created).await;
        let instance = worker_instance_of(&fixture, &created.id).await;
        let directory = fixture.journal_dir(&created.id);
        let restore = Writable(directory.clone());
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o500))
            .expect("make the journal directory read-only");
        assert!(
            std::fs::write(directory.join("probe"), b"").is_err(),
            "this host cannot make the journal unwritable (running as root?)"
        );
        let registry = fixture.registry.clone();
        let report = report_at(&created, 6, 2_020);
        let (lost, stopped) =
            stop_worker_at_forward(&fixture, &created, 2, Answer::Timeout, async move {
                registry.report_agent(report).await
            })
            .await;
        assert!(lost.recorded);
        assert_eq!(tracked_operations(&fixture, &created.id).await, 1);

        drop(stopped);
        wait_until_nothing_is_tracked(&fixture, &created.id).await;

        drop(restore);
        assert_eq!(worker_instance_of(&fixture, &created.id).await, instance);
        // The dropped forward no longer holds the journal: a memory report
        // newer than it is admitted.
        assert!(memory_report_is_recorded(&fixture, unbound_report(&created, 2_030)).await);
        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    /// A worker that acknowledged a forwarded report and then stops answering
    /// does not hold the session's identity-commit guard past the worker
    /// bound: the commit waits for the next sync and the report is accepted.
    #[tokio::test]
    async fn a_stopped_worker_does_not_hold_the_identity_commit_past_the_bound() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        let worker = fixture
            .launcher
            .worker_process_id(&created.id.0)
            .await
            .expect("the worker runs");
        let gate = crate::runtime::lifecycle::tests::StartGate {
            session_id: None,
            entered: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
        };
        let arm = |hold: Option<crate::runtime::lifecycle::tests::StartGate>| {
            *fixture
                .registry
                .inner
                .report_hold
                .lock()
                .expect("report hold is never poisoned") = hold;
        };
        arm(Some(gate.clone()));
        let registry = fixture.registry.clone();
        let report = forwardable_report(&created);
        let op = tokio::spawn(async move { registry.report_agent(report).await });
        // Admission, the worker call, then the commit that follows the
        // worker's acknowledgement.
        for point in 0..3 {
            tokio::time::timeout(HANG_GUARD, gate.entered.notified())
                .await
                .expect("the report reaches its parking point");
            if point == 2 {
                break;
            }
            gate.release.notify_waiters();
        }
        let stopped = fixture.stop_worker(worker);
        arm(None);
        gate.release.notify_waiters();

        let result = tokio::time::timeout(HANG_GUARD, op)
            .await
            .expect("the report ends at the worker bound")
            .expect("the report finishes");

        assert!(result.recorded);
        // The guard is free again: another operation of the session is not
        // held behind the commit.
        let unforwarded = protocol::SessionReportAgentParams {
            pid_start_identity: None,
            monotonic_sequence: None,
            seq: Some(protocol::ReportSequence::new(3_000)),
            ..forwardable_report(&created)
        };
        assert!(
            tokio::time::timeout(HANG_GUARD, fixture.registry.report_agent(unforwarded))
                .await
                .expect("a later operation is not held by the stopped worker")
                .recorded
        );
        drop(stopped);
        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    /// A worker that acknowledged a forwarded report and then stops answering
    /// while another request keeps the connection busy: the order and activity
    /// of the report are kept for the sync that adopts it. (Variant of the test above.)
    /// does not hold the session's identity-commit guard past the worker
    /// bound: the commit waits for the next sync and the report is accepted.
    #[tokio::test]
    async fn a_busy_connection_after_the_acknowledgement_keeps_the_context_of_the_report() {
        let fixture = codex_fixture(FORWARD_CONNECT);
        let (created, _job, _) = fixture.create_agent("codex-agent").await;
        let worker = fixture
            .launcher
            .worker_process_id(&created.id.0)
            .await
            .expect("the worker runs");
        let gate = crate::runtime::lifecycle::tests::StartGate {
            session_id: None,
            entered: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
        };
        let arm = |hold: Option<crate::runtime::lifecycle::tests::StartGate>| {
            *fixture
                .registry
                .inner
                .report_hold
                .lock()
                .expect("report hold is never poisoned") = hold;
        };
        arm(Some(gate.clone()));
        let registry = fixture.registry.clone();
        let report = forwardable_report(&created);
        let op = tokio::spawn(async move { registry.report_agent(report).await });
        // Admission, the worker call, then the commit that follows the
        // worker's acknowledgement.
        for point in 0..3 {
            tokio::time::timeout(HANG_GUARD, gate.entered.notified())
                .await
                .expect("the report reaches its parking point");
            if point == 2 {
                break;
            }
            gate.release.notify_waiters();
        }
        let stopped = fixture.stop_worker(worker);
        let handle = crate::session::tests::session_worker(&fixture.registry, &created.id).await;
        let busy = hold_worker_connection(handle).await;
        arm(None);
        gate.release.notify_waiters();

        let result = tokio::time::timeout(HANG_GUARD, op)
            .await
            .expect("the report ends at the worker bound")
            .expect("the report finishes");

        assert!(result.recorded);
        assert!(
            fixture
                .registry
                .inner
                .sessions
                .lock()
                .await
                .get(&created.id)
                .is_some_and(|entry| entry.pending_activity.is_some()),
            "the public order of the acknowledged report waits for its commit"
        );
        // The guard is free again: another operation of the session is not
        // held behind the commit.
        let unforwarded = protocol::SessionReportAgentParams {
            pid_start_identity: None,
            monotonic_sequence: None,
            seq: Some(protocol::ReportSequence::new(3_000)),
            ..forwardable_report(&created)
        };
        assert!(
            tokio::time::timeout(HANG_GUARD, fixture.registry.report_agent(unforwarded))
                .await
                .expect("a later operation is not held by the stopped worker")
                .recorded
        );
        drop(stopped);
        let _ = busy.await;
        fixture
            .registry
            .stop(&created.id)
            .await
            .expect("stop the session");
    }

    #[tokio::test]
    async fn the_worker_journals_its_own_spawn_id_only_where_the_host_reports_lineage() {
        let scene = Scene::start().await;
        let worker = scene
            .fixture
            .launcher
            .worker_process_id(&scene.session.id.0)
            .await
            .expect("the worker runs");
        let mut journal = None;
        scene.fixture.edit_journal(&scene.session.id, |fields| {
            journal = Some(fields.clone());
        });
        let journal = journal.expect("journal read");
        let recorded = journal
            .get("worker_spawn_id")
            .and_then(|value| value.as_str());

        #[cfg(target_os = "macos")]
        {
            let lineage = HostInspector::new()
                .lineage(worker)
                .expect("the host reports lineage")
                .expect("the worker runs");
            assert_eq!(recorded, Some(lineage.id.to_string().as_str()));
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = worker;
            assert_eq!(recorded, None, "a host without lineage journals none");
        }
    }

    #[tokio::test]
    async fn a_lost_runtime_of_platform_binaries_is_swept_to_a_confirmed_cleanup() {
        let scene = Scene::start().await;

        scene.fixture.crash(&scene.session.id).await;
        let runtime = scene
            .fixture
            .wait_for(&scene.session.id, RuntimeState::Lost)
            .await;

        assert_eq!(runtime.loss_reason.as_deref(), Some(RUNTIME_LOST));
        wait_gone(scene.descendant).await;
        let expected = scene.bystander_pids();
        wait_until("only the bystanders to remain", || async {
            (scene.scope.pids() == expected).then_some(())
        })
        .await;
        scene.assert_bystanders_alive();
        assert_eq!(scene.fixture.supervisor.retired(), vec![scene.job.clone()]);
    }

    /// What a sweep that was given no spawn id leaves of a lost runtime.
    ///
    /// Without lineage, a host that withholds the runtime's environment
    /// keeps the cleanup unconfirmed and the runtime alive; a host that
    /// exposes it reaps the runtime by its markers. Either way no bystander
    /// is signalled.
    async fn assert_unbounded_sweep(scene: &Scene) {
        let withheld = scene.environment_withheld();
        scene.fixture.crash(&scene.session.id).await;
        let runtime = scene
            .fixture
            .wait_for(&scene.session.id, RuntimeState::Lost)
            .await;

        if withheld {
            assert_eq!(
                runtime.loss_reason.as_deref(),
                Some(RUNTIME_LOST_CLEANUP_UNCONFIRMED)
            );
            assert!(
                alive(scene.descendant),
                "unproven processes are not signalled"
            );
        } else {
            assert_eq!(runtime.loss_reason.as_deref(), Some(RUNTIME_LOST));
            wait_gone(scene.descendant).await;
        }
        scene.assert_bystanders_alive();
    }

    #[tokio::test]
    async fn a_journal_without_a_spawn_id_leaves_hidden_processes_unconfirmed() {
        let scene = Scene::start().await;
        scene
            .rewrite_journal(|fields| {
                fields.remove("worker_spawn_id");
            })
            .await;

        assert_unbounded_sweep(&scene).await;
    }

    /// A spawn id recorded in another boot never reaches the sweep: the
    /// recorded number is that of a live bystander's parent, so trusting it
    /// would attribute the bystander to the lost worker and signal it.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_spawn_id_of_another_boot_is_never_given_to_the_sweep() {
        let scene = Scene::start().await;
        let stale = HostInspector::new()
            .lineage(scene.tree)
            .expect("the host reports lineage")
            .expect("the bystander's shell runs")
            .id;
        scene
            .rewrite_journal(|fields| {
                fields.insert(
                    "boot_identity".to_owned(),
                    serde_json::Value::String("boot-of-another-run".to_owned()),
                );
                fields.insert(
                    "worker_spawn_id".to_owned(),
                    serde_json::Value::String(stale.to_string()),
                );
            })
            .await;

        assert_unbounded_sweep(&scene).await;
    }

    #[tokio::test]
    async fn removal_needs_no_accepted_cleanup_once_the_journal_names_the_worker() {
        let scene = Scene::start().await;
        let recorded = {
            let mut value = None;
            scene.fixture.edit_journal(&scene.session.id, |fields| {
                value = fields.get("worker_spawn_id").cloned();
            });
            value.expect("journal read")
        };
        scene
            .rewrite_journal(|fields| {
                fields.remove("worker_spawn_id");
            })
            .await;
        scene.fixture.crash(&scene.session.id).await;
        scene
            .fixture
            .wait_for(&scene.session.id, RuntimeState::Lost)
            .await;
        scene.fixture.edit_journal(&scene.session.id, |fields| {
            fields.insert("worker_spawn_id".to_owned(), recorded);
        });

        scene
            .fixture
            .registry
            .remove(&scene.session.id)
            .await
            .expect("the removal sweep confirms the cleanup");

        wait_gone(scene.descendant).await;
        let expected = scene.bystander_pids();
        wait_until("only the bystanders to remain", || async {
            (scene.scope.pids() == expected).then_some(())
        })
        .await;
        scene.assert_bystanders_alive();
    }
}

/// Store written by the v0.33.0 daemon, with flat resume fields (see
/// `store/fixtures/v0.33.0`).
#[cfg(target_os = "linux")]
const V0_33_0_STORE: &str = include_str!("../../store/fixtures/v0.33.0/metadata.jsonl");

/// Live workers started by the previous release and adopted by this one.
///
/// The store is a migrated v0.33.0 or v0.33.1 fixture, and the worker is a
/// real worker server whose PTY root is a copy of the shell named
/// `claude`, so a launch identity reported from inside the PTY is verified
/// against a process the worker can designate as the agent.
#[cfg(target_os = "linux")]
mod previous_release {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use pohunek_test_support::wait::wait_until;
    use pohunek_worker_protocol::{LaunchIdentity, WorkerInstanceId};
    use protocol::{RuntimeState, SessionId, SessionInfo};
    use time::format_description::well_known::Rfc3339;
    use time::OffsetDateTime;

    use super::{
        hermetic_shell, identity_reporters, send_identity_hook_from, temp_root, wait_for_directory,
        Reporter, RetryInspector, V0_33_0_STORE, V0_33_1_DAMAGED_STORE,
    };
    use crate::procwatch::ProcessInspector;
    use crate::runtime::lifecycle::tests::LogCapture;
    use crate::session::{SessionRegistry, SessionRegistryConfig};
    use crate::store::Store;

    /// Reference the fixture sessions store for their native conversation.
    pub(in super::super) const STORED_REFERENCE: &str = "native-fixture-2";

    /// Generation the in-process worker server journals.
    const GENERATION: &str = "abcd2345";

    /// Executable recorded for the worker job of the fixture sessions.
    const WORKER_EXECUTABLE: &str = "/opt/pohunek/libexec/pohunek/1.0.0/pohunek-sessiond";

    /// One live worker whose PTY root is named `claude` and whose launch
    /// identity has been accepted.
    pub(in super::super) struct LaunchWorker {
        pub controller: crate::runtime::Worker,
        pub worker_instance_id: WorkerInstanceId,
        pub child_pid: u32,
        pub server_task: super::WorkerTask,
        pub reporter: Reporter,
    }

    /// Starts the worker of `session_id` and reports `reference` as its
    /// launch identity from inside the PTY.
    pub(in super::super) async fn spawn_launch_worker(
        root: &Path,
        runtime_root: &Path,
        session_id: &str,
        worker_id: &str,
        reference: &str,
    ) -> LaunchWorker {
        let executable = root.join("claude");
        std::fs::copy("/bin/sh", &executable).expect("copy the shell as the agent executable");
        std::fs::set_permissions(
            &executable,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .expect("make the agent executable runnable");
        let (script, mut reporters) = identity_reporters(root, &["launch"]);
        let reporter = reporters.pop().expect("one reporter");
        let command = format!(
            "{} printf ready; while :; do sleep 1; done",
            reporter.launch(&script)
        );
        let (controller, worker_instance_id, child_pid, server_task) =
            super::spawn_initialized_worker_with_launch(
                root,
                runtime_root,
                session_id,
                worker_id,
                LaunchIdentity {
                    agent: "claude".to_owned(),
                    agent_base: "claude".to_owned(),
                    reference_kind: Some("id".to_owned()),
                },
                executable,
                command,
            )
            .await;
        wait_for_directory(&reporter.inbox).await;
        let child = controller
            .inspect()
            .await
            .expect("inspect the initialized worker")
            .child_process
            .expect("worker child identity");
        let expires_at = (OffsetDateTime::now_utc() + time::Duration::seconds(60))
            .format(&Rfc3339)
            .expect("format identity expiry");
        assert!(
            send_identity_hook_from(
                &reporter,
                serde_json::json!({
                    "type": "identity_report",
                    "runtime_id": worker_instance_id.as_str(),
                    "provider": "claude",
                    "pid": child.pid,
                    "start_identity": child.start_identity,
                    "sequence": 1,
                    "expires_at": expires_at,
                    "reference_kind": "id",
                    "native_reference": reference,
                }),
            )
            .await,
            "the worker accepts the report from inside its PTY"
        );
        wait_until("the worker journals its launch identity", || async {
            controller
                .inspect()
                .await
                .ok()
                .and_then(|snapshot| snapshot.launch_identity)
        })
        .await;
        LaunchWorker {
            controller,
            worker_instance_id,
            child_pid,
            server_task,
            reporter,
        }
    }

    /// What the store of the previous release carries for the session.
    pub(in super::super) struct Previous {
        /// Release the store was written by.
        pub generation: &'static str,
        pub fixture: &'static str,
        /// Agent name the session ran, replacing the fixture's `claude`.
        pub agent: &'static str,
        /// Profile files of the new daemon's agents directory.
        pub profiles: &'static [(&'static str, &'static str)],
    }

    /// Rewrites the session and resume lines of a previous-release
    /// `fixture` so they name the live worker, then migrates the store as
    /// the upgraded daemon does at startup.
    pub(in super::super) fn write_previous_store(
        root: &Path,
        previous: &Previous,
        session_id: &str,
        worker_id: &str,
        worker_instance_id: &str,
        child_pid: u32,
    ) -> PathBuf {
        let mut lines = Vec::new();
        for line in previous.fixture.lines() {
            let mut value: serde_json::Value = serde_json::from_str(line).expect("fixture line");
            if value["kind"] != "session" {
                continue;
            }
            value["session_id"] = session_id.into();
            value["info"]["id"] = session_id.into();
            value["info"]["cwd"] = root.to_str().expect("utf-8 root").into();
            value["info"]["pid"] = child_pid.into();
            value["info"]["agent"] = previous.agent.into();
            value["recovery"]["agent"] = previous.agent.into();
            value["recovery"]["session_id"] = session_id.into();
            value["recovery"]["cwd"] = root.to_str().expect("utf-8 root").into();
            value["runtime"] = serde_json::json!({
                "state": "live",
                "worker_id": worker_id,
                "runtime_id": worker_instance_id,
                "service_id": format!("{session_id}.{GENERATION}"),
                "generation": GENERATION,
                "executable": WORKER_EXECUTABLE,
            });
            // The resume binding is persisted beside the record from the
            // same snapshot of the session's recovery.
            let mut resume = value["recovery"].clone();
            resume["kind"] = "resume".into();
            lines.push(resume.to_string());
            lines.push(value.to_string());
        }
        let data = root.join("data");
        super::create_private_dir(&data);
        let store_path = data.join("metadata.jsonl");
        std::fs::write(&store_path, lines.join("\n") + "\n").expect("write the store");
        std::fs::set_permissions(
            &store_path,
            std::os::unix::fs::PermissionsExt::from_mode(0o600),
        )
        .expect("private store");
        crate::store::migrate_at_startup(&store_path).expect("migrate the store");
        store_path
    }

    /// The upgraded daemon over the same roots as the previous release.
    pub(in super::super) fn upgraded_registry(
        root: &Path,
        store_path: PathBuf,
        previous: &Previous,
        inspector: Arc<dyn ProcessInspector>,
    ) -> SessionRegistry {
        let agents = root.join("agents");
        std::fs::create_dir_all(&agents).expect("agents directory");
        for (name, body) in previous.profiles {
            std::fs::write(agents.join(format!("{name}.toml")), body).expect("write profile");
        }
        SessionRegistry::new_with_inspector(
            SessionRegistryConfig {
                shell_command: hermetic_shell(),
                store_path: Some(store_path),
                agents_dir: Some(agents),
                worker_runtime_root: Some(root.join("runtime/workers")),
                worker_state_root: Some(root.join("state/workers")),
                worker_connect_deadline: Duration::from_millis(300),
                procwatch_poll: Duration::from_mins(1),
                ..SessionRegistryConfig::default()
            },
            inspector,
        )
    }

    pub(in super::super) async fn runtime_state(
        registry: &SessionRegistry,
        id: &SessionId,
    ) -> SessionInfo {
        registry.inspect(id).await.expect("session is listed")
    }

    /// The previous-release shapes a live worker can have been left with:
    /// the migration restores the launch spec of a built-in agent and of a
    /// profile the registry still resolves, and cannot restore it for a
    /// deleted profile or one that no longer declares native resume.
    const SHAPES: [Previous; 5] = [
        Previous {
            generation: "v0.33.0",
            fixture: V0_33_0_STORE,
            agent: "claude",
            profiles: &[],
        },
        Previous {
            generation: "v0.33.1-damaged",
            fixture: V0_33_1_DAMAGED_STORE,
            agent: "claude",
            profiles: &[],
        },
        Previous {
            generation: "v0.33.1-damaged",
            fixture: V0_33_1_DAMAGED_STORE,
            agent: "work",
            profiles: &[("work", "base = \"claude\"\nprogram = \"claude\"\n")],
        },
        Previous {
            generation: "v0.33.1-damaged",
            fixture: V0_33_1_DAMAGED_STORE,
            agent: "deleted-profile",
            profiles: &[],
        },
        Previous {
            generation: "v0.33.1-damaged",
            fixture: V0_33_1_DAMAGED_STORE,
            agent: "no-resume-profile",
            profiles: &[(
                "no-resume-profile",
                "base = \"claude\"\nprogram = \"claude\"\n[resume]\nresumable = false\n",
            )],
        },
    ];

    /// Shows that `registry` serves the adopted session `id`: its screen
    /// shows the PTY, typed input reaches it, and a stop ends it.
    async fn assert_usable(registry: &SessionRegistry, id: &SessionId, label: &str) {
        wait_until(&format!("{label}: the screen shows the PTY"), || async {
            let screen = registry.screen(id).await.ok()?;
            screen
                .visible_lines
                .iter()
                .any(|line| line.contains("ready"))
                .then_some(())
        })
        .await;
        registry
            .input(protocol::SessionInputParams {
                session_id: id.clone(),
                text: "n1-typed-marker".to_owned(),
                wait: None,
            })
            .await
            .unwrap_or_else(|error| panic!("{label}: input is delivered: {error:?}"));
        wait_until(
            &format!("{label}: the typed text reaches the PTY"),
            || async {
                let screen = registry.screen(id).await.ok()?;
                screen
                    .visible_lines
                    .iter()
                    .any(|line| line.contains("n1-typed-marker"))
                    .then_some(())
            },
        )
        .await;
        let stopped = registry
            .stop(id)
            .await
            .unwrap_or_else(|error| panic!("{label}: stop works: {error:?}"));
        assert!(stopped.stopped, "{label}");
        let session = runtime_state(registry, id).await;
        assert_eq!(session.state, protocol::SessionState::Stopped, "{label}");
    }

    #[tokio::test]
    async fn a_live_worker_started_by_the_previous_release_is_adopted_and_usable() {
        let logs = LogCapture::default();
        let _log_guard = logs.install();
        for previous in SHAPES {
            let log_len = logs.text().len();
            let label = format!("{} / {}", previous.generation, previous.agent);
            let root = temp_root();
            let runtime_root = root.join("runtime/workers");
            let session_id = "s-522";
            let worker = spawn_launch_worker(
                &root,
                &runtime_root,
                session_id,
                "worker-n1",
                STORED_REFERENCE,
            )
            .await;
            let store_path = write_previous_store(
                &root,
                &previous,
                session_id,
                "worker-n1",
                worker.worker_instance_id.as_str(),
                worker.child_pid,
            );
            let registry = upgraded_registry(
                &root,
                store_path.clone(),
                &previous,
                Arc::new(RetryInspector::default()),
            );
            drop(worker.controller);

            Box::pin(registry.reconcile_workers())
                .await
                .expect("reconcile after the upgrade");

            let id = SessionId(session_id.to_owned());
            let session = runtime_state(&registry, &id).await;
            let runtime = session.runtime.expect("runtime");
            assert_eq!(
                runtime.state,
                RuntimeState::Live,
                "{label}: adopted as live, not {:?}",
                runtime.loss_reason
            );
            assert_eq!(
                session.native_session_id.as_deref(),
                Some(STORED_REFERENCE),
                "{label}"
            );
            assert_usable(&registry, &id, &label).await;
            // The stop schedules its terminal acknowledgement as a
            // background transaction (see `SessionRegistry::settle_transactions`):
            // wait for it before the store read and `shutdown`, or the
            // acknowledgement can outlive the shutdown bound under load.
            registry.settle_transactions().await;
            assert_eq!(
                Store::new(store_path)
                    .load_sessions()
                    .expect("load store")
                    .into_iter()
                    .find(|record| record.session_id == session_id)
                    .map(|record| record.desired_state),
                Some(crate::store::DesiredState::Stopped),
                "{label}"
            );
            let report = registry.shutdown().await;
            assert!(
                report.is_quiescent(),
                "{label}: {report:?}\nlogs of this shape:\n{}",
                &logs.text()[log_len..]
            );
            worker.server_task.finish().await;
            drop(worker.reporter);
        }
    }

    #[tokio::test]
    async fn a_failed_lost_record_whose_worker_answers_is_adopted_back_to_running() {
        let previous = &SHAPES[0];
        let root = temp_root();
        let runtime_root = root.join("runtime/workers");
        let session_id = "s-1330";
        let worker = spawn_launch_worker(
            &root,
            &runtime_root,
            session_id,
            "worker-n1",
            STORED_REFERENCE,
        )
        .await;
        let store_path = write_previous_store(
            &root,
            previous,
            session_id,
            "worker-n1",
            worker.worker_instance_id.as_str(),
            worker.child_pid,
        );
        // The record a previous start committed for a proven loss.
        let store = Store::new(store_path.clone());
        let mut record = store
            .load_sessions()
            .expect("load store")
            .into_iter()
            .find(|record| record.session_id == session_id)
            .expect("record");
        record.info.state = protocol::SessionState::Failed;
        record.info.ended_at = Some("2026-01-01T00:00:00Z".to_owned());
        record.info.activity = None;
        record.runtime.state = RuntimeState::Lost;
        record.info.runtime = Some(protocol::SessionRuntime {
            state: RuntimeState::Lost,
            runtime_generation: protocol::RuntimeGeneration::new(1),
            worker_id: record.runtime.worker_id.clone(),
            worker_instance_id: record.runtime.worker_instance_id.clone(),
            started_at: None,
            last_connected_at: None,
            loss_reason: Some("runtime_lost".to_owned()),
            exit: Some(protocol::RuntimeExit {
                cause: "oom_kill".to_owned(),
                signal: None,
                code: None,
                oom_killer: None,
                memory_peak_bytes: None,
                ended_at: None,
            }),
            loss_cause: Some("user_manager_lost".to_owned()),
            generation_recorded: None,
        });
        store.record_session(&record).expect("store failed+lost");
        let registry = upgraded_registry(
            &root,
            store_path,
            previous,
            Arc::new(RetryInspector::default()),
        );
        drop(worker.controller);

        Box::pin(registry.reconcile_workers())
            .await
            .expect("reconcile");

        let session = runtime_state(&registry, &SessionId(session_id.to_owned())).await;
        let runtime = session.runtime.expect("runtime");
        assert_eq!(
            runtime.state,
            RuntimeState::Live,
            "{:?}",
            runtime.loss_reason
        );
        assert_eq!(runtime.loss_reason, None);
        assert_eq!(runtime.exit, None, "a live runtime carries no exit");
        assert_eq!(
            runtime.loss_cause, None,
            "a live runtime carries no loss cause"
        );
        assert_eq!(session.state, protocol::SessionState::Running);
        assert_eq!(session.ended_at, None, "a running session has not ended");
        worker.server_task.abort();
        drop(worker.reporter);
    }

    #[tokio::test]
    async fn a_recovery_whose_previous_worker_still_answers_is_an_unproven_loss() {
        let previous = &SHAPES[0];
        let root = temp_root();
        let runtime_root = root.join("runtime/workers");
        let session_id = "s-1333";
        let worker = spawn_launch_worker(
            &root,
            &runtime_root,
            session_id,
            "worker-n1",
            STORED_REFERENCE,
        )
        .await;
        let store_path = write_previous_store(
            &root,
            previous,
            session_id,
            "worker-n1",
            worker.worker_instance_id.as_str(),
            worker.child_pid,
        );
        let store = Store::new(store_path.clone());
        let mut record = store
            .load_sessions()
            .expect("load store")
            .into_iter()
            .find(|record| record.session_id == session_id)
            .expect("record");
        record.info.activity = Some(protocol::AgentActivity::Working);
        record.transaction = Some(crate::store::SessionTransaction {
            id: "recover-1".to_owned(),
            kind: crate::store::TransactionKind::Recover,
            phase: "requested".to_owned(),
            previous_worker_id: Some("worker-n1".to_owned()),
            previous_worker_instance_id: None,
            daemon_instance_id: None,
        });
        store.record_session(&record).expect("store recovery");
        let registry = upgraded_registry(
            &root,
            store_path,
            previous,
            Arc::new(RetryInspector::default()),
        );
        drop(worker.controller);

        Box::pin(registry.reconcile_workers())
            .await
            .expect("reconcile");

        let session = runtime_state(&registry, &SessionId(session_id.to_owned())).await;
        let runtime = session.runtime.as_ref().expect("runtime");
        assert_eq!(runtime.state, RuntimeState::Lost);
        assert_eq!(
            runtime.loss_reason.as_deref(),
            Some(super::super::WORKER_GENERATION_NOT_ADVANCED)
        );
        assert_eq!(
            session.state,
            protocol::SessionState::Running,
            "the previous worker still answers, so nothing proves the end"
        );
        assert_eq!(
            session.ended_at, None,
            "an unproven loss has not ended the session"
        );
        assert_eq!(session.activity, None);
        worker.server_task.abort();
        drop(worker.reporter);
    }

    /// Reconciles the stored record of an answering worker whose snapshot
    /// is reshaped by `reshape`, and returns the session afterwards.
    async fn reconcile_reshaped_snapshot(
        session_id: &str,
        reshape: impl FnOnce(&mut pohunek_worker_protocol::InspectSnapshot),
    ) -> protocol::SessionInfo {
        let previous = &SHAPES[0];
        let root = temp_root();
        let runtime_root = root.join("runtime/workers");
        let worker = spawn_launch_worker(
            &root,
            &runtime_root,
            session_id,
            "worker-n1",
            STORED_REFERENCE,
        )
        .await;
        let store_path = write_previous_store(
            &root,
            previous,
            session_id,
            "worker-n1",
            worker.worker_instance_id.as_str(),
            worker.child_pid,
        );
        let store = Store::new(store_path.clone());
        let mut record = store
            .load_sessions()
            .expect("load store")
            .into_iter()
            .find(|record| record.session_id == session_id)
            .expect("record");
        record.info.activity = Some(protocol::AgentActivity::Working);
        store.record_session(&record).expect("store working record");
        let registry = upgraded_registry(
            &root,
            store_path,
            previous,
            Arc::new(RetryInspector::default()),
        );
        let mut snapshot = worker.controller.inspect().await.expect("inspect");
        reshape(&mut snapshot);

        let _pending = Box::pin(registry.reconcile_record(
            record,
            Some((worker.controller.clone(), snapshot)),
            false,
        ))
        .await;

        let info = registry
            .inspect(&SessionId(session_id.to_owned()))
            .await
            .expect("inspect");
        worker.server_task.abort();
        drop(worker.reporter);
        info
    }

    #[tokio::test]
    async fn an_answering_worker_that_is_stopping_or_faulted_is_an_unproven_loss() {
        use pohunek_worker_protocol::RuntimePhase;
        for (id, phase) in [
            ("s-1334", RuntimePhase::Stopping),
            ("s-1335", RuntimePhase::Faulted),
        ] {
            let info = reconcile_reshaped_snapshot(id, |snapshot| snapshot.phase = phase).await;

            let runtime = info.runtime.as_ref().expect("runtime");
            assert_eq!(runtime.state, RuntimeState::Lost, "{phase:?}");
            assert_eq!(
                runtime.loss_reason.as_deref(),
                Some("worker_runtime_terminal")
            );
            assert_eq!(
                info.state,
                protocol::SessionState::Running,
                "{phase:?}: the worker still answers, so nothing proves the end"
            );
            assert_eq!(info.activity, None, "{phase:?}");
        }
    }

    #[tokio::test]
    async fn a_missing_child_ends_the_session_only_once_the_worker_has_started() {
        use pohunek_worker_protocol::RuntimePhase;
        let starting = reconcile_reshaped_snapshot("s-1336", |snapshot| {
            snapshot.phase = RuntimePhase::Starting;
            snapshot.child_process = None;
        })
        .await;
        assert_eq!(
            starting.runtime.as_ref().map(|runtime| runtime.state),
            Some(RuntimeState::Lost)
        );
        assert_eq!(
            starting.state,
            protocol::SessionState::Running,
            "a starting worker has not spawned its child yet"
        );
        assert_eq!(starting.activity, None);

        let running = reconcile_reshaped_snapshot("s-1337", |snapshot| {
            snapshot.child_process = None;
        })
        .await;
        let runtime = running.runtime.as_ref().expect("runtime");
        assert_eq!(runtime.state, RuntimeState::Lost);
        assert_eq!(runtime.loss_reason.as_deref(), Some("worker_child_missing"));
        assert_eq!(running.state, protocol::SessionState::Failed);
        assert_eq!(running.activity, None);
    }

    #[tokio::test]
    async fn a_contradicting_launch_reference_still_conflicts() {
        let logs = crate::runtime::lifecycle::tests::LogCapture::default();
        let _subscriber = logs.install();
        let previous = Previous {
            generation: "v0.33.1-damaged",
            fixture: V0_33_1_DAMAGED_STORE,
            agent: "deleted-profile",
            profiles: &[],
        };
        let root = temp_root();
        let runtime_root = root.join("runtime/workers");
        let worker = spawn_launch_worker(
            &root,
            &runtime_root,
            "s-522",
            "worker-n1",
            "native-contradicts-the-stored-one",
        )
        .await;
        let store_path = write_previous_store(
            &root,
            &previous,
            "s-522",
            "worker-n1",
            worker.worker_instance_id.as_str(),
            worker.child_pid,
        );
        let registry = upgraded_registry(
            &root,
            store_path,
            &previous,
            Arc::new(RetryInspector::default()),
        );
        drop(worker.controller);

        Box::pin(registry.reconcile_workers())
            .await
            .expect("reconcile after the upgrade");

        let runtime = runtime_state(&registry, &SessionId("s-522".to_owned()))
            .await
            .runtime
            .expect("runtime");
        assert_eq!(runtime.state, RuntimeState::Conflict);
        assert_eq!(
            runtime.loss_reason.as_deref(),
            Some("launch_identity_reference_mismatch")
        );
        let classified = super::warn_lines(&logs, "s-522")
            .into_iter()
            .filter(|line| {
                line.contains("worker_id=worker-n1 ")
                    && line.contains("reason=launch_identity_reference_mismatch")
            })
            .count();
        assert_eq!(classified, 1, "{}", logs.text());
        worker.server_task.abort();
    }
}

/// The codes of the scoped at-risk verdicts of `before` that `after`, the
/// preflight over the state startup reconciliation left behind, still lists
/// at risk for the same session.
///
/// A verdict the startup settled is no longer listed and needs no scope. A
/// verdict that stays must carry the identical scope, or an acceptance
/// recorded before the upgrade would never match the verdict it covers.
fn scoped_verdicts_staying_at_risk(
    label: &str,
    before: &pohunek_service_config::preflight::PreflightReport,
    after: &pohunek_service_config::preflight::PreflightReport,
) -> std::collections::BTreeSet<String> {
    let mut staying = std::collections::BTreeSet::new();
    for verdict in before
        .at_risk()
        .filter(|verdict| verdict.acceptance_scope.is_some())
    {
        let still: Vec<_> = after
            .at_risk()
            .filter(|later| later.session_id == verdict.session_id)
            .collect();
        if still.is_empty() {
            continue;
        }
        assert!(
                still
                    .iter()
                    .any(|later| later.acceptance_scope == verdict.acceptance_scope),
                "{label}: the scope of {verdict:?} must survive startup, but the session is now {still:?}"
            );
        staying.insert(verdict.code.clone());
    }
    staying
}

/// What startup reconciliation does with one worker and record, against
/// what the upgrade preflight says about the same files.
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is one independent column of the case table"
)]
#[derive(Clone, Copy)]
struct Differential {
    name: &'static str,
    /// Whether the worker is initialized; an uninitialized one is still in
    /// its `bootstrap` phase.
    initialized: bool,
    edit_record: fn(&mut SessionRecord),
    edit_journal: fn(&mut serde_json::Value),
    /// Damages the store file after the record is written.
    damage_store: fn(&Path),
    /// Replaces the journal file with these bytes instead of editing it.
    journal_bytes: Option<&'static [u8]>,
    /// Whether the worker runs a `claude` agent that reported its active
    /// identity, so its journal carries one.
    reports_identity: bool,
    /// Whether the preflight must call the session adoptable.
    preflight_adoptable: bool,
    /// Whether reconciliation adopts the worker live.
    reconcile_live: bool,
}

fn untouched_record(_: &mut SessionRecord) {}

/// Rebinds the record to the `claude` runtime, which the official package
/// serves.
fn claude_record(record: &mut SessionRecord) {
    record.info.agent = "claude".to_owned();
    record.info.agent_base = RuntimeRef::claude();
    let recovery = record.recovery.as_mut().expect("recovery binding");
    recovery.agent = "claude".to_owned();
    recovery.agent_base = RuntimeRef::claude();
}

/// Rebinds the record to a runtime no definition backs.
fn unreadable_runtime_record(record: &mut SessionRecord) {
    let unknown = RuntimeRef::from_wire("acme-agent");
    record.info.agent = "acme-agent".to_owned();
    record.info.agent_base = unknown.clone();
    let recovery = record.recovery.as_mut().expect("recovery binding");
    recovery.agent = "acme-agent".to_owned();
    recovery.agent_base = unknown;
}

/// Drops the hook schema id the worker journaled.
fn without_schema(journal: &mut serde_json::Value) {
    journal
        .as_object_mut()
        .expect("journal object")
        .remove("hook_schema");
}

/// Cuts the store file in the middle of its only line.
fn truncate_store(path: &Path) {
    let body = std::fs::read_to_string(path).expect("read store");
    std::fs::write(path, &body[..body.len() / 2]).expect("truncate store");
}
fn untouched_journal(_: &mut serde_json::Value) {}

/// The runtime registry of the official packages installed in `plugins_dir`.
fn installed_runtimes(plugins_dir: &Path) -> crate::agent::host::RuntimeHost {
    crate::agent::host::RuntimeHost::with_packages(
        crate::agent::host::BuiltinSource::from_host_environment(),
        crate::agent::host::PackageSource::new(
            crate::agent::host::PackageStore::open(plugins_dir).expect("the plugin root opens"),
        ),
    )
    .expect("the runtime host builds")
}

/// Writes a release `runtime/` directory for `runtimes`, as the release build
/// does: the official archives under `packages/` and a catalog listing them,
/// signed by a throwaway key. Returns the anchor trust of that key.
fn write_test_release(release: &Path, runtimes: &[&str]) -> CatalogTrust {
    use package::{build_archive, read_archive, CatalogEntry, Limits};
    use pohunek_test_support::catalog::{
        attestations_for, catalog_of, host_platform, root_of, signed, test_key, ANY_CORE,
        RUNTIME_API, WINDOW_END, WINDOW_START,
    };

    let key = test_key();
    let packages = release.join("packages");
    std::fs::create_dir_all(&packages).expect("create the release packages directory");
    let entries: Vec<CatalogEntry> = runtimes
        .iter()
        .map(|runtime| {
            let archive_entries = crate::agent::host::fixture::official_package_entries(runtime);
            let bytes = build_archive(&archive_entries, &Limits::DEFAULT)
                .expect("the official archive builds");
            let digest = read_archive(&bytes, &Limits::DEFAULT)
                .expect("the official archive reads")
                .digest()
                .clone();
            std::fs::write(packages.join(format!("{runtime}.tar.zst")), &bytes)
                .expect("write the release package archive");
            let definition = crate::agent::host::definition_from_archive(&archive_entries, &digest)
                .expect("the official package parses");
            let protocol::BindingProvenance::Package { package, .. } =
                definition.binding().provenance.clone()
            else {
                panic!("the {runtime} package has package provenance");
            };
            CatalogEntry {
                package_id: package.id,
                runtime_id: protocol::RuntimeId::parse(runtime).expect("runtime id"),
                version: package.version,
                digest,
                runtime_api: RUNTIME_API,
                platforms: vec![host_platform()],
                attestations: attestations_for(&[host_platform()]),
                core: ANY_CORE.to_owned(),
            }
        })
        .collect();
    std::fs::write(
        release.join("runtime-catalog.json"),
        signed(&key, catalog_of(1, WINDOW_END, entries)),
    )
    .expect("write the release catalog");
    CatalogTrust::Loaded(
        crate::session::HostTrustAnchor::new(
            vec![root_of(&key, WINDOW_START, WINDOW_END)],
            Vec::new(),
        )
        .expect("the throwaway trust anchor"),
    )
}

/// The launch pin of a session launched from the built-in `claude` of a
/// v0.34 daemon, bound to the package id the official package declares.
fn built_in_claude_pin() -> crate::agent::host::LaunchPin {
    let package = crate::agent::host::fixture::official_package_identity("claude").0;
    let binding = serde_json::json!({
        "runtime_id": "claude",
        "provenance": {
            "kind": "builtin",
            "package": {"id": package, "version": "1.0.0"},
            "descriptor_digest": "sha256:1111111111111111111111111111111111111111111111111111111111111111",
        },
    });
    crate::agent::host::LaunchPin::Pinned(Box::new(
        serde_json::from_value(binding).expect("the built-in launch binding"),
    ))
}

/// The preflight is never more optimistic than reconciliation: it calls a
/// session adoptable only when startup adopts its worker live. Each case
/// runs the real reconcile over a real in-process worker, so a rule added
/// to one side and not the other fails here.
///
/// Each case runs twice. The first form judges the installed official
/// packages. The second form judges a host with no package installed, where
/// the release `runtime/` holds the claude package: the preflight with that
/// plan is checked against reconciliation after the real release apply.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one table drives every case through the same real worker fixture"
)]
async fn the_upgrade_preflight_is_never_more_optimistic_than_reconciliation() {
    use super::upgrade_preflight::{run, run_with, PreflightInputs};
    use pohunek_service_config::preflight::Verdict;

    let cases = [
        Differential {
            name: "an intact initialized worker",
            initialized: true,
            edit_record: untouched_record,
            edit_journal: untouched_journal,
            damage_store: |_| {},
            journal_bytes: None,
            reports_identity: false,
            preflight_adoptable: true,
            reconcile_live: true,
        },
        Differential {
            name: "a record bound to another runtime instance",
            initialized: true,
            edit_record: |record| {
                record.runtime.worker_instance_id = Some("other-instance".to_owned());
            },
            edit_journal: untouched_journal,
            damage_store: |_| {},
            journal_bytes: None,
            reports_identity: false,
            preflight_adoptable: false,
            reconcile_live: false,
        },
        Differential {
            name: "a record bound to another worker",
            initialized: true,
            edit_record: |record| record.runtime.worker_id = Some("other-worker".to_owned()),
            edit_journal: untouched_journal,
            damage_store: |_| {},
            journal_bytes: None,
            reports_identity: false,
            preflight_adoptable: false,
            reconcile_live: false,
        },
        Differential {
            name: "a record without a worker generation",
            initialized: true,
            edit_record: |record| {
                record.runtime.service_id = None;
                record.runtime.generation = None;
                record.runtime.executable = None;
            },
            edit_journal: untouched_journal,
            damage_store: |_| {},
            journal_bytes: None,
            reports_identity: false,
            preflight_adoptable: false,
            reconcile_live: false,
        },
        Differential {
            name: "a recovery that waits for another worker",
            initialized: true,
            edit_record: |record| {
                record.transaction = Some(crate::store::SessionTransaction {
                    id: "recover-diff".to_owned(),
                    kind: crate::store::TransactionKind::Recover,
                    phase: "starting".to_owned(),
                    previous_worker_id: Some(DIFFERENTIAL_WORKER.to_owned()),
                    previous_worker_instance_id: None,
                    daemon_instance_id: None,
                });
            },
            edit_journal: untouched_journal,
            damage_store: |_| {},
            journal_bytes: None,
            reports_identity: false,
            preflight_adoptable: false,
            reconcile_live: false,
        },
        Differential {
            name: "a worker that never initialized",
            initialized: false,
            edit_record: |record| record.runtime.worker_instance_id = None,
            edit_journal: untouched_journal,
            damage_store: |_| {},
            journal_bytes: None,
            reports_identity: false,
            preflight_adoptable: false,
            reconcile_live: false,
        },
        Differential {
            name: "a stop intent the new daemon finishes",
            initialized: true,
            edit_record: |record| record.desired_state = DesiredState::Stopped,
            edit_journal: untouched_journal,
            damage_store: |_| {},
            journal_bytes: None,
            reports_identity: false,
            preflight_adoptable: true,
            reconcile_live: false,
        },
        Differential {
            name: "a removal intent the new daemon finishes",
            initialized: true,
            edit_record: |record| record.desired_state = DesiredState::Removed,
            edit_journal: untouched_journal,
            damage_store: |_| {},
            journal_bytes: None,
            reports_identity: false,
            preflight_adoptable: true,
            reconcile_live: false,
        },
        Differential {
            name: "a create whose initial input was never delivered",
            initialized: true,
            edit_record: |record| {
                record.transaction = Some(crate::store::SessionTransaction {
                    id: "create-diff".to_owned(),
                    kind: crate::store::TransactionKind::Create,
                    phase: crate::store::INITIAL_INPUT_PHASE.to_owned(),
                    previous_worker_id: None,
                    previous_worker_instance_id: None,
                    daemon_instance_id: Some("previous-daemon".to_owned()),
                });
            },
            edit_journal: untouched_journal,
            damage_store: |_| {},
            journal_bytes: None,
            reports_identity: false,
            preflight_adoptable: false,
            reconcile_live: false,
        },
        Differential {
            name: "a worker journal that cannot be read",
            initialized: true,
            edit_record: untouched_record,
            edit_journal: untouched_journal,
            damage_store: |_| {},
            journal_bytes: Some(b"not json"),
            reports_identity: false,
            preflight_adoptable: false,
            reconcile_live: false,
        },
        Differential {
            name: "a worker journal of an unsupported schema",
            initialized: true,
            edit_record: untouched_record,
            edit_journal: |journal| journal["schema_version"] = serde_json::json!(3),
            damage_store: |_| {},
            journal_bytes: None,
            reports_identity: false,
            preflight_adoptable: false,
            reconcile_live: false,
        },
        Differential {
            name: "a store line damaged beyond loading",
            initialized: true,
            edit_record: untouched_record,
            edit_journal: untouched_journal,
            damage_store: truncate_store,
            journal_bytes: None,
            reports_identity: false,
            preflight_adoptable: false,
            reconcile_live: false,
        },
        Differential {
            name: "a damaged store line and an unreadable journal",
            initialized: true,
            edit_record: untouched_record,
            edit_journal: untouched_journal,
            damage_store: truncate_store,
            journal_bytes: Some(b"not json"),
            reports_identity: false,
            preflight_adoptable: false,
            reconcile_live: false,
        },
        Differential {
            name: "an official runtime that reported its active identity",
            initialized: true,
            edit_record: claude_record,
            edit_journal: untouched_journal,
            damage_store: |_| {},
            journal_bytes: None,
            reports_identity: true,
            preflight_adoptable: true,
            reconcile_live: true,
        },
        // A worker that journals no schema is validated with the schema its
        // runtime declares.
        Differential {
            name: "an official runtime whose journal carries no hook schema",
            initialized: true,
            edit_record: claude_record,
            edit_journal: without_schema,
            damage_store: |_| {},
            journal_bytes: None,
            reports_identity: true,
            preflight_adoptable: true,
            reconcile_live: true,
        },
        // The definition of an unresolvable runtime cannot supply a schema;
        // reconciliation still holds the live worker's own.
        Differential {
            name: "a runtime whose definition cannot be read and a journal without a schema",
            initialized: true,
            edit_record: unreadable_runtime_record,
            edit_journal: without_schema,
            damage_store: |_| {},
            journal_bytes: None,
            reports_identity: true,
            preflight_adoptable: false,
            reconcile_live: true,
        },
        // The preflight reads the journal only; reconciliation asks the
        // live worker, so it stays more pessimistic here.
        Differential {
            name: "a launch identity process outside the PTY tree",
            initialized: true,
            edit_record: untouched_record,
            edit_journal: |journal| {
                let parent = std::os::unix::process::parent_id();
                let identity = crate::procwatch::HostInspector::new()
                    .identity(parent)
                    .expect("inspect the parent")
                    .expect("the parent runs");
                journal["launch_identity"] = serde_json::json!({
                    "provider": "shell",
                    "process": {
                        "pid": identity.pid,
                        "process_group": 0,
                        "start_identity": identity.start_identity.get().to_string(),
                    },
                    "reference_kind": "id",
                    "native_reference": "native-diff",
                });
            },
            damage_store: |_| {},
            journal_bytes: None,
            reports_identity: false,
            preflight_adoptable: false,
            reconcile_live: true,
        },
        Differential {
            name: "a journal whose protocol range this daemon cannot serve",
            initialized: true,
            edit_record: untouched_record,
            edit_journal: |journal| {
                journal["protocol_minimum"] = serde_json::json!(1);
                journal["protocol_maximum"] = serde_json::json!(2);
            },
            damage_store: |_| {},
            journal_bytes: None,
            reports_identity: false,
            preflight_adoptable: false,
            reconcile_live: true,
        },
    ];

    let mut staying = std::collections::BTreeSet::new();
    for (with_plan, case) in cases
        .into_iter()
        .flat_map(|case| [(false, case), (true, case)])
    {
        let form = if with_plan {
            "with the release plan"
        } else {
            "installed"
        };
        let root = temp_root();
        let runtime_root = root.join("runtime/workers");
        let session_id = DIFFERENTIAL_SESSION;
        let (instance, child_pid, controller, task) = if case.reports_identity {
            let (script, reporters) = identity_reporters(&root, &["agent"]);
            let command = format!(
                "{} printf ready; while :; do sleep 1; done",
                reporters[0].launch(&script)
            );
            let launch = LaunchIdentity {
                agent: "claude".to_owned(),
                agent_base: "claude".to_owned(),
                reference_kind: None,
            };
            let (controller, instance, child_pid, task) = spawn_initialized_worker_with_launch(
                &root,
                &runtime_root,
                session_id,
                DIFFERENTIAL_WORKER,
                launch,
                PathBuf::from("/bin/sh"),
                command,
            )
            .await;
            wait_for_directory(&reporters[0].inbox).await;
            let child = controller
                .inspect()
                .await
                .expect("inspect initialized worker")
                .child_process
                .expect("worker child identity");
            let expires_at = (OffsetDateTime::now_utc() + time::Duration::seconds(30))
                .format(&Rfc3339)
                .expect("format identity expiry");
            assert!(
                send_identity_hook_from(
                    &reporters[0],
                    serde_json::json!({
                        "type": "identity_report",
                        "runtime_id": instance.as_str(),
                        "provider": "claude",
                        "pid": child.pid,
                        "start_identity": child.start_identity,
                        "sequence": 1,
                        "expires_at": expires_at,
                        "reference_kind": null,
                        "native_reference": null
                    }),
                )
                .await,
                "the worker accepts a report from inside the managed PTY"
            );
            (Some(instance), child_pid, Some(controller), task)
        } else if case.initialized {
            let (controller, instance, child_pid, task) =
                spawn_initialized_worker(&root, &runtime_root, session_id, DIFFERENTIAL_WORKER)
                    .await;
            (Some(instance), child_pid, Some(controller), task)
        } else {
            let (_socket, task) = spawn_uninitialized_worker(
                &root,
                &runtime_root,
                session_id,
                session_id,
                DIFFERENTIAL_WORKER,
            )
            .await;
            (None, 0, None, task)
        };
        // The PTY root while it is known to run, so teardown signals it
        // only while its PID still names it.
        let pty_root = (child_pid != 0)
            .then(|| {
                crate::procwatch::HostInspector::new()
                    .identity(child_pid)
                    .ok()
                    .flatten()
            })
            .flatten();
        let state_root = root.join("state/workers");
        for private in [
            root.join("state"),
            state_root.clone(),
            state_root.join(session_id),
        ] {
            std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700))
                .expect("private journal directories");
        }
        // The preflight and reconciliation serve the same runtimes: the
        // built-ins and the official packages of one plugin root.
        let plugins_dir = root.join("state/plugins");
        let release = root.join("release/runtime");
        let agents = root.join("agents");
        let launch = LaunchEnvironment::new(
            pohunek_worker_protocol::DEFAULT_ENVIRONMENT_ALLOWLIST
                .iter()
                .map(|pattern| (*pattern).to_owned())
                .collect(),
            EnvironmentSource::fixed([(
                std::ffi::OsString::from("HOME"),
                root.join("home").into_os_string(),
            )]),
        );
        let release_trust = if with_plan {
            std::fs::create_dir_all(&agents).expect("the agents directory");
            Some(write_test_release(&release, &["claude"]))
        } else {
            crate::agent::host::fixture::install_official_packages(&plugins_dir);
            None
        };

        let mut record = identity_record();
        record.session_id = session_id.to_owned();
        record.info.id = SessionId(session_id.to_owned());
        record.info.agent = "shell".to_owned();
        record.info.agent_base = RuntimeRef::shell();
        record.info.cwd = root.clone();
        record.info.pid = child_pid;
        let info_runtime = record.info.runtime.as_mut().expect("runtime info");
        info_runtime.worker_id = Some(DIFFERENTIAL_WORKER.to_owned());
        info_runtime.worker_instance_id = instance.as_ref().map(ToString::to_string);
        record.runtime.worker_id = Some(DIFFERENTIAL_WORKER.to_owned());
        record.runtime.worker_instance_id = instance.as_ref().map(ToString::to_string);
        let recovery = record.recovery.as_mut().expect("recovery binding");
        recovery.session_id = session_id.to_owned();
        recovery.agent = "shell".to_owned();
        recovery.agent_base = RuntimeRef::shell();
        recovery.cwd = root.clone();
        recovery.program = "/bin/sh".to_owned();
        recovery.args = vec!["-c".to_owned(), "sleep 30".to_owned()];
        bind_test_generation(&mut record);
        (case.edit_record)(&mut record);
        if record.info.agent_base == RuntimeRef::claude() {
            // A Claude session pins the package it was launched from, or,
            // before the release step, the built-in it was launched from.
            let pin = if with_plan {
                built_in_claude_pin()
            } else {
                let claude = installed_runtimes(&plugins_dir)
                    .resolve_id(&protocol::RuntimeId::claude())
                    .expect("the official Claude package is served");
                crate::agent::host::LaunchPin::of(&claude)
            };
            record
                .recovery
                .as_mut()
                .expect("recovery binding")
                .launch_binding = pin;
        }
        let store_path = root.join("data/metadata.jsonl");
        Store::new(store_path.clone())
            .record_session(&record)
            .expect("persist logical record");
        let journal_path = state_root
            .join(session_id)
            .join(format!("{DIFFERENTIAL_WORKER}.json"));
        (case.damage_store)(&store_path);
        if let Some(bytes) = case.journal_bytes {
            std::fs::write(&journal_path, bytes).expect("damage journal");
        } else {
            let mut journal: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&journal_path).expect("read journal"))
                    .expect("journal json");
            (case.edit_journal)(&mut journal);
            std::fs::write(&journal_path, journal.to_string()).expect("write journal");
        }

        let inputs = PreflightInputs {
            store_path: store_path.clone(),
            worker_state_root: state_root.clone(),
            plugins_dir: plugins_dir.clone(),
        };
        let inspector = crate::procwatch::HostInspector::new();
        let report = match &release_trust {
            Some(trust) => run_with(
                &inputs,
                &PreflightOptions {
                    probe_budget: PROBE_BUDGET,
                    probe_clock: crate::capabilities::ProbeClock::default(),
                    entry: std::time::Instant::now(),
                    release: Some(ReleaseInputs {
                        release_dir: release.clone(),
                        catalog_trust: trust.clone(),
                    }),
                    profiles_dir: Some(agents.clone()),
                    host_state_dir: None,
                    launch: Ok(launch.clone()),
                },
                &inspector,
            ),
            None => run(&inputs, &inspector),
        };
        let verdict = report
            .sessions
            .iter()
            .find(|session| session.session_id == session_id)
            .map(|session| session.verdict);
        // The worker serves one controller at a time.
        drop(controller);
        if let Some(trust) = &release_trust {
            // A store the plan cannot read leaves nothing to apply, and
            // reconciliation then judges that store as it is.
            if let Ok(applied) = ensure_official_runtimes(&EnsureInputs {
                store_path: store_path.clone(),
                plugins_dir: plugins_dir.clone(),
                profiles_dir: agents.clone(),
                release_dir: release.clone(),
                catalog_trust: trust.clone(),
                dry_run: false,
                daemon_version: crate::DAEMON_VERSION.to_owned(),
                environment: Ok(launch.clone()),
                accepted_gaps: Vec::new(),
                requested: Vec::new(),
            }) {
                assert!(
                    applied.refusals.is_empty(),
                    "{} ({form}): {:?}",
                    case.name,
                    applied.refusals
                );
            }
        }
        if with_plan
            && verdict == Some(Verdict::Adoptable)
            && record.info.agent_base == RuntimeRef::claude()
        {
            // The adoptable verdict claims resume will work, so the runtime
            // the session's pin names is served once the release step ran.
            let recovery = record.recovery.as_ref().expect("recovery binding");
            installed_runtimes(&plugins_dir)
                .resolve_pinned(&recovery.agent_base, &recovery.launch_binding)
                .unwrap_or_else(|error| panic!("{} (with the release plan): {error:?}", case.name));
        }
        let runtimes = installed_runtimes(&plugins_dir);
        let registry = SessionRegistry::new_with_runtimes(
            SessionRegistryConfig {
                shell_command: hermetic_shell(),
                store_path: Some(store_path),
                worker_runtime_root: Some(runtime_root.clone()),
                worker_state_root: Some(state_root),
                worker_connect_deadline: Duration::from_millis(300),
                procwatch_poll: Duration::from_secs(60),
                ..SessionRegistryConfig::default()
            },
            runtimes,
        );
        Box::pin(registry.reconcile_workers())
            .await
            .expect("reconcile");
        let reconciled = registry
            .inspect(&SessionId(session_id.to_owned()))
            .await
            .ok();
        staying.extend(scoped_verdicts_staying_at_risk(
            &format!("{} ({form})", case.name),
            &report,
            &run(&inputs, &inspector),
        ));
        let runtime = reconciled.as_ref().and_then(|info| info.runtime.clone());
        let live = runtime
            .as_ref()
            .is_some_and(|runtime| runtime.state == RuntimeState::Live);
        if let Some(entry) = registry
            .inner
            .sessions
            .lock()
            .await
            .get(&SessionId(session_id.to_owned()))
        {
            entry.procwatch_cancel.cancel();
        }
        if child_pid != 0 {
            end_worker_runtime(
                pty_root,
                &journal_path,
                &runtime_root
                    .join(session_id)
                    .join(pohunek_paths::WORKER_SOCKET_NAME),
                session_id,
            )
            .await;
        }
        // The registry's exit watch, acknowledgement and retries write
        // through the fixture directories, so they stop before the worker
        // and before the case's root drops.
        assert!(
            registry.shutdown().await.is_quiescent(),
            "{} ({form}): registry shutdown",
            case.name
        );
        task.finish().await;

        let adoptable = verdict == Some(Verdict::Adoptable);
        assert_eq!(
            live, case.reconcile_live,
            "{} ({form}): reconcile",
            case.name
        );
        assert_eq!(
            adoptable, case.preflight_adoptable,
            "{} ({form}): preflight {:?}",
            case.name, report.sessions
        );
        if record.desired_state == DesiredState::Running {
            assert!(
                    !adoptable || live,
                    "{} ({form}): the preflight must not call adoptable what reconciliation does not adopt",
                    case.name
                );
            assert!(
                live || report.at_risk().count() > 0,
                "{} ({form}): a session reconciliation does not adopt must be listed at risk: {:?}",
                case.name,
                report
            );
        } else {
            // Finishing the owner's intent is expected, so adoptable here
            // means the requested stop or removal remains safe to finish.
            let intent = report
                .sessions
                .iter()
                .find(|session| session.session_id == session_id)
                .expect("the requested intent is judged");
            assert_eq!(
                intent.code,
                pohunek_service_config::preflight::CODE_INTENT_FINISHED
            );
            assert!(!live, "{} ({form}): the requested runtime ends", case.name);
            match record.desired_state {
                DesiredState::Stopped => {
                    let stopped = reconciled
                        .as_ref()
                        .expect("the stopped session is retained");
                    assert_eq!(
                        stopped.state,
                        SessionState::Stopped,
                        "{} ({form})",
                        case.name
                    );
                    assert_eq!(
                        runtime.as_ref().map(|runtime| runtime.state),
                        Some(RuntimeState::Terminal),
                        "{} ({form})",
                        case.name
                    );
                }
                DesiredState::Removed => assert!(
                    reconciled.is_none(),
                    "{} ({form}): removal finishes",
                    case.name
                ),
                DesiredState::Running => {
                    unreachable!("running records use adoption assertions")
                }
            }
            assert_eq!(
                report.at_risk().count(),
                0,
                "{} ({form}): {report:?}",
                case.name
            );
        }
    }

    // The cases above must have kept scoped verdicts at risk across
    // startup, or the scope check would pass for want of any.
    for code in [
        pohunek_service_config::preflight::CODE_RUNTIME_IDENTITY_MISMATCH,
        pohunek_service_config::preflight::CODE_GENERATION_MISSING,
        pohunek_service_config::preflight::CODE_JOURNAL_UNREADABLE,
        pohunek_service_config::preflight::CODE_JOURNAL_SCHEMA_UNSUPPORTED,
        pohunek_service_config::preflight::CODE_PROTOCOL_INCOMPATIBLE,
    ] {
        assert!(
            staying.contains(code),
            "{code} never stayed at risk: {staying:?}"
        );
    }
}

/// A process table that cannot be read never makes a session adoptable.
#[tokio::test]
async fn the_upgrade_preflight_fails_closed_when_identity_processes_cannot_be_inspected() {
    use super::upgrade_preflight::{run, PreflightInputs};
    use pohunek_service_config::preflight::Verdict;

    let root = temp_root();
    let runtime_root = root.join("runtime/workers");
    let session_id = DIFFERENTIAL_SESSION;
    let (_controller, instance, child_pid, task) =
        spawn_initialized_worker(&root, &runtime_root, session_id, DIFFERENTIAL_WORKER).await;
    let state_root = root.join("state/workers");
    for private in [
        root.join("state"),
        state_root.clone(),
        state_root.join(session_id),
    ] {
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700))
            .expect("private journal directories");
    }
    let mut record = identity_record();
    record.session_id = session_id.to_owned();
    record.info.id = SessionId(session_id.to_owned());
    record.info.agent = "shell".to_owned();
    record.info.agent_base = RuntimeRef::shell();
    record.info.pid = child_pid;
    record.runtime.worker_id = Some(DIFFERENTIAL_WORKER.to_owned());
    record.runtime.worker_instance_id = Some(instance.to_string());
    let recovery = record.recovery.as_mut().expect("recovery binding");
    recovery.session_id = session_id.to_owned();
    recovery.agent = "shell".to_owned();
    recovery.agent_base = RuntimeRef::shell();
    bind_test_generation(&mut record);
    let store_path = root.join("data/metadata.jsonl");
    Store::new(store_path.clone())
        .record_session(&record)
        .expect("persist record");
    let journal_path = state_root
        .join(session_id)
        .join(format!("{DIFFERENTIAL_WORKER}.json"));
    let mut journal: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&journal_path).expect("read journal"))
            .expect("journal json");
    // The launch process is the PTY root itself, so a readable table passes.
    journal["launch_identity"] = serde_json::json!({
        "provider": "shell",
        "process": journal["child"].clone(),
        "reference_kind": "id",
        "native_reference": "native-diff",
    });
    std::fs::write(&journal_path, journal.to_string()).expect("write journal");
    let inputs = PreflightInputs {
        store_path,
        worker_state_root: state_root,
        plugins_dir: root.join("state/plugins"),
    };
    let verdict = |inspector: &dyn ProcessInspector| {
        run(&inputs, inspector)
            .sessions
            .into_iter()
            .find(|session| session.session_id == session_id)
            .expect("the session is judged")
    };

    let readable = verdict(&RetryInspector::default());
    let unreadable_table = RetryInspector::default();
    unreadable_table.fail_descendants(true);
    let unreadable = verdict(&unreadable_table);
    task.abort();

    assert!(
        !readable.code.starts_with("identity_process_") && !readable.code.contains("child"),
        "{readable:?}"
    );
    assert_eq!(unreadable.verdict, Verdict::WouldNotBeAdopted);
    assert_eq!(unreadable.code, "identity_process_inspection_failed");
    // A code the differential does not prove stable carries no scope.
    assert_eq!(unreadable.acceptance_scope, None);
}

/// A missing journal and a running worker are not an ended writer:
/// `end_worker_runtime` stays pending while the worker serves its running
/// phase, and returns only after the worker has left it, when the terminal
/// journal exists.
#[tokio::test]
async fn ending_the_worker_runtime_waits_for_the_worker_not_the_journal() {
    let root = temp_root();
    let runtime_root = root.join("runtime/workers");
    let session_id = "s-1670";
    let (controller, _instance, child_pid, task) =
        spawn_initialized_worker(&root, &runtime_root, session_id, "worker-1670").await;
    let socket = runtime_root
        .join(session_id)
        .join(pohunek_paths::WORKER_SOCKET_NAME);
    let journal_path = root
        .join("state/workers")
        .join(session_id)
        .join("worker-1670.json");
    let pty_root = crate::procwatch::HostInspector::new()
        .identity(child_pid)
        .ok()
        .flatten();
    // The worker serves one controller at a time; the release is
    // acknowledged before the probe connects.
    controller
        .release_controller()
        .await
        .expect("release the setup controller");

    // The journal a finished removal would have deleted does not exist,
    // yet the worker still runs: waiting must not treat that as an end.
    std::fs::remove_file(&journal_path).expect("remove the running journal");
    let ending = end_worker_runtime(None, &journal_path, &socket, session_id);
    tokio::pin!(ending);
    for _ in 0..PENDING_POLLS {
        assert!(
            futures::poll!(ending.as_mut()).is_pending(),
            "a running worker has not ended"
        );
        tokio::task::yield_now().await;
    }

    // Ending the root makes the worker journal the end and report it.
    crate::procwatch::scoped_host::kill_if_current(
        &crate::procwatch::HostInspector::new(),
        pty_root.expect("the PTY root runs"),
    );
    ending.await;
    let journal: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&journal_path).expect("terminal journal"))
            .expect("decode the terminal journal");
    assert_eq!(journal["phase"], "terminal");
    task.finish().await;
}

/// Finishing an in-process worker leaves no writer behind: a controller
/// that stayed connected cannot acknowledge the terminal state afterwards,
/// so the acknowledgement's journal write cannot recreate a removed
/// fixture directory.
#[tokio::test]
async fn finishing_a_worker_task_ends_its_connection_handlers() {
    let root = temp_root();
    let runtime_root = root.join("runtime/workers");
    let session_id = "s-1670";
    let (controller, _instance, child_pid, task) =
        spawn_initialized_worker(&root, &runtime_root, session_id, "worker-1670").await;
    let journal_path = root
        .join("state/workers")
        .join(session_id)
        .join("worker-1670.json");
    let pty_root = crate::procwatch::HostInspector::new()
        .identity(child_pid)
        .ok()
        .flatten();
    crate::procwatch::scoped_host::kill_if_current(
        &crate::procwatch::HostInspector::new(),
        pty_root.expect("the PTY root runs"),
    );
    wait_until("the worker reports the end", || async {
        let phase = controller.inspect().await.ok()?.phase;
        (phase == pohunek_worker_protocol::RuntimePhase::Exited).then_some(())
    })
    .await;
    let session_directory = journal_path.parent().expect("session directory");
    std::fs::remove_dir_all(session_directory).expect("remove the journal directory");

    task.finish().await;

    assert!(
        controller.acknowledge_terminal().await.is_err(),
        "a finished worker answers no request"
    );
    assert!(
        !session_directory.exists(),
        "a finished worker writes no journal"
    );
}

/// Polls of a wait that must stay pending.
const PENDING_POLLS: usize = 64;

/// Ends the PTY root of an in-process worker and waits until the worker has
/// journaled the end.
///
/// The worker records the exit of its PTY root from tasks that outlive the
/// worker's `serve` task, so aborting that task leaves them able to write the
/// terminal journal later; one that runs after the fixture directory was
/// removed recreates the directory. Waiting for the terminal record settles
/// that write only. The terminal acknowledgement writes the journal again
/// after `Exited`, so a case that drops its fixture root afterwards also
/// ends the worker with [`WorkerTask::finish`] and, when a registry
/// watches it, shuts the registry down first.
///
/// The worker reaps the root before it persists the terminal journal and
/// reports the `Exited` phase only after that write. A journal a finished
/// removal deleted therefore cannot show the end, so the wait polls a fresh
/// controller on `socket` until the worker reports it.
///
/// `root` is the identity the root had while it ran, or `None` when it had
/// already exited then. A root the worker has reaped since leaves its PID
/// free for another process, so the root is signalled only while its PID
/// still names it; either way the journal ends terminal.
async fn end_worker_runtime(
    root: Option<crate::procwatch::ProcessIdentity>,
    journal_path: &Path,
    socket: &Path,
    session_id: &str,
) {
    if let Some(root) = root {
        crate::procwatch::scoped_host::kill_if_current(
            &crate::procwatch::HostInspector::new(),
            root,
        );
    }
    wait_until("the worker journals the end of its PTY root", || async {
        let bytes = match std::fs::read(journal_path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return worker_reports_end(socket, session_id).await;
            }
            Err(_unreadable) => return None,
        };
        let journal: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        (journal["phase"] == "terminal").then_some(())
    })
    .await;
}

/// Yields once the worker on `socket` reports an ended runtime, which it
/// does after the terminal journal write. The acknowledgement write that
/// follows is ended by [`WorkerTask::finish`]. A worker that no longer
/// serves has no writer left either.
async fn worker_reports_end(socket: &Path, session_id: &str) -> Option<()> {
    match crate::runtime::Worker::connect(socket, session_id, "journal-end-probe").await {
        Ok(worker) => {
            let phase = worker.inspect().await.ok()?.phase;
            matches!(
                phase,
                pohunek_worker_protocol::RuntimePhase::Exited
                    | pohunek_worker_protocol::RuntimePhase::Faulted
            )
            .then_some(())
        }
        Err(_) if !socket.exists() => Some(()),
        Err(_busy) => None,
    }
}

/// Session of the differential cases.
const DIFFERENTIAL_SESSION: &str = "s-301";
/// Worker of the differential cases.
const DIFFERENTIAL_WORKER: &str = "worker-differential";
