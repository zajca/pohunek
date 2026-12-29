//! Target-neutral scenarios for durable launchd job retirement.
//!
//! Each scenario drives [`retirement::end_job`] with a real [`TrustedDir`], a
//! real [`Launchctl`] subprocess running a shell stand-in for `/bin/launchctl`,
//! and an in-memory [`ProcessControl`] stand-in for Darwin `libproc`/`kill`.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustix::process::{Pid as NativePid, Signal};

use super::discovery;
use super::launchctl::Launchctl;
use super::retirement::{self, record_name, EndOutcome, ProcessControl, Timing, RETIREMENT_MODE};
use super::{Error, Presence};
use crate::filesystem::TrustedDir;
use crate::process::{Pid, ProcessIdentity, StartIdentity};
use crate::supervisor::{Namespace, WorkerKey};

const DOMAIN: &str = "gui/501";
const NAMESPACE: &str = "0123456789ab";
const LABEL: &str = "io.github.zajca.pohunek.0123456789ab.worker.s-2924.abcd2345";
const DEADLINE: Duration = Duration::from_secs(5);

/// Fast polling and reap margin so timeout paths finish quickly without
/// sleeping for production's multi-second grace.
const TEST_TIMING: Timing = Timing {
    poll: Duration::from_millis(10),
    absence_margin: Duration::from_millis(50),
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Behaviour {
    /// Exits on `SIGTERM`.
    ExitOnTerm,
    /// Ignores `SIGTERM`, exits on `SIGKILL`.
    ExitOnKill,
    /// Ignores both `SIGTERM` and `SIGKILL`.
    IgnoreAll,
    /// Exits on `SIGTERM`, then immediately gets reused by `new_start` before
    /// the next check.
    ReuseAfterTerm(StartIdentity),
    /// Fails `send_signal` with `EPERM`.
    FailSignal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Event {
    Check(ProcessIdentity),
    Signal(Pid, Signal),
}

#[derive(Default)]
struct ControlState {
    /// Currently live process at each PID: `(start_identity, behaviour)`.
    live: HashMap<Pid, (StartIdentity, Behaviour)>,
    events: Vec<Event>,
    /// Optional barrier signalled after a specific `(pid, signal)` is sent.
    notify_on_signal: Option<(Pid, Signal, Arc<tokio::sync::Notify>)>,
}

#[derive(Clone, Default)]
struct FakeControl {
    state: Arc<Mutex<ControlState>>,
}

impl FakeControl {
    fn notify_on_signal(&self, pid: Pid, signal: Signal, notify: Arc<tokio::sync::Notify>) {
        self.state.lock().expect("lock").notify_on_signal = Some((pid, signal, notify));
    }
    fn spawn(&self, pid: Pid, start: u64, behaviour: Behaviour) -> ProcessIdentity {
        let identity = ProcessIdentity {
            pid,
            start_identity: StartIdentity::new(start),
        };
        self.state
            .lock()
            .expect("lock")
            .live
            .insert(pid, (identity.start_identity, behaviour));
        identity
    }

    fn events(&self) -> Vec<Event> {
        self.state.lock().expect("lock").events.clone()
    }

    fn signals_for(&self, pid: Pid) -> Vec<Signal> {
        self.events()
            .into_iter()
            .filter_map(|event| match event {
                Event::Signal(target, signal) if target == pid => Some(signal),
                _ => None,
            })
            .collect()
    }

    fn is_pid_alive(&self, pid: Pid) -> bool {
        self.state.lock().expect("lock").live.contains_key(&pid)
    }

    /// Asserts that every `Signal` in the event log was immediately preceded by
    /// a `Check` for the exact same PID.
    fn assert_every_signal_checked_identity(&self) {
        let events = self.events();
        for (index, event) in events.iter().enumerate() {
            if let Event::Signal(pid, signal) = event {
                let preceded = index
                    .checked_sub(1)
                    .and_then(|prev| events.get(prev))
                    .is_some_and(|prev| matches!(prev, Event::Check(id) if id.pid == *pid));
                assert!(
                    preceded,
                    "signal {signal:?} to pid {pid} was not immediately preceded by an identity check: {events:?}"
                );
            }
        }
    }
}

impl ProcessControl for FakeControl {
    fn is_running(
        &self,
        _operation: &'static str,
        identity: ProcessIdentity,
    ) -> Result<bool, Error> {
        let mut state = self.state.lock().expect("lock");
        state.events.push(Event::Check(identity));
        Ok(state
            .live
            .get(&identity.pid)
            .is_some_and(|(actual, _)| *actual == identity.start_identity))
    }

    fn send_signal(
        &self,
        operation: &'static str,
        pid: NativePid,
        signal: Signal,
    ) -> Result<bool, Error> {
        let raw = u32::try_from(pid.as_raw_nonzero().get()).expect("positive pid");
        let (result, notify) = {
            let mut state = self.state.lock().expect("lock");
            state.events.push(Event::Signal(raw, signal));
            let notify = state
                .notify_on_signal
                .as_ref()
                .filter(|(target, expected, _)| *target == raw && *expected == signal)
                .map(|(_, _, notify)| Arc::clone(notify));
            let Some((_, behaviour)) = state.live.get(&raw).copied() else {
                return Ok(false);
            };
            let result = match (behaviour, signal) {
                (Behaviour::FailSignal, _) => Err(Error::Operation {
                    operation,
                    source: Box::new(std::io::Error::from(rustix::io::Errno::PERM)),
                }),
                (Behaviour::ExitOnTerm, Signal::TERM)
                | (Behaviour::ExitOnTerm | Behaviour::ExitOnKill, Signal::KILL) => {
                    state.live.remove(&raw);
                    Ok(true)
                }
                (Behaviour::ReuseAfterTerm(new_start), Signal::TERM) => {
                    state.live.insert(raw, (new_start, Behaviour::IgnoreAll));
                    Ok(true)
                }
                _ => Ok(true),
            };
            (result, notify)
        };
        if let Some(notify) = notify {
            notify.notify_one();
        }
        result
    }
}

struct Fixture {
    _root: tempfile::TempDir,
    path: PathBuf,
    directory: TrustedDir,
    control: FakeControl,
}

impl Fixture {
    fn new() -> Self {
        let root = pohunek_test_support::tempdir().expect("temporary directory");
        let base = std::fs::canonicalize(root.path()).expect("canonical temporary directory");
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700))
            .expect("private base");
        let path = base.join("definitions");
        let directory = TrustedDir::open_or_create_absolute(&path, 0o700).expect("private dir");
        Self {
            _root: root,
            path,
            directory,
            control: FakeControl::default(),
        }
    }

    fn record_path(&self) -> PathBuf {
        self.path.join(record_name(LABEL))
    }

    fn plant_raw(&self, name: &str, bytes: &[u8], mode: u32) -> PathBuf {
        let path = self.path.join(name);
        std::fs::write(&path, bytes).expect("file written");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).expect("mode set");
        path
    }

    fn plant_record(&self, timeout_ms: u64, members: &[ProcessIdentity]) -> PathBuf {
        use std::fmt::Write as _;
        let mut text =
            format!("pohunek-launchd-retirement 1\nlabel {LABEL}\nexit_timeout_ms {timeout_ms}\n");
        for member in members {
            let _ = writeln!(
                text,
                "member {} {}",
                member.pid,
                member.start_identity.get()
            );
        }
        self.plant_raw(&record_name(LABEL), text.as_bytes(), RETIREMENT_MODE)
    }

    fn names(&self) -> Vec<OsString> {
        let mut names = self.directory.entry_names().expect("entry names");
        names.sort();
        names
    }
}

fn launchctl(script: &str) -> Launchctl {
    Launchctl::with_program(Path::new("/bin/sh"), &["-c", script, "launchctl"], DEADLINE)
}

fn absent_launchctl_script() -> &'static str {
    r#"case "$1" in bootout) exit 3;; print) exit 113;; esac; exit 1"#
}

fn loaded_then_absent_script(marker: &Path) -> String {
    format!(
        r#"case "$1" in
            bootout) touch '{}'; exit 0;;
            print) [ -e '{}' ] && exit 113; exit 0;;
        esac; exit 1"#,
        marker.display(),
        marker.display(),
    )
}

fn assert_pending_in_discovery(fixture: &Fixture) {
    let namespace = Namespace::parse(NAMESPACE).expect("valid namespace");
    let expected_key = WorkerKey::new("s-2924", "abcd2345").expect("valid worker key");
    let names = fixture.directory.entry_names().expect("entry names");
    let entries = discovery::classify(&fixture.directory, &names, &namespace, "discover")
        .expect("discovery classifies");
    assert_eq!(entries.candidates, vec![expected_key.clone()]);
    assert_eq!(entries.pending_retirement, vec![expected_key]);
    assert!(entries.rejected.is_empty());
}

fn minimal_plist(label: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\
         <key>Label</key><string>{label}</string>\
         <key>ProgramArguments</key><array><string>/bin/sh</string></array>\
         <key>ExitTimeOut</key><integer>1</integer></dict></plist>"
    )
}

#[tokio::test(start_paused = true)]
async fn r1_interrupted_after_bootout_before_sigkill_finishes_on_second_retire() {
    let fixture = Fixture::new();
    let main = fixture.control.spawn(4_110, 110, Behaviour::ExitOnTerm);
    let survivor = fixture.control.spawn(4_111, 111, Behaviour::ExitOnKill);
    let plist_path = fixture.plant_raw(
        &format!("{LABEL}.plist"),
        minimal_plist(LABEL).as_bytes(),
        RETIREMENT_MODE,
    );
    let bootout_marker = fixture.path.join(".bootout-unloaded");
    let term_sent = Arc::new(tokio::sync::Notify::new());
    fixture
        .control
        .notify_on_signal(survivor.pid, Signal::TERM, Arc::clone(&term_sent));

    // Pause auto-advance while real `/bin/sh` subprocesses run inside `unload`
    // so `end_group` cannot race past `SIGTERM` to `SIGKILL` under load.
    let inhibitor = pohunek_test_support::time::AutoAdvanceInhibitor::new();
    let first_script = loaded_then_absent_script(&bootout_marker);
    let first_launchctl = launchctl(&first_script);
    let first_retire = retirement::end_job(
        &first_launchctl,
        DOMAIN,
        "retire",
        Some(&fixture.directory),
        LABEL,
        Some(Duration::from_millis(500)),
        TEST_TIMING,
        &fixture.control,
        || async { Ok(vec![main, survivor]) },
    );
    tokio::select! {
        result = first_retire => panic!("first retire should have been cancelled: {result:?}"),
        () = term_sent.notified() => {}
    }
    assert!(bootout_marker.exists(), "bootout must have completed");
    assert!(
        fixture.record_path().exists(),
        "durable record must survive interruption"
    );
    assert!(
        plist_path.exists(),
        "definition plist must survive interruption"
    );
    assert!(!fixture.control.is_pid_alive(main.pid));
    assert!(fixture.control.is_pid_alive(survivor.pid));
    assert_eq!(
        fixture.control.signals_for(survivor.pid),
        vec![Signal::TERM]
    );
    assert_pending_in_discovery(&fixture);

    // Step 2 resumes against the now-absent label. Keep the clock frozen while
    // `unload` spawns `/bin/sh`, then release so virtual time advances through
    // the persisted `exit_timeout_ms` to `SIGKILL`.
    let second_term = Arc::new(tokio::sync::Notify::new());
    fixture
        .control
        .notify_on_signal(survivor.pid, Signal::TERM, Arc::clone(&second_term));
    let second_launchctl = launchctl(absent_launchctl_script());
    let mut second_retire = std::pin::pin!(retirement::end_job(
        &second_launchctl,
        DOMAIN,
        "retire",
        Some(&fixture.directory),
        LABEL,
        None,
        TEST_TIMING,
        &fixture.control,
        || async { panic!("capture must not run without a stored definition") },
    ));
    tokio::select! {
        result = &mut second_retire => panic!("second retire finished before SIGTERM: {result:?}"),
        () = second_term.notified() => {}
    }
    inhibitor.release().await;
    let outcome = second_retire
        .await
        .expect("second retire finishes survivor");
    assert_eq!(
        outcome,
        EndOutcome {
            presence: Presence::Absent,
            had_pending: true,
        }
    );
    assert!(!fixture.control.is_pid_alive(survivor.pid));
    assert_eq!(fixture.control.signals_for(main.pid), vec![Signal::TERM]);
    assert_eq!(
        fixture.control.signals_for(survivor.pid),
        vec![Signal::TERM, Signal::TERM, Signal::KILL]
    );
    fixture.control.assert_every_signal_checked_identity();
    assert!(!fixture.record_path().exists());
}

#[tokio::test]
async fn r1_interrupted_retirement_after_bootout_finishes_surviving_members() {
    let fixture = Fixture::new();
    let survivor = fixture.control.spawn(4_101, 100, Behaviour::ExitOnTerm);
    fixture.plant_record(50, &[survivor]);

    let outcome = retirement::end_job(
        &launchctl(absent_launchctl_script()),
        DOMAIN,
        "retire",
        Some(&fixture.directory),
        LABEL,
        None,
        TEST_TIMING,
        &fixture.control,
        || async { panic!("capture must not run when stored definition is absent") },
    )
    .await
    .expect("resumed retirement succeeds");

    assert_eq!(
        outcome,
        EndOutcome {
            presence: Presence::Absent,
            had_pending: true,
        }
    );
    assert!(!fixture.control.is_pid_alive(survivor.pid));
    assert_eq!(
        fixture.control.signals_for(survivor.pid),
        vec![Signal::TERM]
    );
    fixture.control.assert_every_signal_checked_identity();
    assert!(
        !fixture.record_path().exists(),
        "durable record removed once survivor is gone"
    );
}

#[tokio::test]
async fn r1_interrupted_retirement_escalates_term_ignoring_survivor_to_sigkill() {
    let fixture = Fixture::new();
    let survivor = fixture.control.spawn(4_102, 200, Behaviour::ExitOnKill);
    fixture.plant_record(30, &[survivor]);

    let outcome = retirement::end_job(
        &launchctl(absent_launchctl_script()),
        DOMAIN,
        "retire",
        Some(&fixture.directory),
        LABEL,
        None,
        TEST_TIMING,
        &fixture.control,
        || async { Ok(Vec::new()) },
    )
    .await
    .expect("resumed retirement escalates to SIGKILL");

    assert_eq!(outcome.presence, Presence::Absent);
    assert!(outcome.had_pending);
    assert!(!fixture.control.is_pid_alive(survivor.pid));
    assert_eq!(
        fixture.control.signals_for(survivor.pid),
        vec![Signal::TERM, Signal::KILL]
    );
    fixture.control.assert_every_signal_checked_identity();
    assert!(!fixture.record_path().exists());
}

#[tokio::test]
async fn r1_stubborn_survivor_and_signal_error_keep_durable_record() {
    let fixture = Fixture::new();
    let stubborn = fixture.control.spawn(4_103, 300, Behaviour::IgnoreAll);
    fixture.plant_record(20, &[stubborn]);

    let timed_out = retirement::end_job(
        &launchctl(absent_launchctl_script()),
        DOMAIN,
        "retire",
        Some(&fixture.directory),
        LABEL,
        None,
        TEST_TIMING,
        &fixture.control,
        || async { Ok(Vec::new()) },
    )
    .await;
    assert!(
        matches!(
            timed_out,
            Err(Error::Timeout {
                operation: "retire"
            })
        ),
        "{timed_out:?}"
    );
    assert!(fixture.control.is_pid_alive(stubborn.pid));
    assert!(
        fixture.record_path().exists(),
        "durable record must survive a timed-out teardown"
    );

    let failed = fixture.control.spawn(4_104, 400, Behaviour::FailSignal);
    fixture.plant_record(20, &[failed]);
    let error = retirement::end_job(
        &launchctl(absent_launchctl_script()),
        DOMAIN,
        "retire",
        Some(&fixture.directory),
        LABEL,
        None,
        TEST_TIMING,
        &fixture.control,
        || async { Ok(Vec::new()) },
    )
    .await;
    assert!(
        matches!(
            error,
            Err(Error::Operation {
                operation: "retire",
                ..
            })
        ),
        "{error:?}"
    );
    assert!(
        fixture.record_path().exists(),
        "durable record must survive a signalling failure"
    );
}

#[tokio::test]
async fn r1_failed_bootout_preserves_record_and_next_attempt_merges_live_members() {
    let fixture = Fixture::new();
    let main = fixture.control.spawn(4_105, 500, Behaviour::ExitOnTerm);
    let child = fixture.control.spawn(4_106, 501, Behaviour::ExitOnTerm);
    let grandchild = fixture.control.spawn(4_107, 502, Behaviour::ExitOnTerm);

    // First attempt fails during `bootout` with EALREADY (exit 37).
    let failed = retirement::end_job(
        &launchctl(r#"case "$1" in bootout) exit 37;; esac; exit 1"#),
        DOMAIN,
        "retire",
        Some(&fixture.directory),
        LABEL,
        Some(Duration::from_millis(40)),
        TEST_TIMING,
        &fixture.control,
        || async { Ok(vec![main, child]) },
    )
    .await;
    assert!(matches!(
        failed,
        Err(Error::Race {
            operation: "retire"
        })
    ));
    assert!(
        fixture.record_path().exists(),
        "durable record must remain when bootout fails"
    );
    assert!(fixture.control.signals_for(main.pid).is_empty());

    // Second attempt sees the job still loaded and captures `grandchild` too;
    // it merges and finishes all three members.
    let marker = fixture.path.join(".bootout-ran");
    let outcome = retirement::end_job(
        &launchctl(&loaded_then_absent_script(&marker)),
        DOMAIN,
        "retire",
        Some(&fixture.directory),
        LABEL,
        Some(Duration::from_millis(40)),
        TEST_TIMING,
        &fixture.control,
        || async { Ok(vec![child, grandchild]) },
    )
    .await
    .expect("second retirement succeeds");

    assert_eq!(
        outcome,
        EndOutcome {
            presence: Presence::Loaded,
            had_pending: true,
        }
    );
    for member in [main, child, grandchild] {
        assert!(!fixture.control.is_pid_alive(member.pid));
        assert_eq!(fixture.control.signals_for(member.pid), vec![Signal::TERM]);
    }
    fixture.control.assert_every_signal_checked_identity();
    assert!(!fixture.record_path().exists());
}

#[tokio::test]
async fn r2_reused_pid_with_different_start_identity_is_never_signalled() {
    let fixture = Fixture::new();
    // PID 4201 is live with start identity 999, while the record names 100.
    let _impostor = fixture.control.spawn(4_201, 999, Behaviour::IgnoreAll);
    let reused_record = ProcessIdentity {
        pid: 4_201,
        start_identity: StartIdentity::new(100),
    };
    let real_member = fixture.control.spawn(4_202, 101, Behaviour::ExitOnTerm);
    // PID 4203 matches at SIGTERM, then gets reused before SIGKILL.
    let reused_mid_teardown = fixture.control.spawn(
        4_203,
        102,
        Behaviour::ReuseAfterTerm(StartIdentity::new(888)),
    );
    let stubborn_peer = fixture.control.spawn(4_204, 103, Behaviour::ExitOnKill);
    fixture.plant_record(
        30,
        &[
            reused_record,
            real_member,
            reused_mid_teardown,
            stubborn_peer,
        ],
    );

    let outcome = retirement::end_job(
        &launchctl(absent_launchctl_script()),
        DOMAIN,
        "retire",
        Some(&fixture.directory),
        LABEL,
        None,
        TEST_TIMING,
        &fixture.control,
        || async { Ok(Vec::new()) },
    )
    .await
    .expect("retirement finishes without signalling reused PIDs");

    assert!(outcome.had_pending);
    assert!(fixture.control.signals_for(4_201).is_empty());
    assert!(fixture.control.is_pid_alive(4_201));
    assert_eq!(fixture.control.signals_for(4_202), vec![Signal::TERM]);
    assert!(!fixture.control.is_pid_alive(4_202));
    assert_eq!(fixture.control.signals_for(4_203), vec![Signal::TERM]);
    assert!(fixture.control.is_pid_alive(4_203));
    assert_eq!(
        fixture.control.signals_for(4_204),
        vec![Signal::TERM, Signal::KILL]
    );
    assert!(!fixture.control.is_pid_alive(4_204));
    fixture.control.assert_every_signal_checked_identity();
    assert!(!fixture.record_path().exists());
}

#[tokio::test]
async fn r3_clean_retirement_persists_before_bootout_and_removes_durable_state() {
    let fixture = Fixture::new();
    let main = fixture.control.spawn(4_301, 700, Behaviour::ExitOnTerm);
    let child = fixture.control.spawn(4_302, 701, Behaviour::ExitOnTerm);
    let snapshot = fixture.path.join(".captured-at-bootout");
    let record_path = fixture.record_path();
    let script = format!(
        r#"case "$1" in
            bootout)
                [ -f '{}' ] || exit 42
                cp '{}' '{}'
                exit 0;;
            print) exit 113;;
        esac; exit 1"#,
        record_path.display(),
        record_path.display(),
        snapshot.display(),
    );

    let outcome = retirement::end_job(
        &launchctl(&script),
        DOMAIN,
        "retire",
        Some(&fixture.directory),
        LABEL,
        Some(Duration::from_millis(50)),
        TEST_TIMING,
        &fixture.control,
        || async { Ok(vec![main, child]) },
    )
    .await
    .expect("clean retirement succeeds");

    assert_eq!(
        outcome,
        EndOutcome {
            presence: Presence::Loaded,
            had_pending: false,
        }
    );
    let recorded = std::fs::read_to_string(&snapshot).expect("record existed during bootout");
    assert!(recorded.contains("pohunek-launchd-retirement 1\n"));
    assert!(recorded.contains(&format!("label {LABEL}\n")));
    assert!(recorded.contains("exit_timeout_ms 50\n"));
    assert!(recorded.contains("member 4301 700\n"));
    assert!(recorded.contains("member 4302 701\n"));
    std::fs::remove_file(&snapshot).expect("remove test snapshot");
    assert!(
        fixture.names().is_empty(),
        "no retirement record or temp file may remain: {:?}",
        fixture.names()
    );

    // An absent job with no record writes nothing and reports absent.
    let absent = retirement::end_job(
        &launchctl(absent_launchctl_script()),
        DOMAIN,
        "retire",
        Some(&fixture.directory),
        LABEL,
        None,
        TEST_TIMING,
        &fixture.control,
        || async { Ok(Vec::new()) },
    )
    .await
    .expect("absent retirement succeeds");
    assert_eq!(
        absent,
        EndOutcome {
            presence: Presence::Absent,
            had_pending: false,
        }
    );
    assert!(fixture.names().is_empty());
}

#[tokio::test]
async fn r4_corrupt_partial_mismatched_and_oversized_records_fail_closed() {
    let fixture = Fixture::new();
    let live = fixture.control.spawn(4_401, 800, Behaviour::IgnoreAll);
    let bootout_marker = fixture.path.join(".bootout-must-not-run");
    let script = format!(
        r#"case "$1" in bootout) touch '{}'; exit 0;; print) exit 113;; esac; exit 1"#,
        bootout_marker.display()
    );
    let other_label = "io.github.zajca.pohunek.0123456789ab.worker.s-other.abcd2345";
    let cases: BTreeMap<&str, Vec<u8>> = BTreeMap::from([
        ("bad header", b"wrong 1\n".to_vec()),
        (
            "truncated no newline",
            format!("pohunek-launchd-retirement 1\nlabel {LABEL}\nexit_timeout_ms 50\nmember 4401 800").into_bytes(),
        ),
        (
            "mismatched label",
            format!("pohunek-launchd-retirement 1\nlabel {other_label}\nexit_timeout_ms 50\nmember 4401 800\n").into_bytes(),
        ),
        (
            "zero pid",
            format!("pohunek-launchd-retirement 1\nlabel {LABEL}\nexit_timeout_ms 50\nmember 0 800\n").into_bytes(),
        ),
        (
            "empty members",
            format!("pohunek-launchd-retirement 1\nlabel {LABEL}\nexit_timeout_ms 50\n").into_bytes(),
        ),
        (
            "zero timeout",
            format!("pohunek-launchd-retirement 1\nlabel {LABEL}\nexit_timeout_ms 0\nmember 4401 800\n").into_bytes(),
        ),
        (
            "unknown line",
            format!("pohunek-launchd-retirement 1\nlabel {LABEL}\nexit_timeout_ms 50\nextra foo\nmember 4401 800\n").into_bytes(),
        ),
        ("invalid utf8", vec![0xff, 0xfe, b'\n']),
        ("oversized", vec![b'a'; 4 * 1024 * 1024 + 1]),
    ]);

    for (name, bytes) in cases {
        fixture.plant_raw(&record_name(LABEL), &bytes, RETIREMENT_MODE);
        let result = retirement::end_job(
            &launchctl(&script),
            DOMAIN,
            "retire",
            Some(&fixture.directory),
            LABEL,
            Some(Duration::from_millis(50)),
            TEST_TIMING,
            &fixture.control,
            || async { panic!("capture must not run on corrupt record ({name})") },
        )
        .await;
        assert!(
            matches!(
                result,
                Err(Error::InvalidData {
                    operation: "retire",
                    ..
                })
            ),
            "case `{name}` must fail closed with InvalidData: {result:?}"
        );
        assert!(fixture.record_path().exists(), "case `{name}` keeps record");
        assert!(
            !bootout_marker.exists(),
            "case `{name}` must not run bootout"
        );
        assert!(
            fixture.control.signals_for(live.pid).is_empty(),
            "case `{name}` must send no signals"
        );
    }
}

#[tokio::test]
async fn r4_unsafe_mode_and_symlink_records_fail_closed() {
    let fixture = Fixture::new();
    let live = fixture.control.spawn(4_402, 801, Behaviour::IgnoreAll);
    let bootout_marker = fixture.path.join(".bootout-must-not-run");
    let script = format!(
        r#"case "$1" in bootout) touch '{}'; exit 0;; print) exit 113;; esac; exit 1"#,
        bootout_marker.display()
    );

    // Wrong file mode fails closed with Error::Operation.
    fixture.plant_record(50, &[live]);
    std::fs::set_permissions(
        fixture.record_path(),
        std::fs::Permissions::from_mode(0o644),
    )
    .expect("set unsafe mode");
    let unsafe_mode = retirement::end_job(
        &launchctl(&script),
        DOMAIN,
        "retire",
        Some(&fixture.directory),
        LABEL,
        Some(Duration::from_millis(50)),
        TEST_TIMING,
        &fixture.control,
        || async { panic!("capture must not run on unsafe-mode record") },
    )
    .await;
    assert!(
        matches!(
            unsafe_mode,
            Err(Error::Operation {
                operation: "retire",
                ..
            })
        ),
        "{unsafe_mode:?}"
    );
    assert!(fixture.record_path().exists());
    assert!(!bootout_marker.exists());
    assert!(fixture.control.signals_for(live.pid).is_empty());

    // Symlink fails closed with Error::Operation.
    let target = fixture.plant_raw(".target", b"secret", RETIREMENT_MODE);
    std::fs::remove_file(fixture.record_path()).expect("remove unsafe record");
    std::os::unix::fs::symlink(&target, fixture.record_path()).expect("plant symlink");
    let symlink = retirement::end_job(
        &launchctl(&script),
        DOMAIN,
        "retire",
        Some(&fixture.directory),
        LABEL,
        Some(Duration::from_millis(50)),
        TEST_TIMING,
        &fixture.control,
        || async { panic!("capture must not run on symlinked record") },
    )
    .await;
    assert!(
        matches!(
            symlink,
            Err(Error::Operation {
                operation: "retire",
                ..
            })
        ),
        "{symlink:?}"
    );
    assert!(!bootout_marker.exists());
    assert!(fixture.control.signals_for(live.pid).is_empty());
    std::fs::remove_file(fixture.record_path()).expect("remove symlink");
    std::fs::remove_file(&target).expect("remove target");
}

#[tokio::test]
async fn r4_leftover_temp_file_is_ignored_and_record_is_discovered_as_pending() {
    let fixture = Fixture::new();
    let temp_name = ".pohunek-launchd-retire-deadbeef00000000.tmp";
    fixture.plant_raw(temp_name, b"partial write garbage", RETIREMENT_MODE);
    let member = fixture.control.spawn(4_501, 900, Behaviour::ExitOnTerm);
    fixture.plant_record(50, &[member]);

    let namespace = Namespace::parse(NAMESPACE).expect("valid namespace");
    let expected_key = WorkerKey::new("s-2924", "abcd2345").expect("valid worker key");
    let names = fixture.directory.entry_names().expect("entry names");
    let entries = discovery::classify(&fixture.directory, &names, &namespace, "discover")
        .expect("discovery classifies");
    assert!(entries.candidates.is_empty());
    assert_eq!(entries.pending_retirement, vec![expected_key]);
    assert!(entries.rejected.is_empty());
    assert!(entries.set_aside.is_empty());

    let outcome = retirement::end_job(
        &launchctl(absent_launchctl_script()),
        DOMAIN,
        "retire",
        Some(&fixture.directory),
        LABEL,
        None,
        TEST_TIMING,
        &fixture.control,
        || async { Ok(Vec::new()) },
    )
    .await
    .expect("leftover temp file does not interfere with retirement");
    assert!(outcome.had_pending);
    assert!(!fixture.record_path().exists());
    assert!(!fixture.control.is_pid_alive(member.pid));
    assert!(
        !retirement::has_pending_record(&fixture.directory, LABEL, "inspect")
            .expect("missing record checks cleanly")
    );
}

#[test]
fn has_pending_record_reports_valid_and_fails_closed_on_invalid() {
    let fixture = Fixture::new();
    let member = fixture.control.spawn(4_502, 901, Behaviour::ExitOnTerm);
    assert!(
        !retirement::has_pending_record(&fixture.directory, LABEL, "start")
            .expect("missing record is false")
    );

    fixture.plant_record(50, &[member]);
    assert!(
        retirement::has_pending_record(&fixture.directory, LABEL, "inspect")
            .expect("valid record is true")
    );
    assert!(
        retirement::has_pending_record(&fixture.directory, LABEL, "start")
            .expect("valid record is true for start")
    );

    fixture.plant_raw(&record_name(LABEL), b"corrupt\n", RETIREMENT_MODE);
    assert!(matches!(
        retirement::has_pending_record(&fixture.directory, LABEL, "inspect"),
        Err(Error::InvalidData {
            operation: "inspect",
            ..
        })
    ));
    assert!(matches!(
        retirement::has_pending_record(&fixture.directory, LABEL, "start"),
        Err(Error::InvalidData {
            operation: "start",
            ..
        })
    ));

    std::fs::set_permissions(
        fixture.record_path(),
        std::fs::Permissions::from_mode(0o644),
    )
    .expect("unsafe mode");
    assert!(matches!(
        retirement::has_pending_record(&fixture.directory, LABEL, "inspect"),
        Err(Error::Operation {
            operation: "inspect",
            ..
        })
    ));
}
