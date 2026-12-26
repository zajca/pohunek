//! `[placement]` and owned-helper tests (moved out of `package_methods.rs`
//! for the file-size ratchet, #2702). The `placement_listener_image` fixture
//! stays in `package_methods.rs` so its test name in `scripts/test-partitions`
//! is unchanged.

use super::*;

const PLACEMENT_FEATURE: &str = "\"placement-v1\"";

/// The feature that owns `[placement] owned_helpers`.
const PLACEMENT_HELPER_FEATURE: &str = "\"placement-owned-helper-v1\"";

/// A `[placement]` table with `body` lines.
fn placement_table(body: &str) -> String {
    format!("\n[placement]\n{body}\n")
}

/// The `fixture` descriptor launching `program`, requiring `placement-v1` when
/// `requires` and followed by `table`.
fn placement_descriptor(program: &Path, requires: bool, table: &str) -> String {
    descriptor_requiring(if requires { PLACEMENT_FEATURE } else { "" }, table).replace(
        "program = \"/bin/sh\"",
        &format!("program = \"{}\"", program.display()),
    )
}

#[tokio::test]
async fn placement_declarations_install_only_in_their_valid_forms() {
    let servers = spawn_servers("pkg-placement-forms").await;
    let mut local = connect_unix(&servers.socket).await;
    let valid = [
        ("nothing", placement_table("mode = \"in_process\"")),
        (
            "args",
            placement_table("mode = \"in_process\"\nkeep_local_args = [\"--no-daemon\"]"),
        ),
    ];
    for (name, table) in &valid {
        let (_digest, result) = install_descriptor(
            &mut local,
            &servers.plugins,
            name,
            &placement_descriptor(Path::new("/bin/sh"), true, table),
            true,
        )
        .await;
        result.unwrap_or_else(|error| panic!("{name} is accepted: {error:?}"));
    }

    // A descriptor that does not list the feature stays valid without a table.
    let (_digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "additive",
        &placement_descriptor(Path::new("/bin/sh"), false, ""),
        true,
    )
    .await;
    result.expect("a descriptor without the feature is untouched");

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn placement_declarations_the_core_cannot_honour_are_refused() {
    let servers = spawn_servers("pkg-placement-refused").await;
    let mut local = connect_unix(&servers.socket).await;
    let refused = [
        ("listed-without-table", true, String::new()),
        (
            "owned-server",
            true,
            placement_table("mode = \"owned_server\""),
        ),
        (
            "both-forms",
            true,
            placement_table(
                "mode = \"in_process\"\nkeep_local_args = [\"--a\"]\nkeep_local_handler = true",
            ),
        ),
        (
            "handler-without-contributor",
            true,
            placement_table("mode = \"in_process\"\nkeep_local_handler = true"),
        ),
        (
            "empty-args",
            true,
            placement_table("mode = \"in_process\"\nkeep_local_args = []"),
        ),
        (
            "empty-token",
            true,
            placement_table("mode = \"in_process\"\nkeep_local_args = [\"\"]"),
        ),
        (
            "control-token",
            true,
            placement_table("mode = \"in_process\"\nkeep_local_args = [\"--a\\u0007\"]"),
        ),
        (
            "name-placeholder",
            true,
            placement_table("mode = \"in_process\"\nkeep_local_args = [\"{session_name}\"]"),
        ),
        (
            "no-mode",
            true,
            placement_table("keep_local_args = [\"--a\"]"),
        ),
        (
            "unknown-key",
            true,
            placement_table("mode = \"in_process\"\nsetsid = true"),
        ),
    ];
    for (name, requires, table) in &refused {
        let (_digest, result) = install_descriptor(
            &mut local,
            &servers.plugins,
            name,
            &placement_descriptor(Path::new("/bin/sh"), *requires, table),
            true,
        )
        .await;
        assert_eq!(
            result.expect_err(name).code,
            "package_descriptor_invalid",
            "{name}"
        );
    }

    // A table without its feature in `requires` is a feature-owned key.
    let (_digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "unlisted",
        &placement_descriptor(
            Path::new("/bin/sh"),
            false,
            &placement_table("mode = \"in_process\""),
        ),
        true,
    )
    .await;
    assert_eq!(
        result.expect_err("an unlisted feature").code,
        "runtime_feature_unsupported"
    );

    drop(local);
    servers.stop().await;
}

/// The `fixture` descriptor declaring `owned_helpers = body` and both placement
/// features in `requires`.
fn owned_helper_descriptor(body: &str) -> String {
    let table = placement_table(&format!("mode = \"in_process\"\nowned_helpers = {body}"));
    placement_descriptor(Path::new("/bin/sh"), false, &table).replace(
        "requires = []",
        &format!("requires = [{PLACEMENT_FEATURE}, {PLACEMENT_HELPER_FEATURE}]"),
    )
}

#[tokio::test]
async fn owned_helper_declarations_install_only_in_their_valid_forms() {
    let servers = spawn_servers("pkg-owned-helpers").await;
    let mut local = connect_unix(&servers.socket).await;

    for (name, body) in [
        "[{ executable = \"pi-pty\", argv1 = \"daemon\" }]",
        "[\n  { executable = \"a-pty\", argv1 = \"daemon\" },\n  \
         { executable = \"b-pty\", argv1 = \"daemon\" },\n  \
         { executable = \"c-pty\", argv1 = \"serve\" },\n  \
         { executable = \"d.pty\", argv1 = \"--daemon\" },\n]",
    ]
    .into_iter()
    .enumerate()
    {
        let name = format!("accepted-{name}");
        let (_digest, result) = install_descriptor(
            &mut local,
            &servers.plugins,
            &name,
            &owned_helper_descriptor(body),
            true,
        )
        .await;
        result.unwrap_or_else(|error| panic!("{name} is accepted: {error:?}"));
    }

    // The key belongs to its feature, so a descriptor that lists only
    // `placement-v1` cannot declare helpers.
    let table = placement_table(
        "mode = \"in_process\"\nowned_helpers = [{ executable = \"pi-pty\", argv1 = \"daemon\" }]",
    );
    let (_digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "without-its-feature",
        &placement_descriptor(Path::new("/bin/sh"), true, &table),
        true,
    )
    .await;
    assert_eq!(
        result.expect_err("a helper needs its feature").code,
        "runtime_feature_unsupported"
    );

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn owned_helper_declarations_the_core_cannot_honour_are_refused() {
    let servers = spawn_servers("pkg-owned-helpers-refused").await;
    let mut local = connect_unix(&servers.socket).await;
    let refused = [
        ("empty", "[]"),
        (
            "five",
            "[\n  { executable = \"a\", argv1 = \"x\" },\n  \
                 { executable = \"b\", argv1 = \"x\" },\n  \
                 { executable = \"c\", argv1 = \"x\" },\n  \
                 { executable = \"d\", argv1 = \"x\" },\n  \
                 { executable = \"e\", argv1 = \"x\" },\n]",
        ),
        (
            "twice",
            "[\n  { executable = \"pi-pty\", argv1 = \"daemon\" },\n  \
                 { executable = \"pi-pty\", argv1 = \"daemon\" },\n]",
        ),
        (
            "path",
            "[{ executable = \"/usr/bin/pi-pty\", argv1 = \"daemon\" }]",
        ),
        ("dot-dot", "[{ executable = \"..\", argv1 = \"daemon\" }]"),
        ("space", "[{ executable = \"pi pty\", argv1 = \"daemon\" }]"),
        ("empty-argv1", "[{ executable = \"pi-pty\", argv1 = \"\" }]"),
        (
            "control-argv1",
            "[{ executable = \"pi-pty\", argv1 = \"da\\u0007emon\" }]",
        ),
        (
            "unknown-key",
            "[{ executable = \"pi-pty\", argv1 = \"daemon\", owner = \"me\" }]",
        ),
    ];
    for (name, body) in refused {
        let (_digest, result) = install_descriptor(
            &mut local,
            &servers.plugins,
            name,
            &owned_helper_descriptor(body),
            true,
        )
        .await;
        assert_eq!(
            result.expect_err(name).code,
            "package_descriptor_invalid",
            "{name}"
        );
    }

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn keep_local_args_follow_each_launch_and_are_not_frozen() {
    let servers = spawn_servers_over("pkg-placement-args", Some("")).await;
    let mut local = connect_unix(&servers.socket).await;
    let cwd = servers
        .plugins
        .parent()
        .expect("the socket directory")
        .to_path_buf();
    let program = argv_program(&servers.plugins);
    let table = placement_table("mode = \"in_process\"\nkeep_local_args = [\"--keep-local\"]");
    let document = placement_descriptor(&program, true, &table);
    let (_digest, installed) = install_descriptor(
        &mut local,
        &servers.plugins,
        "agent-placement",
        &document,
        false,
    )
    .await;
    installed.expect("the package installs");

    let created = start_named_session(&mut local, RUNTIME, &cwd, None).await;
    let argv = printed_argv(&mut local, &created).await;
    assert_eq!(
        without_reference(&argv, &["--session-id"]),
        strings(&["--model", "fast", "--keep-local", "--session-id"])
    );

    let _: protocol::SessionStopResult =
        call(&mut local, method::SESSION_STOP, json!(created)).await;
    let resumed: protocol::SessionResumeResult =
        call(&mut local, method::SESSION_RESUME, json!(created)).await;
    let argv = printed_argv(&mut local, &resumed.session.id).await;
    assert_eq!(
        without_reference(&argv, &["--session"]),
        strings(&["--model", "fast", "--keep-local", "--session"])
    );

    assert!(
        !store_text(&servers).contains("--keep-local"),
        "the persisted resume snapshot holds no keep-local argument"
    );
    let _: protocol::SessionStopResult =
        call(&mut local, method::SESSION_STOP, json!(resumed.session.id)).await;
    drop(local);
    servers.stop().await;
}

/// Removes the listener images' barrier and kills the escaped processes when
/// dropped, so a failing scenario leaves nothing behind.
#[cfg(target_os = "linux")]
struct EscapeCleanup {
    barrier: PathBuf,
    /// Pids the fixture published, killed on drop; recorded as they appear
    /// because the scenario directory is gone by the time the guard drops.
    pids: std::cell::RefCell<Vec<i32>>,
}

#[cfg(target_os = "linux")]
impl Drop for EscapeCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.barrier);
        for pid in self.pids.borrow().iter() {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(*pid),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
    }
}

/// The pid a published fixture file holds, recorded for cleanup.
#[cfg(target_os = "linux")]
fn published_pid(directory: &Path, name: &str, cleanup: &EscapeCleanup) -> u32 {
    let pid =
        pohunek_test_support::wait::poll_until(&format!("the fixture to publish {name}"), || {
            std::fs::read_to_string(directory.join(name))
                .ok()
                .and_then(|text| text.trim().parse::<u32>().ok())
        });
    cleanup
        .pids
        .borrow_mut()
        .push(i32::try_from(pid).expect("a process id"));
    pid
}

/// The session's latest placement check, as `session.inspect` reports it.
#[cfg(target_os = "linux")]
async fn placement_of<S>(
    framed: &mut Framed<S, LinesCodec>,
    id: &protocol::SessionId,
) -> Option<protocol::SessionPlacement>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let info: protocol::SessionInfo = call(framed, method::SESSION_INSPECT, json!(id)).await;
    info.placement
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_daemon_the_agent_prewarms_is_reported_and_one_that_stays_in_the_tree_is_not() {
    let servers = spawn_servers_configured("pkg-placement-escape", Some(""), |config| {
        config.placement_check_interval = std::time::Duration::from_millis(50);
    })
    .await;
    let mut local = connect_unix(&servers.socket).await;
    let directory = servers
        .plugins
        .parent()
        .expect("the socket directory")
        .to_path_buf();
    let barrier = directory.join("barrier");
    std::fs::create_dir(&barrier).expect("create the barrier");
    let cleanup = EscapeCleanup {
        barrier: barrier.clone(),
        pids: std::cell::RefCell::default(),
    };
    let image = std::env::current_exe().expect("this test binary");
    let image = image.display();
    let dir = directory.display();
    // The provider-named daemon is the holding image installed under the
    // provider's name: one process that ends by itself.
    let daemon_path = directory.join("pi-daemon");
    pohunek_test_support::hold::install_at(&daemon_path).expect("install the holding image");
    let daemon_words = pohunek_test_support::hold::shell_words_for(&daemon_path);
    // In order: a listening image that stays in the tree, a `setsid` wrapper
    // that neither listens nor is named for the provider, a double-forked
    // listening image in a session of its own, and a daemon image named for the
    // provider (the runtime is `pi`) in a session of its own. Each step waits
    // for the previous process to publish its pid, so the escape is only
    // reported by a check that already judged the processes that stay.
    let filter = listener_filter();
    let script = format!(
        "#!/bin/sh\n\
         cd {dir}\n\
         wait_for() {{ until [ -e \"$1\" ]; do /bin/sleep 0.02; done; }}\n\
         sh -c 'echo $$ > tree.pid; exec {image} {filter} --ignored --nocapture {dir}/tree.sock {barrier}' </dev/null >/dev/null 2>&1 &\n\
         wait_for tree.pid\n\
         /usr/bin/setsid sh -c 'echo $$ > wrapper.pid; exec /bin/sleep 600' </dev/null >/dev/null 2>&1 &\n\
         wait_for wrapper.pid\n\
         ( /usr/bin/setsid sh -c 'echo $$ > listener.pid; exec {image} {filter} --ignored --nocapture {dir}/escaped.sock {barrier}' </dev/null >/dev/null 2>&1 & )\n\
         wait_for listener.pid\n\
         /usr/bin/setsid sh -c \"echo \\$\\$ > daemon.pid; exec {daemon_words}\" &\n\
         wait_for daemon.pid\n\
         exec /bin/sleep 600\n",
        barrier = barrier.display(),
        filter = filter.join(" "),
    );
    let program = write_program(&servers.plugins, "agent-escape", &script);
    let table = placement_table("mode = \"in_process\"");
    let (_digest, installed) = install_descriptor(
        &mut local,
        &servers.plugins,
        "agent-escape",
        &placement_descriptor(&program, true, &table),
        false,
    )
    .await;
    installed.expect("the package installs");

    let id = start_named_session(&mut local, RUNTIME, &directory, None).await;
    let tree = published_pid(&directory, "tree.pid", &cleanup);
    let wrapper = published_pid(&directory, "wrapper.pid", &cleanup);
    let listener = published_pid(&directory, "listener.pid", &cleanup);
    let daemon = published_pid(&directory, "daemon.pid", &cleanup);

    let shared = tokio::sync::Mutex::new(&mut local);
    let shared = &shared;
    let session = &id;
    let found = pohunek_test_support::wait::wait_until(
        "the worker to report both escaped processes",
        || async move {
            let mut framed = shared.lock().await;
            let placement = placement_of(&mut **framed, session).await?;
            (placement.outcome == "escaped" && placement.processes.len() == 2).then_some(placement)
        },
    )
    .await;
    let mut reported: Vec<u32> = found.processes.iter().map(|process| process.pid).collect();
    reported.sort_unstable();
    let mut expected = vec![listener, daemon];
    expected.sort_unstable();
    assert_eq!(
        reported, expected,
        "{found:?} (tree {tree}, wrapper {wrapper})"
    );

    let report: protocol::DaemonDoctorResult =
        call(&mut local, method::DAEMON_DOCTOR, Value::Null).await;
    let doctor = report
        .report
        .checks
        .iter()
        .find(|check| check.name == "placement_escape")
        .expect("doctor carries the placement check");
    assert_eq!(doctor.status, protocol::DoctorStatus::Warn);
    assert!(
        doctor.detail.contains(&daemon.to_string())
            && doctor.detail.contains(&listener.to_string()),
        "{doctor:?}"
    );

    let _: protocol::SessionStopResult = call(&mut local, method::SESSION_STOP, json!(id)).await;
    drop(local);
    servers.stop().await;
}

/// A session that stays in its tree makes the doctor's placement check `ok`
/// once the worker has judged it, and counts the session.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_session_that_stays_in_its_tree_leaves_the_doctor_placement_check_ok() {
    let servers = spawn_servers_configured("pkg-placement-clean", Some(""), |config| {
        config.placement_check_interval = std::time::Duration::from_millis(50);
    })
    .await;
    let mut local = connect_unix(&servers.socket).await;
    let cwd = servers
        .plugins
        .parent()
        .expect("the socket directory")
        .to_path_buf();
    let program = argv_program(&servers.plugins);
    let table = placement_table("mode = \"in_process\"");
    let (_digest, installed) = install_descriptor(
        &mut local,
        &servers.plugins,
        "agent-placement-clean",
        &placement_descriptor(&program, true, &table),
        false,
    )
    .await;
    installed.expect("the package installs");

    let id = start_named_session(&mut local, RUNTIME, &cwd, None).await;
    let shared = tokio::sync::Mutex::new(&mut local);
    let shared = &shared;
    let session = &id;
    let judged =
        pohunek_test_support::wait::wait_until("the worker to judge the session", || async move {
            let mut framed = shared.lock().await;
            placement_of(&mut **framed, session).await
        })
        .await;
    assert_eq!(judged.outcome, "clean", "{judged:?}");
    assert!(judged.processes.is_empty(), "{judged:?}");

    let report: protocol::DaemonDoctorResult =
        call(&mut local, method::DAEMON_DOCTOR, Value::Null).await;
    let doctor = report
        .report
        .checks
        .iter()
        .find(|check| check.name == "placement_escape")
        .expect("doctor carries the placement check");
    assert_eq!(doctor.status, protocol::DoctorStatus::Ok, "{doctor:?}");
    assert!(doctor.detail.starts_with("1 live session(s)"), "{doctor:?}");

    let _: protocol::SessionStopResult = call(&mut local, method::SESSION_STOP, json!(id)).await;
    drop(local);
    servers.stop().await;
}

// ---------------------------------------------------------------------------
// `[placement] owned_helpers`: helper processes the agent owns.
// ---------------------------------------------------------------------------

/// File name of the declared helper image of the owned-helper scenario, named
/// for the `pi` provider of the fixture runtime.
#[cfg(target_os = "linux")]
const OWNED_HELPER_IMAGE: &str = "pi-pty";

/// File name of an undeclared provider-named daemon of the same scenario.
#[cfg(target_os = "linux")]
const UNDECLARED_DAEMON_IMAGE: &str = "pi-hub";

/// A runtime whose agent starts the declared helper and an undeclared daemon,
/// both in a session of their own, and holds.
#[cfg(target_os = "linux")]
fn owned_helper_script(directory: &Path) -> String {
    format!(
        "#!/bin/sh\n\
         cd {dir}\n\
         /usr/bin/setsid '{helper}' {args} &\n\
         echo $! > helper.pid\n\
         /usr/bin/setsid '{daemon}' {args} &\n\
         echo $! > daemon.pid\n\
         printf '\\033[?2004h'\n\
         while IFS= read -r line; do :; done\n",
        dir = directory.display(),
        helper = directory.join(OWNED_HELPER_IMAGE).display(),
        daemon = directory.join(UNDECLARED_DAEMON_IMAGE).display(),
        args = pohunek_test_support::hold::shell_arguments(),
    )
}

/// A session of a runtime that declares its helper reports the undeclared
/// daemon beside it and leaves the declared helper alone.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_declared_owned_helper_is_not_reported_beside_an_undeclared_daemon() {
    let servers = spawn_servers_configured("pkg-owned-helper", Some(""), |config| {
        config.placement_check_interval = std::time::Duration::from_millis(50);
    })
    .await;
    let mut local = connect_unix(&servers.socket).await;
    let directory = servers
        .plugins
        .parent()
        .expect("the socket directory")
        .to_path_buf();
    let cleanup = EscapeCleanup {
        barrier: directory.join("barrier"),
        pids: std::cell::RefCell::default(),
    };
    for image in [OWNED_HELPER_IMAGE, UNDECLARED_DAEMON_IMAGE] {
        let path = directory.join(image);
        pohunek_test_support::hold::install_at(&path).expect("install the holding image");
    }
    let program = write_program(
        &servers.plugins,
        "agent-owned-helper",
        &owned_helper_script(&directory),
    );
    let table = placement_table(&format!(
        "mode = \"in_process\"\nowned_helpers = [{{ executable = \"{OWNED_HELPER_IMAGE}\", argv1 = \"{}\" }}]",
        pohunek_test_support::hold::ARGUMENTS[0]
    ));
    let document = placement_descriptor(&program, false, &table).replace(
        "requires = []",
        &format!("requires = [{PLACEMENT_FEATURE}, {PLACEMENT_HELPER_FEATURE}]"),
    );
    let (_digest, installed) = install_descriptor(
        &mut local,
        &servers.plugins,
        "agent-owned-helper",
        &document,
        false,
    )
    .await;
    installed.expect("the package installs");

    let id = start_named_session(&mut local, RUNTIME, &directory, None).await;
    let helper = published_pid(&directory, "helper.pid", &cleanup);
    let daemon = published_pid(&directory, "daemon.pid", &cleanup);

    let shared = tokio::sync::Mutex::new(&mut local);
    let shared = &shared;
    let session = &id;
    let found = pohunek_test_support::wait::wait_until(
        "the worker to report the undeclared daemon beside the helper",
        || async move {
            let mut framed = shared.lock().await;
            let placement = placement_of(&mut **framed, session).await?;
            (placement.outcome == "escaped" && placement.processes.len() == 1).then_some(placement)
        },
    )
    .await;

    assert_eq!(
        found.processes[0].pid, daemon,
        "{found:?} (declared helper {helper})"
    );
    let _: protocol::SessionStopResult = call(&mut local, method::SESSION_STOP, json!(id)).await;
    drop(local);
    servers.stop().await;
}
