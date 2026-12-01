//! The placement escape check against real processes on a real PTY.
//!
//! Each scenario runs a shell script as the PTY child and arms the check the
//! way `Initialize` does. Expected outcomes follow from the shape of the
//! processes the script starts (their session, name and marker), never from
//! the check's own output; the scripts publish files so a scenario inspects
//! only once every process has reached its steady state.
//!
//! A process that must run under the provider's name is the test binary
//! itself, installed under that name and re-run as the holding image
//! (`pohunek_test_support::hold`): one process that ends by itself, with no
//! copy of a system binary.

use std::path::Path;

use pohunek_platform::process::{HostInspector, ProcessInspector as _};
use pohunek_test_support::hold;
use pohunek_test_support::wait::{poll_until, wait_until, HANG_GUARD};
use pohunek_worker_protocol::{
    PlacementOutcome, PlacementOwnedHelper, PlacementReport, ResponseKind, RuntimeScope, SessionId,
    StopPolicy, TransactionId, WorkerId,
};

use crate::placement::Armed;
use crate::server::Server;
use crate::server::{
    inspect_snapshot, run_placement_check, stop_request, wait_runtime_exit, WireRuntimePhase,
    MAX_PLACEMENT_CHECK_INTERVAL,
};

/// File name of the daemon image in the fixtures of
/// [`super::launch_claim_fixture_env`], whose provider is `claude`.
const CLAIM_DAEMON: &str = "claude-daemon";

/// File name of the daemon image in a runtime started through `Initialize`,
/// whose provider is the `codex` of [`super::environment_initialize`].
const INITIALIZED_DAEMON: &str = "codex-daemon";

/// Substring of the one WARN a generation logs for its first escape.
const ESCAPE_WARNING: &str = "placement_escape:";

/// The generation marker the fixture's processes carry in `scenario`.
///
/// Scenarios share one process table, and under the one-process
/// `cargo test` they also share the test process id, so the marker names the
/// scenario: a daemon one scenario starts never carries another's marker.
fn marker(scenario: &str) -> String {
    format!("runtime-placement-{}-{scenario}", std::process::id())
}

/// The PTY child's environment: the pinned fixture environment plus the
/// generation marker a worker injects into every child.
fn marked_env(scenario: &str) -> Vec<(String, String)> {
    let mut env = crate::test_support::child_env();
    env.push(("POHUNEK_WORKER_INSTANCE_ID".to_owned(), marker(scenario)));
    env
}

/// Arms the check for `pty` as `Initialize` does.
async fn arm(server: &Server, pty: &crate::PtyOwner, scenario: &str) {
    let pty_session = HostInspector::new()
        .process_session(pty.identity().pid)
        .expect("read the PTY child's session");
    assert!(pty_session.is_some(), "the PTY child runs");
    server.shared.state.lock().await.placement.armed = Some(Armed {
        pty_session,
        worker_instance_id: marker(scenario),
        worker_pid: std::process::id(),
        owned_helpers: Vec::new(),
    });
}

/// The result `inspect` shows for the latest check, without running one.
async fn latest(server: &Server) -> Option<PlacementReport> {
    let state = server.shared.state.lock().await;
    inspect_snapshot(&server.shared, &state)
        .await
        .expect("inspect the worker")
        .placement
}

async fn report(server: &Server) -> PlacementReport {
    run_placement_check(&server.shared).await;
    latest(server)
        .await
        .expect("an armed runtime reports its check")
}

fn pid_in(directory: &Path, file: &str) -> u32 {
    poll_until(&format!("the fixture to publish {file}"), || {
        std::fs::read_to_string(directory.join(file))
            .ok()
            .and_then(|text| text.trim().parse().ok())
    })
}

/// The pid `file` holds once that process runs the image installed as `image`.
///
/// The fixture publishes the pid from the shell that then `exec`s the image,
/// so the pid alone does not say the process is already named for the provider.
fn pid_of_image(directory: &Path, file: &str, image: &str) -> u32 {
    let pid = pid_in(directory, file);
    poll_until(&format!("pid {pid} to run {image}"), || {
        std::fs::read_link(format!("/proc/{pid}/exe"))
            .ok()
            .filter(|exe| exe.file_name().is_some_and(|name| name == image))
    });
    pid
}

fn end(pid: u32) {
    let pid = nix::unistd::Pid::from_raw(i32::try_from(pid).expect("a process id"));
    let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL);
}

/// Installs the holding image as `name` below `directory` and returns the
/// shell words that run it, redirections included.
fn install_image(directory: &Path, name: &str) -> String {
    let path = directory.join(name);
    hold::install_at(&path).expect("install the holding image");
    hold::shell_words_for(&path)
}

/// Starts a daemon image named for the provider in a session of its own, the
/// way an agent prewarming a shared host daemon does, and publishes its pid.
fn prewarm_daemon(image: &str) -> String {
    format!(
        "setsid sh -c \"echo \\$\\$ > daemon.pid; exec {image}\" &\n\
         until [ -e daemon.pid ]; do sleep 0.02; done\n"
    )
}

#[tokio::test]
async fn a_daemon_that_outlives_the_root_is_reported_at_generation_end() {
    let images = pohunek_test_support::tempdir().expect("image directory");
    let script = format!(
        "{}exit 0\n",
        prewarm_daemon(&install_image(images.path(), CLAIM_DAEMON))
    );
    let scenario = "generation-end";
    let (server, pty, directory) =
        super::launch_claim_fixture_env(&script, crate::WorkerConfig::new(), marked_env(scenario))
            .await;
    arm(&server, &pty, scenario).await;
    wait_runtime_exit(&pty).await.expect("the root exits");
    let daemon = pid_of_image(directory.path(), "daemon.pid", CLAIM_DAEMON);

    let found = report(&server).await;
    end(daemon);

    assert_eq!(found.outcome, PlacementOutcome::Escaped);
    assert_eq!(found.processes.len(), 1);
    assert_eq!(found.processes[0].pid, daemon);
    assert_eq!(found.processes[0].comm, CLAIM_DAEMON);
}

#[tokio::test]
async fn processes_that_stay_or_are_not_the_generations_are_not_reported() {
    // A tool wrapper in a session of its own that is neither named for the
    // provider nor listening; a provider-named image in another session
    // without this generation's marker; a plain background child.
    let images = pohunek_test_support::tempdir().expect("image directory");
    let image = install_image(images.path(), CLAIM_DAEMON);
    let script = format!(
        "env -u POHUNEK_WORKER_INSTANCE_ID setsid sh -c \"echo \\$\\$ > foreign.pid; exec {image}\" &\n\
         setsid sh -c 'echo $$ > wrapper.pid; exec sleep 600' &\n\
         sleep 600 &\n\
         until [ -e foreign.pid ] && [ -e wrapper.pid ]; do sleep 0.02; done\n\
         echo ready > ready\n\
         wait\n"
    );
    let scenario = "stay-or-foreign";
    let (server, pty, directory) =
        super::launch_claim_fixture_env(&script, crate::WorkerConfig::new(), marked_env(scenario))
            .await;
    arm(&server, &pty, scenario).await;
    let foreign = pid_of_image(directory.path(), "foreign.pid", CLAIM_DAEMON);
    let wrapper = pid_in(directory.path(), "wrapper.pid");
    poll_until("the fixture to settle", || {
        directory.path().join("ready").exists().then_some(())
    });

    let found = report(&server).await;
    end(foreign);
    end(wrapper);

    assert_eq!(
        found.outcome,
        PlacementOutcome::Clean,
        "foreign={foreign} wrapper={wrapper} {found:?}"
    );
    assert!(found.processes.is_empty());
    pty.stop(
        "test-cleanup",
        server.shared.config.stop_grace,
        server.shared.config.kill_reap_deadline,
    )
    .await
    .expect("stop the PTY");
}

#[tokio::test]
async fn a_check_that_cannot_read_the_ptys_session_is_unobservable_not_clean() {
    let scenario = "unreadable-session";
    let (server, pty, _directory) = super::launch_claim_fixture_env(
        "read -r line",
        crate::WorkerConfig::new(),
        marked_env(scenario),
    )
    .await;
    server.shared.state.lock().await.placement.armed = Some(Armed {
        pty_session: None,
        worker_instance_id: marker(scenario),
        worker_pid: std::process::id(),
        owned_helpers: Vec::new(),
    });

    let found = report(&server).await;

    assert_eq!(found.outcome, PlacementOutcome::Unobservable);
    pty.stop(
        "test-cleanup",
        server.shared.config.stop_grace,
        server.shared.config.kill_reap_deadline,
    )
    .await
    .expect("stop the PTY");
}

#[tokio::test]
async fn an_unarmed_runtime_reports_no_placement() {
    let (server, pty, _directory) = super::launch_claim_fixture_env(
        "read -r line",
        crate::WorkerConfig::new(),
        marked_env("unarmed"),
    )
    .await;

    run_placement_check(&server.shared).await;
    let snapshot = latest(&server).await;

    assert_eq!(snapshot, None);
    pty.stop(
        "test-cleanup",
        server.shared.config.stop_grace,
        server.shared.config.kill_reap_deadline,
    )
    .await
    .expect("stop the PTY");
}

/// A runtime started through `Initialize` with its placement check armed.
///
/// The check interval is the longest the worker accepts, so the periodic task
/// only runs its first, immediate check; every later check is one a scenario
/// asked for or one the worker runs itself at the end of the generation.
struct StartedRuntime {
    server: Server,
    connection: crate::server::Connection,
    scope: RuntimeScope,
    directory: tempfile::TempDir,
    /// Keeps the installed images until the scenario ends.
    _images: tempfile::TempDir,
}

/// Starts a runtime whose root first waits for the scenario's `go` file, then
/// prewarms the provider-named daemon in a session of its own and runs
/// `after`.
///
/// Returns once the immediate check ran and found nothing, so a later
/// `Escaped` result can only come from a check made after the daemon exists.
async fn initialized_runtime(after: &str) -> StartedRuntime {
    initialized_runtime_with_grace(after, None).await
}

/// [`initialized_runtime`] with the stop grace of `stop_grace` instead of the
/// fixture's, for a scenario whose root needs time to end before the stop
/// kills it.
async fn initialized_runtime_with_grace(
    after: &str,
    stop_grace: Option<std::time::Duration>,
) -> StartedRuntime {
    started_runtime(
        |images| {
            format!(
                "until [ -e go ]; do sleep 0.02; done\n{}{after}\n",
                prewarm_daemon(&install_image(images, INITIALIZED_DAEMON))
            )
        },
        Vec::new(),
        stop_grace,
    )
    .await
}

/// Starts a runtime whose root runs `script_for(images)` once the scenario
/// writes the `go` file, declaring `helpers` as its owned placement helpers.
///
/// Returns once the immediate check ran and found nothing, so a later
/// `Escaped` result can only come from a check made after `script_for`'s
/// processes exist.
async fn started_runtime(
    script_for: impl FnOnce(&Path) -> String,
    helpers: Vec<PlacementOwnedHelper>,
    stop_grace: Option<std::time::Duration>,
) -> StartedRuntime {
    let images = pohunek_test_support::tempdir().expect("image directory");
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let script = script_for(images.path());
    let server = super::environment_fixture(directory.path(), "abcd2345")
        .await
        .expect("bind worker");
    let mut initialize = super::environment_initialize(
        super::base_environment(&[("PATH", crate::test_support::CHILD_PATH)]),
        &[],
    );
    initialize.executable = std::path::PathBuf::from("/bin/sh");
    initialize.arguments = vec!["-c".to_owned(), script];
    initialize.cwd = directory.path().to_path_buf();
    if let Some(grace) = stop_grace {
        let grace_ms = u64::try_from(grace.as_millis()).expect("grace in milliseconds");
        initialize.stop_policy = StopPolicy::new(grace_ms).expect("a nonzero stop grace");
    }
    initialize.placement_check_interval_ms = Some(
        u64::try_from(MAX_PLACEMENT_CHECK_INTERVAL.as_millis()).expect("an interval in millis"),
    );
    initialize.placement_owned_helpers = helpers;
    let (connection, lease_id) = super::controller_connection(&server);
    let initialized =
        crate::server::initialize_request(&server.shared, &connection, &lease_id, initialize)
            .await
            .expect("initialize the runtime");
    let ResponseKind::Initialized {
        worker_instance_id, ..
    } = initialized
    else {
        panic!("initialize answers Initialized: {initialized:?}");
    };
    let scope = RuntimeScope {
        lease_id,
        session_id: SessionId::new("s-114").expect("session id"),
        worker_id: WorkerId::new("worker-environment").expect("worker id"),
        worker_instance_id,
    };
    let runtime = StartedRuntime {
        server,
        connection,
        scope,
        directory,
        _images: images,
    };
    let first = wait_until("the immediate check to run", || async {
        latest(&runtime.server).await
    })
    .await;
    assert_eq!(first.outcome, PlacementOutcome::Clean, "{first:?}");
    runtime
}

impl StartedRuntime {
    /// Lets the root start its daemon and returns the daemon's pid.
    fn release_daemon(&self) -> u32 {
        std::fs::write(self.directory.path().join("go"), b"").expect("release the root");
        pid_of_image(self.directory.path(), "daemon.pid", INITIALIZED_DAEMON)
    }

    /// Lets the root run the rest of its script.
    fn release(&self) {
        std::fs::write(self.directory.path().join("go"), b"").expect("release the root");
    }

    async fn stop(&self) -> ResponseKind {
        stop_request(
            &self.server.shared,
            &self.connection,
            &self.scope,
            TransactionId::new("stop-placement").expect("transaction id"),
        )
        .await
        .expect("stop the runtime")
    }
}

use super::capture_warnings;
fn escape_warnings(capture: &super::EventCapture) -> usize {
    String::from_utf8_lossy(&capture.0.lock().expect("event capture"))
        .matches(ESCAPE_WARNING)
        .count()
}

#[tokio::test]
async fn an_escape_is_warned_once_per_generation_however_often_it_is_checked() {
    let (capture, _subscriber) = capture_warnings();
    let runtime = initialized_runtime("read -r line").await;
    let daemon = runtime.release_daemon();

    for tick in 0..3 {
        let found = report(&runtime.server).await;
        assert_eq!(found.outcome, PlacementOutcome::Escaped, "tick {tick}");
        assert_eq!(found.processes.len(), 1, "tick {tick}");
        assert_eq!(found.processes[0].pid, daemon, "tick {tick}");
    }
    assert_eq!(escape_warnings(&capture), 1);

    // The check the stop runs finds the same daemon and logs nothing more.
    assert!(matches!(runtime.stop().await, ResponseKind::Stopped { .. }));
    end(daemon);
    let after = latest(&runtime.server).await.expect("the stop keeps it");
    assert_eq!(after.outcome, PlacementOutcome::Escaped);
    assert_eq!(escape_warnings(&capture), 1);
}

#[tokio::test]
async fn a_daemon_left_at_a_stop_is_reported_by_the_check_the_stop_runs() {
    let (capture, _subscriber) = capture_warnings();
    // On the stop's signal the root ends and reaps the daemon, so the check
    // that runs when the runtime ends finds nothing: only the check the stop
    // itself runs, before it signals, can have seen the daemon.
    // The stop waits for the trap as long as a hung scenario would, so the
    // trap ends before the stop kills the root however loaded the host is.
    let runtime = initialized_runtime_with_grace(
        "trap 'kill -KILL $(cat daemon.pid); wait $(cat daemon.pid); while kill -0 $(cat daemon.pid) 2>/dev/null; do sleep 0.02; done; exit 0' HUP TERM\n\
         : > trapped\nsleep 600 &\nwait $!",
        Some(HANG_GUARD),
    )
    .await;
    runtime.release_daemon();
    assert_eq!(escape_warnings(&capture), 0, "no check saw the daemon yet");
    poll_until("the root to install its trap", || {
        runtime
            .directory
            .path()
            .join("trapped")
            .exists()
            .then_some(())
    });

    assert!(matches!(runtime.stop().await, ResponseKind::Stopped { .. }));

    // `Stopped` follows the terminal commit, which is written after the check
    // that ends the runtime. The grace outlasts the trap, so a clean commit
    // proves the root reaped the daemon and the one WARN came from the stop's
    // own check.
    assert_eq!(
        latest(&runtime.server).await.map(|report| report.outcome),
        Some(PlacementOutcome::Clean),
        "the root killed the daemon within the stop grace"
    );
    assert_eq!(escape_warnings(&capture), 1);
}

#[tokio::test]
async fn a_daemon_left_after_the_root_exits_is_reported_when_the_runtime_ends() {
    let (capture, _subscriber) = capture_warnings();
    let runtime = initialized_runtime("until [ -e end ]; do sleep 0.02; done\nexit 0").await;
    let daemon = runtime.release_daemon();
    std::fs::write(runtime.directory.path().join("end"), b"").expect("let the root exit");

    wait_until("the runtime to end", || async {
        (runtime.server.shared.state.lock().await.phase == WireRuntimePhase::Exited).then_some(())
    })
    .await;
    end(daemon);

    let found = latest(&runtime.server).await.expect("the end's check");
    assert_eq!(found.outcome, PlacementOutcome::Escaped);
    assert_eq!(found.processes.len(), 1);
    assert_eq!(found.processes[0].pid, daemon);
    assert_eq!(escape_warnings(&capture), 1);
}

/// File name of the declared helper image of the helper scenarios, named for
/// the `codex` provider of [`super::environment_initialize`].
const HELPER_IMAGE: &str = "codex-pty";

/// First argument of the declared helper image.
///
/// The holding image is a libtest binary, whose first argument is always
/// `--exact`.
const HELPER_ARGV1: &str = "--exact";

/// File name of the provider-named image the helper starts below itself.
const HELPER_CHILD_IMAGE: &str = "codex-pty-worker";

/// The `owned_helpers` declaration both helper scenarios start with.
fn declared_helper() -> Vec<PlacementOwnedHelper> {
    vec![PlacementOwnedHelper {
        executable: HELPER_IMAGE.to_owned(),
        argv1: HELPER_ARGV1.to_owned(),
    }]
}

/// Installs the declared helper image and the provider-named image it starts,
/// and returns the shell words that run the helper, without a session of its
/// own: the caller prefixes `setsid`.
///
/// The starting shell becomes the declared image through `exec`, so the helper
/// runs under the declared file name and first argument with the
/// provider-named image it started below it: a check then sees a marked
/// process of the generation outside the PTY session that descends from a
/// declared helper.
fn install_helper(images: &Path) -> String {
    let child = images.join(HELPER_CHILD_IMAGE);
    hold::install_at(&child).expect("install the helper's child image");
    let child_words = hold::shell_words_for(&child);
    let helper = images.join(HELPER_IMAGE);
    hold::install_at(&helper).expect("install the helper image");
    let helper_words = hold::shell_words_for(&helper);
    format!(
        "sh -c \"echo \\$\\$ > helper.pid; \\\n         {child_words} & echo \\$! > helper-child.pid; exec {helper_words}\" \\\n         </dev/null >/dev/null 2>&1"
    )
}

/// The script a helper scenario's root runs: `spawn` starts the declared
/// helper, then `before_clean` (the provider-named daemon of
/// [`prewarm_daemon`], or nothing), then `after`.
fn helper_script(spawn: &str, before_clean: &str, after: &str) -> String {
    format!(
        "until [ -e go ]; do sleep 0.02; done\n\
         {spawn}\n\
         until [ -e helper.pid ] && [ -e helper-child.pid ]; do sleep 0.02; done\n\
         {before_clean}{after}\n"
    )
}

/// File name of the script the interpreter-run helper is told to run.
const INTERPRETER_SCRIPT: &str = "codex-pty-script";

/// Installs a helper the runtime starts through an interpreter, and returns the
/// shell words that run it, without a session of its own: the caller prefixes
/// `setsid`.
///
/// The declared helper image stands in for the interpreter, because only an
/// image whose environment the kernel exposes can carry the generation marker
/// (a package that ships a script names `node` or `bun` there), and the script
/// path is its first argument, so the process shows the argument vector a
/// shebang produces: `[interpreter, script, argument, ..]`. Its argument vector
/// names no holding test, so the declared argument follows the script path and
/// selects the holding test beside it.
fn install_interpreter_run_helper(images: &Path) -> String {
    let interpreter = images.join(HELPER_IMAGE);
    hold::install_at(&interpreter).expect("install the interpreter image");
    let script = images.join(INTERPRETER_SCRIPT);
    std::fs::write(&script, "# a script an interpreter would run\n")
        .expect("write the script the interpreter runs");
    format!(
        "sh -c \"echo \\$\\$ > script.pid; exec {} {} {} {} {} {}\" \\\n         </dev/null >/dev/null 2>&1",
        interpreter.display(),
        script.display(),
        hold::ARGUMENTS[0],
        hold::HOLD_TEST,
        hold::ARGUMENTS[2],
        hold::HOLD_MARKER,
    )
}

/// The provider-named daemon [`prewarm_daemon`] starts.
fn undeclared_daemon(images: &Path) -> String {
    prewarm_daemon(&install_image(images, INITIALIZED_DAEMON))
}

#[tokio::test]
async fn a_declared_helper_below_the_session_reads_clean() {
    let runtime = started_runtime(
        |images| {
            let helper = install_helper(images);
            helper_script(
                &format!("setsid {helper} &"),
                "",
                "echo ready > ready\nwait",
            )
        },
        declared_helper(),
        None,
    )
    .await;
    runtime.release();
    let helper = pid_of_image(runtime.directory.path(), "helper.pid", HELPER_IMAGE);
    let child = pid_of_image(
        runtime.directory.path(),
        "helper-child.pid",
        HELPER_CHILD_IMAGE,
    );
    poll_until("the helper fixture to settle", || {
        runtime
            .directory
            .path()
            .join("ready")
            .exists()
            .then_some(())
    });

    // The helper runs in a session of its own and its child below it, so this
    // check sees both as marked processes of the generation outside the PTY
    // session that the declaration excuses.
    let found = report(&runtime.server).await;
    end(helper);
    end(child);

    assert_eq!(found.outcome, PlacementOutcome::Clean, "{found:?}");
    assert!(found.processes.is_empty(), "{found:?}");
    runtime.stop().await;
}

#[tokio::test]
async fn a_declared_helper_below_the_session_excuses_only_its_own_processes() {
    let runtime = started_runtime(
        |images| {
            let helper = install_helper(images);
            helper_script(
                &format!("setsid {helper} &"),
                &undeclared_daemon(images),
                "echo ready > ready\nwait",
            )
        },
        declared_helper(),
        None,
    )
    .await;
    runtime.release();
    let daemon = pid_of_image(runtime.directory.path(), "daemon.pid", INITIALIZED_DAEMON);
    let helper = pid_of_image(runtime.directory.path(), "helper.pid", HELPER_IMAGE);
    let child = pid_of_image(
        runtime.directory.path(),
        "helper-child.pid",
        HELPER_CHILD_IMAGE,
    );
    poll_until("the helper fixture to settle", || {
        runtime
            .directory
            .path()
            .join("ready")
            .exists()
            .then_some(())
    });

    let found = report(&runtime.server).await;
    end(helper);
    end(child);
    end(daemon);

    // The declared helper and the process below it belong to the generation;
    // the undeclared provider-named daemon does not.
    assert_eq!(found.outcome, PlacementOutcome::Escaped, "{found:?}");
    assert_eq!(found.processes.len(), 1, "{found:?}");
    assert_eq!(found.processes[0].pid, daemon, "{found:?}");
    runtime.stop().await;
}

#[tokio::test]
async fn a_declared_helper_whose_owner_ends_is_reported_again() {
    // The helper is started by an owner shell that stays alive, so the first
    // check excuses it. Killing the owner reparents the helper away from the
    // generation, and the next check reports it and the process below it.
    let runtime = started_runtime(
        |images| {
            let helper = install_helper(images);
            helper_script(
                &format!("sh -c 'setsid {helper} & wait' & echo $! > owner.pid"),
                "",
                "echo ready > ready\nread -r line",
            )
        },
        declared_helper(),
        None,
    )
    .await;
    runtime.release();
    let helper = pid_of_image(runtime.directory.path(), "helper.pid", HELPER_IMAGE);
    let child = pid_of_image(
        runtime.directory.path(),
        "helper-child.pid",
        HELPER_CHILD_IMAGE,
    );
    let owner = pid_in(runtime.directory.path(), "owner.pid");
    poll_until("the helper fixture to settle", || {
        runtime
            .directory
            .path()
            .join("ready")
            .exists()
            .then_some(())
    });

    let excused = report(&runtime.server).await;
    end(owner);
    let reported = wait_until("the helper of the dead owner to be reported", || async {
        let found = report(&runtime.server).await;
        let pids: Vec<u32> = found.processes.iter().map(|process| process.pid).collect();
        (found.outcome == PlacementOutcome::Escaped
            && pids.contains(&helper)
            && pids.contains(&child))
        .then_some(found)
    })
    .await;
    end(helper);
    end(child);

    assert_eq!(excused.outcome, PlacementOutcome::Clean, "{excused:?}");
    assert_eq!(reported.outcome, PlacementOutcome::Escaped, "{reported:?}");
    runtime.stop().await;
}

#[tokio::test]
async fn an_interpreter_run_helper_is_reported() {
    // The runtime starts its helper through an interpreter, so the process
    // shows `[interpreter, script, argument, ..]`: its program is the declared
    // one, but the declared argument sits behind the script. The declaration
    // matches a program the kernel started itself and gave the declared
    // argument at `argv[1]`, so this process stays reported while the declared
    // helper beside it is excused with the process below it.
    let runtime = started_runtime(
        |images| {
            let helper = install_helper(images);
            let script = install_interpreter_run_helper(images);
            helper_script(
                &format!("setsid {helper} &\nsetsid {script} &"),
                "",
                "until [ -e script.pid ]; do sleep 0.02; done\necho ready > ready\nwait",
            )
        },
        declared_helper(),
        None,
    )
    .await;
    runtime.release();
    let helper = pid_of_image(runtime.directory.path(), "helper.pid", HELPER_IMAGE);
    let child = pid_of_image(
        runtime.directory.path(),
        "helper-child.pid",
        HELPER_CHILD_IMAGE,
    );
    let script = pid_of_image(runtime.directory.path(), "script.pid", HELPER_IMAGE);
    poll_until("the helper fixture to settle", || {
        runtime
            .directory
            .path()
            .join("ready")
            .exists()
            .then_some(())
    });

    let found = report(&runtime.server).await;
    end(helper);
    end(child);
    end(script);

    assert_eq!(found.outcome, PlacementOutcome::Escaped, "{found:?}");
    let reported: Vec<u32> = found.processes.iter().map(|process| process.pid).collect();
    assert_eq!(reported, vec![script], "{found:?}");
    runtime.stop().await;
}

#[tokio::test]
async fn a_declared_helper_reparented_away_from_the_session_is_reported() {
    // The helper's spawning shell exits at once, so the helper is reparented
    // away from the generation although it still runs the declared image.
    let runtime = started_runtime(
        |images| {
            let helper = install_helper(images);
            helper_script(
                &format!("( setsid {helper} & )"),
                &undeclared_daemon(images),
                "echo ready > ready\nread -r line",
            )
        },
        declared_helper(),
        None,
    )
    .await;
    runtime.release();
    let daemon = pid_of_image(runtime.directory.path(), "daemon.pid", INITIALIZED_DAEMON);
    let helper = pid_of_image(runtime.directory.path(), "helper.pid", HELPER_IMAGE);
    let child = pid_of_image(
        runtime.directory.path(),
        "helper-child.pid",
        HELPER_CHILD_IMAGE,
    );
    poll_until("the helper fixture to settle", || {
        runtime
            .directory
            .path()
            .join("ready")
            .exists()
            .then_some(())
    });

    let found = report(&runtime.server).await;
    end(helper);
    end(child);

    let mut reported: Vec<u32> = found.processes.iter().map(|process| process.pid).collect();
    reported.sort_unstable();
    let mut expected = vec![helper, child, daemon];
    expected.sort_unstable();
    assert_eq!(found.outcome, PlacementOutcome::Escaped, "{found:?}");
    assert_eq!(reported, expected, "{found:?}");
    runtime.stop().await;
}
