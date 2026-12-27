//! `sandbox.status` and `sandbox.setup` through a daemon's control socket.
//!
//! The setup with real files needs KVM and the `POHUNEK_SANDBOX_*` files of the
//! machine scenarios, and says when it was skipped.

// Rust guideline compliant 2026-12-22

use std::path::{Path, PathBuf};

use pohunek_daemon::sandbox_host::{MachineSize, SandboxHostConfig};
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use pohunek_daemon::sandbox_host::{SandboxHost, Work};
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use pohunek_sandbox::import::GONE_WITH_MEMORY;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use pohunek_sandbox::Checkout;
use protocol::{method, DaemonDoctorResult, DoctorStatus, SandboxSetupState, SandboxStatus};
use serde_json::json;
use tokio::net::UnixStream;
use tokio_util::codec::{Framed, LinesCodec};

use crate::package_methods::{call, connect_unix, refused, spawn_servers_over};
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use crate::package_methods::{connect_tcp, spawn_servers_configured};

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "support/official_runtimes.rs"]
mod official_runtimes;

/// The kernel, root image, monitor, CPU helper, guest helper and supervisor the
/// machine scenarios run with, or `None` with a message when they are not named.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) fn machine_files() -> Option<[PathBuf; 6]> {
    let files = [
        std::env::var_os("POHUNEK_SANDBOX_KERNEL"),
        std::env::var_os("POHUNEK_SANDBOX_ROOTFS"),
        std::env::var_os("POHUNEK_SANDBOX_FIRECRACKER"),
        std::env::var_os("POHUNEK_SANDBOX_CPU_HELPER"),
        std::env::var_os("POHUNEK_SANDBOX_GUEST"),
        std::env::var_os("POHUNEK_SANDBOX_SUPERVISOR"),
    ]
    .map(|value| value.map(PathBuf::from));
    let [Some(kernel), Some(rootfs), Some(monitor), Some(helper), Some(guest), Some(supervisor)] =
        files
    else {
        assert!(
            std::env::var_os("POHUNEK_SANDBOX_E2E").is_none(),
            "this host must run the machine scenarios, but its files are not named"
        );
        eprintln!("SKIPPED, needs KVM and the POHUNEK_SANDBOX_* files");
        return None;
    };
    Some([kernel, rootfs, monitor, helper, guest, supervisor])
}

/// The outcome of the `sandbox` check of `daemon.doctor`, when it has one.
pub(crate) async fn doctor_sandbox(
    local: &mut Framed<UnixStream, LinesCodec>,
) -> Option<DoctorStatus> {
    let result: DaemonDoctorResult = call(local, method::DAEMON_DOCTOR, json!(null)).await;
    result
        .report
        .checks
        .into_iter()
        .find(|check| check.name == "sandbox")
        .map(|check| check.status)
}

pub(crate) fn config(directory: &Path, supervisor: PathBuf, guest: PathBuf) -> SandboxHostConfig {
    SandboxHostConfig {
        // Never the home of whoever runs the scenarios.
        home: directory.join("home"),
        read: vec![directory.join("shared")],
        // Far above what any build of a scenario takes.
        create_budget: pohunek_daemon::sandbox_host::DEFAULT_CREATE_BUDGET,
        part_deadline: pohunek_daemon::sandbox_host::DEFAULT_PART_DEADLINE,
        tool_spare_bytes: pohunek_daemon::sandbox_host::TOOL_SPARE_BYTES,
        host_root: PathBuf::from("/"),
        // Long enough that a scenario sees one idle export of a session.
        idle_export_interval: std::time::Duration::from_mins(10),
        directory: directory.join("sandbox"),
        supervisor,
        guest,
        machine: MachineSize {
            cpus: 1,
            memory_mib: 512,
            disk_mib: 256,
        },
        network: pohunek_sandbox::egress::Policy::default(),
        config_error: None,
    }
}

#[tokio::test]
async fn a_daemon_without_the_sandbox_or_its_programs_installs_nothing() {
    let servers = spawn_servers_over("sandbox-none", None).await;
    let mut local = connect_unix(&servers.socket).await;
    let directory = pohunek_test_support::tempdir().expect("fixture directory");

    let off: SandboxStatus = call(&mut local, method::SANDBOX_STATUS, json!(null)).await;
    assert_eq!(off.state, SandboxSetupState::Off);
    assert!(off.downloads.is_empty(), "{off:?}");
    let refusal = refused(&mut local, method::SANDBOX_SETUP, json!({})).await;
    assert_eq!(refusal.code, "sandbox_unavailable");

    let absent = directory.path().join("pohunek-sandbox");
    servers
        .registry
        .enable_sandbox(config(directory.path(), absent.clone(), absent.clone()));
    let status: SandboxStatus = call(&mut local, method::SANDBOX_STATUS, json!(null)).await;
    assert_eq!(status.state, SandboxSetupState::Unavailable);
    let what = status.what.expect("what is missing");
    // A host that runs no sandbox says so instead of naming the programs.
    let missing = if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        absent.display().to_string()
    } else {
        "Linux x86_64 only".to_owned()
    };
    assert!(what.contains(&missing), "{what}");
    assert!(status.remedy.is_some() && status.downloads.is_empty());
    assert!(!directory.path().join("sandbox").exists());
}

/// A status says what a session is given, which image it boots and that the
/// kernel of this host predates fixes a sandbox relies on.
#[tokio::test]
async fn a_status_names_the_limits_the_image_and_an_old_host_kernel() {
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let absent = directory.path().join("pohunek-sandbox");
    let release = directory.path().join("proc/sys/kernel/osrelease");
    std::fs::create_dir_all(release.parent().expect("a folder")).expect("create");
    for (version, warned) in [
        ("6.12.40-1-lts\n", true),
        ("6.12.101\n", false),
        ("6.17.9-generic\n", true),
        ("7.2.0\n", false),
    ] {
        let servers = spawn_servers_over("sandbox-kernel", None).await;
        let mut local = connect_unix(&servers.socket).await;
        std::fs::write(&release, version).expect("write the release");
        let mut settings = config(directory.path(), absent.clone(), absent.clone());
        settings.host_root = directory.path().to_path_buf();
        servers.registry.enable_sandbox(settings);
        let status: SandboxStatus = call(&mut local, method::SANDBOX_STATUS, json!(null)).await;
        let limits = status.limits.expect("the limits");
        assert_eq!(
            (limits.cpus, limits.memory_mib, limits.disk_mib),
            (1, 512, 256)
        );
        let image = status.image.expect("the image");
        assert_eq!(image.len(), 64, "{image}");
        assert_eq!(
            status
                .kernel_warning
                .as_deref()
                .is_some_and(|warning| warning.contains("CVE-2026-53359")),
            warned,
            "{version}: {:?}",
            status.kernel_warning
        );
    }
}

/// An instance for a repository: its seed holds the base commit's history and
/// nothing else of the repository.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn instance_for_a_repository(directory: &Path, config: SandboxHostConfig) {
    let repository = directory.join("repository");
    std::fs::create_dir(&repository).expect("create the repository");
    let git = |arguments: &[&str]| {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&repository)
            .args([
                "-c",
                "user.name=Owner",
                "-c",
                "user.email=owner@example.invalid",
            ])
            .args(arguments)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .expect("run git");
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        String::from_utf8(output.stdout)
            .expect("text")
            .trim()
            .to_owned()
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["commit", "-q", "--allow-empty", "-m", "base"]);
    let base = git(&["rev-parse", "HEAD"]);
    git(&["checkout", "-q", "-b", "other"]);
    git(&["commit", "-q", "--allow-empty", "-m", "elsewhere"]);
    let elsewhere = git(&["rev-parse", "HEAD"]);
    let work = Work {
        git: PathBuf::from("/usr/bin/git"),
        repository: repository.clone(),
        checkout: Checkout {
            path: "/home/owner/work".to_owned(),
            commit: base.clone(),
            branch: "sandbox/scenario".to_owned(),
            author_name: "Owner".to_owned(),
            author_email: "owner@example.invalid".to_owned(),
            started: 0,
            extra_ref: None,
        },
    };
    let host = SandboxHost::new(config);
    let prepared = host
        .prepare("s-01PREPARED", &work, None)
        .await
        .expect("prepare an instance");
    assert_eq!(prepared.launch.instance, "s-01PREPARED");
    assert_eq!(
        prepared.launch.arguments.first().map(String::as_str),
        Some("run")
    );
    let seed = directory.join("sandbox/seeds").join(format!("{base}.git"));
    let has = |object: &str| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(&seed)
            .args(["cat-file", "-e", object])
            .status()
            .expect("run git")
            .success()
    };
    assert!(has(&base), "the base commit is in the seed");
    assert!(!has(&elsewhere), "nothing else is");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
async fn a_setup_installs_only_the_pinned_files_and_makes_the_host_ready() {
    let Some([kernel, rootfs, monitor, helper, guest, supervisor]) = machine_files() else {
        return;
    };
    let servers = spawn_servers_over("sandbox-setup", None).await;
    let mut local = connect_unix(&servers.socket).await;
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    servers
        .registry
        .enable_sandbox(config(directory.path(), supervisor.clone(), guest.clone()));

    let fresh: SandboxStatus = call(&mut local, method::SANDBOX_STATUS, json!(null)).await;
    assert_eq!(fresh.state, SandboxSetupState::NotSetUp, "{fresh:?}");
    assert_eq!(fresh.downloads.len(), 3, "{fresh:?}");

    assert_eq!(doctor_sandbox(&mut local).await, None, "never set up");

    // What a client hands over: every file under the name the daemon gave it.
    let source = directory.path().join("source");
    std::fs::create_dir(&source).expect("create the source directory");
    let given = [
        ("firecracker", &monitor),
        ("cpu-template-helper", &helper),
        ("rootfs-x86_64.ext4", &rootfs),
    ];
    for (name, path) in given {
        std::os::unix::fs::symlink(path, source.join(name)).expect("link a file");
    }
    let mut altered = std::fs::read(&kernel).expect("read the kernel");
    altered[0] ^= 1;
    std::fs::write(source.join("kernel-x86_64"), altered).expect("write an altered kernel");
    let params = json!({ "source_directory": source });
    let mut remote = connect_tcp(servers.addr).await;
    let refusal = refused(&mut remote, method::SANDBOX_SETUP, params.clone()).await;
    assert_eq!(refusal.code, "local_only_method");
    let refusal = refused(&mut local, method::SANDBOX_SETUP, params.clone()).await;
    assert_eq!(refusal.code, "sandbox_unavailable");
    assert!(refusal.msg.contains("not the released file"), "{refusal:?}");
    let still: SandboxStatus = call(&mut local, method::SANDBOX_STATUS, json!(null)).await;
    assert_eq!(still.state, SandboxSetupState::NotSetUp);
    let missing: Vec<_> = still
        .downloads
        .iter()
        .flat_map(|download| &download.files)
        .map(|file| file.name.as_str())
        .collect();
    assert!(missing.contains(&"kernel-x86_64"), "{missing:?}");

    std::fs::copy(&kernel, source.join("kernel-x86_64")).expect("copy the kernel");
    let ready: SandboxStatus = call(&mut local, method::SANDBOX_SETUP, params).await;
    assert_eq!(ready.state, SandboxSetupState::Ready, "{ready:?}");
    assert!(ready.version.is_some(), "{ready:?}");
    let again: SandboxStatus = call(&mut local, method::SANDBOX_STATUS, json!(null)).await;
    assert_eq!(again.state, SandboxSetupState::Ready, "{again:?}");
    let repeated: SandboxStatus = call(&mut local, method::SANDBOX_SETUP, json!({})).await;
    assert_eq!(repeated.state, SandboxSetupState::Ready, "{repeated:?}");

    assert_eq!(doctor_sandbox(&mut local).await, Some(DoctorStatus::Ok));

    let files = config(directory.path(), supervisor, guest);
    instance_for_a_repository(directory.path(), files).await;

    // A damaged file is asked for again, and replaced.
    let installed = std::fs::read_dir(directory.path().join("sandbox/images"))
        .expect("the installed files")
        .map(|entry| entry.expect("an entry").path().join("kernel-x86_64"))
        .find(|path| path.is_file())
        .expect("the installed kernel");
    let mut damaged = std::fs::read(&installed).expect("read the installed kernel");
    damaged[0] ^= 1;
    std::fs::remove_file(&installed).expect("remove it");
    std::fs::write(&installed, damaged).expect("damage it");
    let broken: SandboxStatus = call(&mut local, method::SANDBOX_STATUS, json!(null)).await;
    assert_eq!(broken.state, SandboxSetupState::NotSetUp, "{broken:?}");
    let again: Vec<_> = broken
        .downloads
        .iter()
        .flat_map(|download| &download.files)
        .map(|file| file.name.as_str())
        .collect();
    assert_eq!(again, ["kernel-x86_64"]);
    assert_eq!(doctor_sandbox(&mut local).await, Some(DoctorStatus::Warn));
    let params = json!({ "source_directory": source });
    let repaired: SandboxStatus = call(&mut local, method::SANDBOX_SETUP, params).await;
    assert_eq!(repaired.state, SandboxSetupState::Ready, "{repaired:?}");
}

/// The environment of a daemon that holds what no guest may get, with invented
/// values.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn with_host_variables(
    environment: &pohunek_test_support::env::TestEnv,
) -> std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString> {
    let mut variables = environment.environment().clone();
    for name in [
        "SSH_AUTH_SOCK",
        "DBUS_SESSION_BUS_ADDRESS",
        "XDG_RUNTIME_DIR",
        "INVENTED_HOST_VARIABLE",
    ] {
        variables.insert(name.into(), "/nowhere/invented".into());
    }
    variables
}

/// Daemon, control connection, and fixture directories for a sandbox scenario.
/// Fields drop in declaration order: the connection and daemon servers stop
/// before the temporary directories they use are removed.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
struct SandboxRunFixture {
    local: Framed<UnixStream, LinesCodec>,
    servers: crate::package_methods::Servers,
    _host_environment: pohunek_test_support::env::TestEnv,
    directory: tempfile::TempDir,
}

/// Starts a daemon configured with an installed agent catalog, scrubbed host
/// variables, and a ready sandbox, or returns `None` when the host lacks the
/// machine files.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn start_sandbox_run(tag: &str) -> Option<SandboxRunFixture> {
    let [kernel, rootfs, monitor, helper, guest, supervisor] = machine_files()?;
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let worktrees = directory.path().join("worktrees");
    // With an agent runtime installed, a sandbox can be asked for one.
    let catalog = official_runtimes::OfficialCatalog::new();
    let host_environment = pohunek_test_support::env::TestEnv::new().expect("an environment");
    let variables = with_host_variables(&host_environment);
    let servers = spawn_servers_configured(tag, Some(""), |config| {
        config.catalog_trust = catalog.trust();
        config.worktree_root = Some(worktrees);
        config.supervision = config.supervision.take().map(|supervision| {
            supervision.with_environment_source(pohunek_daemon::runtime::EnvironmentSource::fixed(
                variables,
            ))
        });
        // Far too short for a machine to stop in: a sandboxed session does
        // not take the stop bound of a host one.
        config.stop_grace = std::time::Duration::from_millis(1);
    })
    .await;
    catalog.install(&servers.registry, directory.path()).await;
    let mut local = connect_unix(&servers.socket).await;
    servers
        .registry
        .enable_sandbox(config(directory.path(), supervisor, guest));
    set_up(
        &mut local,
        directory.path(),
        [&monitor, &helper, &rootfs, &kernel],
    )
    .await;
    Some(SandboxRunFixture {
        directory,
        _host_environment: host_environment,
        servers,
        local,
    })
}

/// A sandboxed `shell` session through the daemon: the program runs in the
/// guest, in a clone of the repository, with nothing of the host's environment
/// beyond the allowed names.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
async fn a_sandboxed_session_runs_in_its_guest_and_its_clone() {
    let Some(mut fixture) = start_sandbox_run("sandbox-run").await else {
        return;
    };
    let directory = fixture.directory.path();

    offers_sandboxes(&mut fixture.local).await;

    let repository = host_repository(directory);
    tool_folders(directory);

    refuses_a_host_profile(
        &mut fixture.local,
        &fixture.servers.agents,
        &fixture.servers.plugins,
        &repository,
    )
    .await;

    let created: protocol::SessionNewResult = call(
        &mut fixture.local,
        method::SESSION_NEW,
        json!({"agent": "shell", "cols": 100, "rows": 30, "sandbox": true, "repo": repository,
               "name": "scenario"}),
    )
    .await;
    let session = created.session;
    let sandbox = session.sandbox.as_deref().expect("a sandboxed session");
    assert_eq!(sandbox.branch, "sandbox/scenario");
    assert!(session.worktree_path.is_none(), "{session:?}");
    assert!(!session.cwd.exists(), "the directory is in the guest");
    let home = directory.join("home");
    says_what_it_left_out(&session);
    the_guest_answers(&mut fixture.local, &fixture.servers.socket, &home, &session).await;
    the_refused_connections_are_listed(&mut fixture.local, &fixture.servers.socket, &session).await;
    // What the host has now is not what the session was created with.
    std::fs::write(
        home.join(".cargo/bin/hello-tool"),
        "#!/bin/sh\necho tool:changed\n",
    )
    .expect("change the tool");

    stop_keeps_the_last_writes(
        &mut fixture.local,
        &fixture.servers.socket,
        directory,
        &session,
    )
    .await;
    resume_runs_on_the_same_disk(&mut fixture.local, &fixture.servers.socket, &session).await;
    a_stop_of_the_job_ends_the_machine_first(
        &mut fixture.local,
        &fixture.servers.socket,
        directory,
        &session,
    )
    .await;
    removal_deletes_the_disk_on_request(&mut fixture.local, directory, &session).await;
}

/// Work taken from sandboxed sessions is judged, secret folders are refused,
/// pinned toolchains and named/origin checkouts are honored, and required
/// repositories are sandboxed unasked.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
async fn sandboxed_session_work_is_taken_and_judged() {
    let Some(mut fixture) = start_sandbox_run("sandbox-work").await else {
        return;
    };
    let directory = fixture.directory.path();
    let repository = host_repository(directory);
    tool_folders(directory);

    takes_work_of_the_sessions(
        &mut fixture.local,
        &fixture.servers.socket,
        directory,
        &repository,
    )
    .await;
    refuses_a_secret_folder(&mut fixture.local, directory, &repository).await;
    takes_the_pinned_toolchain(
        &mut fixture.local,
        &fixture.servers.socket,
        directory,
        &repository,
    )
    .await;
    starts_from_the_named_checkout(&mut fixture.local, directory, &repository).await;
    starts_from_what_origin_holds(
        &mut fixture.local,
        &fixture.servers.socket,
        directory,
        &repository,
    )
    .await;
    a_required_repository_is_sandboxed_unasked(&mut fixture.local, &repository).await;
}

/// A submodule whose folder holds work of its own, under a commit pointer the
/// session never moved: nothing of it comes out, so the session is not removed.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
async fn a_submodule_with_its_own_work_is_kept() {
    let Some(mut fixture) = start_sandbox_run("sandbox-submodule").await else {
        return;
    };
    check_submodule_with_its_own_work_is_kept(
        &mut fixture.local,
        &fixture.servers.socket,
        fixture.directory.path(),
    )
    .await;
}

/// Drives the submodule, linked-worktree, memory-worktree, and slow-repository
/// retention scenarios against an already-ready sandbox daemon.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn check_submodule_with_its_own_work_is_kept(
    local: &mut Framed<UnixStream, LinesCodec>,
    socket: &Path,
    directory: &Path,
) {
    let repository = directory.join("with-submodule");
    let given = repository_with_a_submodule(&repository);
    let created: protocol::SessionNewResult = call(
        local,
        method::SESSION_NEW,
        json!({"agent": "shell", "cols": 100, "rows": 30, "sandbox": true, "repo": repository,
               "name": "submodule"}),
    )
    .await;
    let session = created.session;
    let _: serde_json::Value = call(
        local,
        method::SESSION_INPUT,
        json!({"session_id": session.id,
               "text": "mkdir -p vendor && git init -q vendor && echo x > vendor/work && echo wr-ote"}),
    )
    .await;
    pohunek_test_support::wait::wait_until("the file to be written", || {
        read_screen(socket, &session.id, &["\nwr-ote"])
    })
    .await;
    let _: serde_json::Value = call(local, method::SESSION_STOP, json!(session.id)).await;
    let (_, result) = result_of(local, &session.id).await;
    assert_eq!(result.left_out, ["vendor"], "{result:?}");

    let refusal = refused(local, method::SESSION_REMOVE, json!(session.id)).await;
    assert_eq!(refusal.code, "sandbox_work_not_taken", "{refusal:?}");
    assert!(refusal.msg.contains("vendor"), "{refusal:?}");
    let _: protocol::SessionRemoveResult = call(
        local,
        method::SESSION_REMOVE_DISCARDING_WORK,
        json!({"session_id": session.id}),
    )
    .await;

    // A clone of the submodule at the commit the session was given is nothing
    // to keep, with a tag on it or on a commit that only arrived.
    let clean = format!(
        "git init -q vendor && git -C vendor fetch -q \"$PWD\" HEAD \
         && git -C vendor tag arrived FETCH_HEAD \
         && git -C vendor fetch -q \"$PWD\" {given} \
         && git -C vendor checkout -q FETCH_HEAD && git -C vendor tag v1"
    );
    let (session, left_out) =
        submodule_session(local, socket, &repository, "submodule-clean", &clean).await;
    assert!(left_out.is_empty(), "{left_out:?}");
    let _: protocol::SessionRemoveResult =
        call(local, method::SESSION_REMOVE, json!(session)).await;

    // The boundary of a shallow fetch came from where it was fetched, even
    // under a pointer the session moved.
    let shallow = "git init -q vendor \
         && git -C vendor fetch -q --depth 1 \"file://$PWD\" HEAD \
         && git -C vendor checkout -q FETCH_HEAD \
         && git -c user.name=a -c user.email=a@example.com commit -q -m shallow vendor";
    let (session, left_out) =
        submodule_session(local, socket, &repository, "submodule-shallow", shallow).await;
    assert!(left_out.is_empty(), "{left_out:?}");
    let _: protocol::SessionRemoveResult = call(
        local,
        method::SESSION_REMOVE_DISCARDING_WORK,
        json!({"session_id": session}),
    )
    .await;

    // A commit made in the submodule, which the session's own commit points
    // at, is on no remote.
    let moved = "git init -q vendor \
         && git -C vendor -c user.name=a -c user.email=a@example.com commit -q --allow-empty -m own \
         && git -c user.name=a -c user.email=a@example.com commit -q -m moved vendor";
    let (session, left_out) =
        submodule_session(local, socket, &repository, "submodule-moved", moved).await;
    assert_eq!(left_out, ["vendor"]);
    let _: protocol::SessionRemoveResult = call(
        local,
        method::SESSION_REMOVE_DISCARDING_WORK,
        json!({"session_id": session}),
    )
    .await;

    every_repository_below_is_judged(local, socket, &repository, &given).await;
    work_beside_the_checkout_is_named(local, socket, &repository, &given).await;
    what_no_snapshot_or_resume_reaches_is_said(local, socket, &repository).await;
    a_repository_that_takes_too_long_is_named(local, socket, &repository, &given).await;
}

/// Shell functions that make a bare repository below `.git` with a remote at an
/// address, and a commit of no files in a repository.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const BARE_REPOSITORIES: &str = "mkdir -p .git/modules \
     && own() { git --git-dir \"$1\" -c user.name=a -c user.email=a@example.invalid \
       commit-tree -m \"$2\" $(git --git-dir \"$1\" mktree </dev/null); } \
     && bare() { git init -q --bare .git/modules/$1 \
       && git --git-dir .git/modules/$1 config remote.origin.url \"$2\" \
       && git --git-dir .git/modules/$1 config core.logAllRefUpdates true; } \
     && at() { git --git-dir .git/modules/$1 update-ref $2 $3; } \
     && pushed() { c=$(own .git/modules/$1 one) && at $1 refs/heads/main $c \
       && at $1 refs/remotes/origin/main $c; }";

/// What a refused removal says of work that nothing names.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) const HOLDS_MORE: &str = "it has more than what came out";

/// Where the guest keeps what lies beside its checkout: in its memory.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
// hermetic-allowed: #2933 a directory of the guest, not of this host
pub(crate) const GUEST_SCRATCH: &str = "/tmp";

/// Work that lies beside the checkout or that git keeps out of sight is named,
/// and none of it holds back the snapshot: a linked worktree and its
/// submodules, those of a submodule and of a repository under `.git/modules`, a
/// tag dated after the session started, a push to the guest's own disk, a
/// flagged file, an ignored repository and a file named `HEAD`.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn work_beside_the_checkout_is_named(
    local: &mut Framed<UnixStream, LinesCodec>,
    socket: &Path,
    repository: &Path,
    given: &str,
) {
    // Pushed to this disk, to a host, a tag made now and one that is old, and
    // a partial clone that lacks every commit the session was given.
    let remotes = "bare pushed @scratch/elsewhere.git && pushed pushed \
         && bare kept git@example.invalid:kept.git && pushed kept \
         && old='2000-01-01T00:00:00Z' \
         && for name in tagged fetched; do bare $name https://example.invalid/$name.git \
           && c=$(GIT_COMMITTER_DATE=$old own .git/modules/$name one) \
           && at $name refs/heads/main $c && at $name refs/remotes/origin/main $c; done \
         && git --git-dir .git/modules/tagged -c user.name=a -c user.email=a@example.invalid \
           tag -a -m wip wip $(own .git/modules/tagged two) \
         && at fetched refs/tags/v1 $(GIT_COMMITTER_DATE=$old own .git/modules/fetched two) \
         && bare partial @scratch/none && p=.git/modules/partial \
         && git --git-dir $p config core.repositoryformatversion 1 \
         && git --git-dir $p config extensions.partialClone origin \
         && git --git-dir $p config remote.origin.promisor true \
         && git --git-dir $p config remote.origin.uploadpack 'sleep 60; true'";
    // One with a change, one with a repository of a submodule, one with a
    // change under a flag, one that lacks a skipped file, and one ignored.
    let worktrees =
        "git worktree add -q @scratch/beside -b beside && echo x > @scratch/beside/work \
         && git worktree add -q @scratch/modules -b modules \
         && m=.git/worktrees/modules/modules/vendor && git init -q --bare $m \
         && git --git-dir $m update-ref refs/heads/main $(own $m one) \
         && git worktree add -q @scratch/skipped -b skipped \
         && git -C @scratch/skipped update-index --skip-worktree .gitmodules \
         && echo x >> @scratch/skipped/.gitmodules \
         && git worktree add -q @scratch/sparse -b sparse \
         && git -C @scratch/sparse update-index --skip-worktree .gitmodules \
         && rm @scratch/sparse/.gitmodules \
         && git worktree add -q .claude/worktrees/agent -b agent \
         && echo x > .claude/worktrees/agent/work \
         && git --git-dir .git/modules/kept worktree add -q @scratch/of-kept main \
         && echo x > @scratch/of-kept/work";
    // A submodule's worktrees, one on the disk and one in memory, and a file
    // edited to its old size and time, which only the index's own time tells.
    let inner = "git -C vendor worktree add -q ../.claude/worktrees/inner -b inner \
         && echo x > .claude/worktrees/inner/work \
         && git -C vendor worktree add -q @scratch/of-vendor -b other \
         && echo x > @scratch/of-vendor/work \
         && git -C vendor config core.trustctime false \
         && git -C vendor config core.checkStat minimal \
         && touch -d @946684800 vendor/.gitmodules \
         && git -C vendor update-index --refresh \
         && git -C vendor update-index --assume-unchanged .gitmodules \
         && tr e E < vendor/.gitmodules > @scratch/same-size \
         && cat @scratch/same-size > vendor/.gitmodules \
         && touch -d @946684800 vendor/.gitmodules vendor/.git/index";
    let checkout = format!(
        "git init -q vendor && git -C vendor fetch -q \"$PWD\" {given} \
         && git -C vendor checkout -q FETCH_HEAD \
         && printf 'node_modules/\\n.claude/\\n' > .gitignore \
         && git init -q node_modules/pkg && echo x > HEAD"
    );
    let script =
        format!("{BARE_REPOSITORIES} && {remotes} && {worktrees} && {checkout} && {inner}")
            .replace("@scratch", GUEST_SCRATCH);
    let in_memory = |name: &str| format!("{GUEST_SCRATCH}/{name}{GONE_WITH_MEMORY}");
    let (session, left_out) = submodule_session(local, socket, repository, "beside", &script).await;
    assert_eq!(
        left_out,
        [
            ".claude/worktrees/agent",
            ".claude/worktrees/inner",
            ".git/modules/pushed",
            ".git/modules/tagged",
            ".git/worktrees/modules/modules/vendor",
            &in_memory("beside"),
            &in_memory("of-kept"),
            &in_memory("of-vendor"),
            &in_memory("skipped"),
            "vendor",
        ]
    );
    let (_, result) = result_of(local, &session).await;
    assert_eq!(result.commits_failure, None, "{result:?}");
    assert_eq!(
        result.snapshot_state,
        protocol::SandboxSnapshotState::Taken,
        "{result:?}"
    );
    let _: protocol::SessionRemoveResult = call(
        local,
        method::SESSION_REMOVE_DISCARDING_WORK,
        json!({"session_id": session}),
    )
    .await;
}

/// An ignored submodule that is tracked does not fail the snapshot, which keeps
/// its pointer. A worktree in the machine's memory is offered no resume, unless
/// the session has commits a resume can still bring into the checkout.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn what_no_snapshot_or_resume_reaches_is_said(
    local: &mut Framed<UnixStream, LinesCodec>,
    socket: &Path,
    repository: &Path,
) {
    let own = "-c user.name=a -c user.email=a@example.invalid commit -q";
    let ignored = format!(
        "echo deps/ >> .gitignore && git init -q deps/sub \
         && git -C deps/sub {own} --allow-empty -m one && git add .gitignore \
         && git add -f deps/sub && git {own} -m pointer \
         && git -C deps/sub {own} --allow-empty -m two"
    );
    let (session, left_out) =
        submodule_session(local, socket, repository, "ignored-pointer", &ignored).await;
    assert_eq!(left_out, ["deps/sub"]);
    let (_, result) = result_of(local, &session).await;
    assert_eq!(
        result.snapshot_state,
        protocol::SandboxSnapshotState::Clean,
        "{result:?}"
    );
    let _: protocol::SessionRemoveResult = call(
        local,
        method::SESSION_REMOVE_DISCARDING_WORK,
        json!({"session_id": session}),
    )
    .await;

    let committed = format!(
        "git worktree add -q @scratch/own -b own \
         && git -C @scratch/own {own} --allow-empty -m kept && echo x > @scratch/own/work"
    )
    .replace("@scratch", GUEST_SCRATCH);
    let (session, _) =
        submodule_session(local, socket, repository, "memory-committed", &committed).await;
    let refusal = refused(local, method::SESSION_REMOVE, json!(session)).await;
    let step = refusal.recover.clone().unwrap_or_default();
    assert!(step.contains("session resume"), "{refusal:?}");
    assert!(refusal.msg.contains(HOLDS_MORE), "{refusal:?}");
    let _: protocol::SessionRemoveResult = call(
        local,
        method::SESSION_REMOVE_DISCARDING_WORK,
        json!({"session_id": session}),
    )
    .await;

    let gone = "git worktree add -q @scratch/only -b only && echo x > @scratch/only/work \
                && echo y > uncommitted"
        .replace("@scratch", GUEST_SCRATCH);
    let (session, left_out) =
        submodule_session(local, socket, repository, "memory-only", &gone).await;
    assert_eq!(
        left_out,
        [format!("{GUEST_SCRATCH}/only{GONE_WITH_MEMORY}")]
    );
    let refusal = refused(local, method::SESSION_REMOVE, json!(session)).await;
    let step = refusal.recover.clone().unwrap_or_default();
    assert!(
        step.contains("sandbox take")
            && step.contains("--discard-work")
            && !step.contains("resume"),
        "{refusal:?}"
    );
    assert!(!refusal.msg.contains(HOLDS_MORE), "{refusal:?}");
    let _: protocol::SessionRemoveResult = call(
        local,
        method::SESSION_REMOVE_DISCARDING_WORK,
        json!({"session_id": session}),
    )
    .await;

    what_a_memory_worktree_keeps_on_the_disk_is_offered(local, socket, repository).await;
    a_file_added_although_it_is_ignored_comes_out(local, socket, repository).await;
}

/// git tracks an ignored file once it is added, so the snapshot holds it; its
/// ignored neighbour stays, and an added file that is deleted again fails
/// nothing.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn a_file_added_although_it_is_ignored_comes_out(
    local: &mut Framed<UnixStream, LinesCodec>,
    socket: &Path,
    repository: &Path,
) {
    let script = "echo build/ >> .gitignore && git add .gitignore \
         && git -c user.name=a -c user.email=a@example.invalid commit -q -m ignore \
         && mkdir build && printf 'forced-%s' content > build/report \
         && printf 'unforced-%s' content > build/other && echo x > build/gone \
         && git add -f build/report build/gone && rm build/gone \
         && mkdir -p build/moved && echo x > build/moved/file && git add -f build/moved/file \
         && mv build/moved build/real && ln -s real build/moved";
    let (session, left_out) =
        submodule_session(local, socket, repository, "forced-add", script).await;
    assert!(left_out.is_empty(), "{left_out:?}");
    let (_, result) = result_of(local, &session).await;
    assert_eq!(
        result.snapshot_state,
        protocol::SandboxSnapshotState::Taken,
        "{result:?}"
    );
    let seen = crate::sandbox_take::diff_of(local, &session).await;
    assert!(
        seen.diff.contains("+forced-content") && !seen.diff.contains("unforced-content"),
        "{seen:?}"
    );
    let _: protocol::SessionRemoveResult = call(
        local,
        method::SESSION_REMOVE_DISCARDING_WORK,
        json!({"session_id": session}),
    )
    .await;
}

/// The git files of a worktree in the machine's memory lie on the session
/// disk: a commit of a submodule of it is named, and what is staged there
/// keeps the worktree from being called gone. Both keep the resume on offer.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn what_a_memory_worktree_keeps_on_the_disk_is_offered(
    local: &mut Framed<UnixStream, LinesCodec>,
    socket: &Path,
    repository: &Path,
) {
    let own = "-c user.name=a -c user.email=a@example.invalid commit -q";
    // Its own commit is on a side branch and it stands at its pointer again,
    // so the status of the worktree names nothing.
    let submodule = format!(
        "git worktree add -q @scratch/wt -b wt && m=\"$PWD\"/.git/worktrees/wt/modules \
         && mkdir -p $m && git init -q --separate-git-dir $m/vendor @scratch/wt/vendor \
         && given=$(git rev-parse HEAD:vendor) \
         && git -C @scratch/wt/vendor fetch -q \"$PWD\" $given \
         && git -C @scratch/wt/vendor checkout -q -b side $given \
         && git -C @scratch/wt/vendor {own} --allow-empty -m one \
         && git -C @scratch/wt/vendor checkout -q $given"
    );
    let staged = "git worktree add -q @scratch/wt -b wt && echo x > @scratch/wt/work \
                  && git -C @scratch/wt add work";
    let scratch = format!("{GUEST_SCRATCH}/wt");
    let cases = [
        (
            "memory-submodule",
            submodule.clone(),
            vec![
                ".git/worktrees/wt/modules/vendor".to_owned(),
                format!("{scratch}{GONE_WITH_MEMORY}"),
            ],
        ),
        ("memory-staged", staged.to_owned(), vec![scratch.clone()]),
        (
            "memory-staged-inside",
            format!(
                "{submodule} && echo x > @scratch/wt/vendor/work \
                 && git -C @scratch/wt/vendor add work"
            ),
            vec![
                ".git/worktrees/wt/modules/vendor".to_owned(),
                scratch.clone(),
            ],
        ),
    ];
    for (name, script, wanted) in cases {
        let script = script.replace("@scratch", GUEST_SCRATCH);
        let (session, left_out) = submodule_session(local, socket, repository, name, &script).await;
        assert_eq!(left_out, wanted, "{name}");
        let refusal = refused(local, method::SESSION_REMOVE, json!(session)).await;
        let step = refusal.recover.clone().unwrap_or_default();
        assert!(step.contains("session resume"), "{name}: {refusal:?}");
        if name == "memory-staged" {
            what_stays_staged_is_named_after_the_next_run(local, socket, &session).await;
        }
        let _: protocol::SessionRemoveResult = call(
            local,
            method::SESSION_REMOVE_DISCARDING_WORK,
            json!({"session_id": session}),
        )
        .await;
    }
}

/// The folder of the worktree went with the memory of the run that staged a
/// file in it. The next run changes nothing, and its export still names the
/// git directory that holds the file.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn what_stays_staged_is_named_after_the_next_run(
    local: &mut Framed<UnixStream, LinesCodec>,
    socket: &Path,
    session: &protocol::SessionId,
) {
    let (_, earlier) = result_of(local, session).await;
    let _: protocol::SessionResumeResult =
        call(local, method::SESSION_RESUME, json!(session)).await;
    let _: serde_json::Value = call(
        local,
        method::SESSION_INPUT,
        json!({"session_id": session, "text": "printf wr-%s back"}),
    )
    .await;
    pohunek_test_support::wait::wait_until("the resumed shell", || {
        read_screen(socket, session, &["wr-back"])
    })
    .await;
    let _: serde_json::Value = call(local, method::SESSION_STOP, json!(session)).await;
    let shared = tokio::sync::Mutex::new(&mut *local);
    let (shared, earlier) = (&shared, &earlier);
    let left_out = pohunek_test_support::wait::wait_until("the next export", || async move {
        let mut local = shared.lock().await;
        let info: protocol::SessionInfo =
            call(&mut **local, method::SESSION_INSPECT, json!(session)).await;
        let result = info.sandbox.expect("a sandboxed session").result?;
        (result.exported_at != earlier.exported_at).then_some(result.left_out)
    })
    .await;
    assert_eq!(left_out, [".git/worktrees/wt"]);
    let refusal = refused(local, method::SESSION_REMOVE, json!(session)).await;
    assert_eq!(refusal.code, "sandbox_work_not_taken", "{refusal:?}");
}

/// A repository whose status does not end is named as not looked at, and the
/// uncommitted files of the checkout still come out.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn a_repository_that_takes_too_long_is_named(
    local: &mut Framed<UnixStream, LinesCodec>,
    socket: &Path,
    repository: &Path,
    given: &str,
) {
    let script = format!(
        "git init -q vendor && git -C vendor fetch -q \"$PWD\" {given} \
         && git -C vendor checkout -q FETCH_HEAD \
         && git -C vendor config filter.slow.clean 'sleep 60; cat' \
         && echo '* filter=slow' > vendor/.git/info/attributes \
         && touch -d 2000-01-01 vendor/.gitmodules && echo x > uncommitted"
    );
    let (session, left_out) = submodule_session(local, socket, repository, "slow", &script).await;
    assert!(
        matches!(&*left_out, [slow] if slow.starts_with("vendor (not looked at")),
        "{left_out:?}"
    );
    let (_, result) = result_of(local, &session).await;
    assert_eq!(
        result.snapshot_state,
        protocol::SandboxSnapshotState::Taken,
        "{result:?}"
    );
    let _: protocol::SessionRemoveResult = call(
        local,
        method::SESSION_REMOVE_DISCARDING_WORK,
        json!({"session_id": session}),
    )
    .await;
}

/// A repository whose submodule `vendor` is at the returned commit, which
/// itself has the submodule `lib` at the first commit and ignores its changes.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn repository_with_a_submodule(repository: &Path) -> String {
    let submodule = |name: &str, rest: &str, at: &str| {
        let modules = format!("[submodule \"{name}\"]\n\tpath = {name}\n\turl = ./{name}\n{rest}");
        std::fs::write(repository.join(".gitmodules"), modules).expect("write .gitmodules");
        git(repository, &["add", ".gitmodules"]);
        let pointer = format!("160000,{at},{name}");
        git(
            repository,
            &["update-index", "--add", "--cacheinfo", &pointer],
        );
    };
    std::fs::create_dir(repository).expect("create the repository");
    git(repository, &["init", "-q", "-b", "main"]);
    git(
        repository,
        &["commit", "-q", "--allow-empty", "-m", "first"],
    );
    submodule("lib", "\tignore = all\n", &head_of(repository));
    git(repository, &["commit", "-q", "-m", "a library"]);
    let given = head_of(repository);
    git(repository, &["rm", "-q", "--cached", "lib"]);
    submodule("vendor", "", &given);
    git(repository, &["commit", "-q", "-m", "a submodule"]);
    given
}

/// Work is found wherever a repository holds it: in a folder no submodule was
/// set up in, under a tag, in a submodule of a submodule, and in the
/// repositories under `.git/modules` that no folder leads to any more.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn every_repository_below_is_judged(
    local: &mut Framed<UnixStream, LinesCodec>,
    socket: &Path,
    repository: &Path,
    given: &str,
) {
    let commit = "-c user.name=a -c user.email=a@example.com commit -q --allow-empty -m own";
    // The submodule and the one inside it, as a setup leaves them.
    let vendor = format!(
        "git init -q vendor && git -C vendor fetch -q \"$PWD\" {given} \
         && git -C vendor checkout -q FETCH_HEAD"
    );
    let both = format!(
        "{vendor} && first=$(git -C vendor rev-parse HEAD:lib) && git init -q vendor/lib \
         && git -C vendor/lib fetch -q \"$PWD\" \"$first\" \
         && git -C vendor/lib checkout -q FETCH_HEAD"
    );
    let branch = format!(
        "git -C vendor/lib checkout -q -b work && git -C vendor/lib {commit} \
         && git -C vendor/lib checkout -q \"$first\""
    );
    let gone = "git submodule absorbgitdirs vendor && git config submodule.vendor.url ./vendor \
         && git submodule deinit -q -f vendor";
    let cases: [(&str, String, &[&str]); 8] = [
        (
            "files-without-a-repository",
            "echo x > vendor/work".to_owned(),
            &["vendor"],
        ),
        (
            "tag",
            format!(
                "{vendor} && git -C vendor {commit} && git -C vendor tag wip \
                 && git -C vendor checkout -q {given}"
            ),
            &["vendor"],
        ),
        ("inner-clean", both.clone(), &[]),
        ("inner-branch", format!("{both} && {branch}"), &["vendor"]),
        (
            "inner-changes",
            format!("{both} && echo x > vendor/lib/work"),
            &["vendor"],
        ),
        (
            "inner-gone",
            format!(
                "{both} && {branch} && git -C vendor submodule absorbgitdirs lib \
                 && git -C vendor config submodule.lib.url ./lib \
                 && git -C vendor submodule deinit -q -f lib"
            ),
            &["vendor"],
        ),
        (
            "gone",
            format!(
                "{vendor} && git -C vendor checkout -q -b work && git -C vendor {commit} \
                 && git -C vendor checkout -q {given} && {gone}"
            ),
            &[".git/modules/vendor"],
        ),
        ("gone-clean", format!("{vendor} && {gone}"), &[]),
    ];
    for (name, script, wanted) in cases {
        let (session, left_out) = submodule_session(local, socket, repository, name, &script).await;
        assert_eq!(left_out, wanted, "{name}");
        let _: protocol::SessionRemoveResult = call(
            local,
            method::SESSION_REMOVE_DISCARDING_WORK,
            json!({"session_id": session}),
        )
        .await;
    }

    // What cannot be read and what lies beyond the bound is named.
    let script = "mkdir -p .git/modules/broken && echo x > .git/modules/broken/HEAD \
                  && mkdir -p .git/modules/$(printf 'd/%.0s' $(seq 20))";
    let (session, left_out) =
        submodule_session(local, socket, repository, "submodule-unjudged", script).await;
    assert!(
        matches!(&*left_out, [broken, deep]
            if broken == ".git/modules/broken"
                && deep.starts_with(".git/modules/d/d/") && deep.contains("not looked at")),
        "{left_out:?}"
    );
    let _: protocol::SessionRemoveResult = call(
        local,
        method::SESSION_REMOVE_DISCARDING_WORK,
        json!({"session_id": session}),
    )
    .await;
}

/// Runs `script` in a new session of `repository`, stops it and returns the
/// session with the folders its result left out.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn submodule_session(
    local: &mut Framed<UnixStream, LinesCodec>,
    socket: &Path,
    repository: &Path,
    name: &str,
    script: &str,
) -> (protocol::SessionId, Vec<String>) {
    let created: protocol::SessionNewResult = call(
        local,
        method::SESSION_NEW,
        json!({"agent": "shell", "cols": 100, "rows": 30, "sandbox": true, "repo": repository,
               "name": name}),
    )
    .await;
    let session = created.session.id;
    let _: serde_json::Value = call(
        local,
        method::SESSION_INPUT,
        json!({"session_id": session, "text": format!("{script} && echo wr-ote")}),
    )
    .await;
    pohunek_test_support::wait::wait_until("the script to end", || {
        read_screen(socket, &session, &["\nwr-ote"])
    })
    .await;
    let _: serde_json::Value = call(local, method::SESSION_STOP, json!(session)).await;
    let (_, result) = result_of(local, &session).await;
    (session, result.left_out)
}

/// Work leaves the guest of a real session, and then what a guest could send
/// is judged.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn takes_work_of_the_sessions(
    local: &mut Framed<UnixStream, LinesCodec>,
    socket: &Path,
    directory: &Path,
    repository: &Path,
) {
    crate::sandbox_take::takes_work_out(local, socket, repository).await;
    crate::sandbox_take::takes_from_a_running_session(local, socket, directory, repository).await;
    crate::sandbox_judged::judges_exports(local, socket, directory, repository).await;
}

/// A repository that requires a sandbox gets one for a client that does not
/// know of sandboxes.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn a_required_repository_is_sandboxed_unasked(
    local: &mut Framed<UnixStream, LinesCodec>,
    repository: &Path,
) {
    std::fs::create_dir_all(repository.join(".pohunek")).expect("create .pohunek");
    std::fs::write(
        repository.join(".pohunek/sandbox.toml"),
        "required = true\n",
    )
    .expect("write the policy");
    let created: protocol::SessionNewResult = call(
        local,
        method::SESSION_NEW,
        json!({"agent": "shell", "cols": 100, "rows": 30, "repo": repository, "name": "unasked",
               "cwd": repository}),
    )
    .await;
    assert!(created.session.sandbox.is_some(), "{:?}", created.session);
    let _: protocol::SessionRemoveResult = call(
        local,
        method::SESSION_REMOVE_DISCARDING_WORK,
        json!({"session_id": created.session.id}),
    )
    .await;

    // A waiver of the project that is named lifts nothing of the repository
    // the session would start in: that one gets the sandbox.
    let waived = repository.parent().expect("a parent").join("waived");
    std::fs::create_dir(&waived).expect("create the waived repository");
    git(&waived, &["init", "-q", "-b", "main"]);
    git(&waived, &["commit", "-q", "--allow-empty", "-m", "waived"]);
    let project: protocol::ProjectInfo =
        call(local, method::PROJECT_ADD, json!({"path": waived})).await;
    let off = json!({"reference": project.id, "required": false});
    let _: protocol::ProjectInfo = call(local, method::PROJECT_SET_SANDBOX, off).await;
    let created: protocol::SessionNewResult = call(
        local,
        method::SESSION_NEW,
        json!({"agent": "shell", "cols": 100, "rows": 30, "project": project.id,
               "cwd": repository, "name": "beside"}),
    )
    .await;
    let sandbox = created
        .session
        .sandbox
        .as_deref()
        .expect("a sandboxed session");
    assert_eq!(sandbox.base_commit, head_of(repository));
    let _: protocol::SessionRemoveResult = call(
        local,
        method::SESSION_REMOVE_DISCARDING_WORK,
        json!({"session_id": created.session.id}),
    )
    .await;

    // Started below the root, it starts at the root and says so.
    let below = repository.join(".pohunek");
    let created: protocol::SessionNewResult = call(
        local,
        method::SESSION_NEW,
        json!({"agent": "shell", "cols": 100, "rows": 30, "cwd": below, "name": "below"}),
    )
    .await;
    assert!(created.session.sandbox.is_some(), "{:?}", created.session);
    assert!(
        created
            .session
            .warnings
            .iter()
            .any(|warning| warning.kind == protocol::SessionWarningKind::SandboxStartsAtRoot),
        "{:?}",
        created.session.warnings
    );
    let _: protocol::SessionRemoveResult = call(
        local,
        method::SESSION_REMOVE_DISCARDING_WORK,
        json!({"session_id": created.session.id}),
    )
    .await;
}

/// What the program of a new session finds: the commit of the host, nothing
/// uncommitted, its directory, the owner as who it is and no host environment.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn the_guest_answers(
    local: &mut Framed<UnixStream, LinesCodec>,
    socket: &Path,
    home: &Path,
    session: &protocol::SessionInfo,
) {
    let script = "git log -1 --format=seen:%s:%an; test -e uncommitted || echo absent:yes; \
                  echo where:$(pwd); echo who:$(id -u):$HOME; sudo -n true && echo sudo:ok; echo host:$(hostname); getent hosts sandbox; \
                  touch ~/made && echo home:ok; hello-tool; \
                  touch ~/.cargo/bin/added && echo tools:writable; \
                  test -e ~/.cargo/credentials.toml || echo credential:absent; \
                  cat $HOME/../shared/note; test -e $HOME/../shared/key || echo key:absent; \
                  uv; test -L ~/.local/bin/uvx -o -e ~/.local/bin/uvx || echo uvx:absent; \
                  test -e ~/.local/bin/beside-uv || echo beside:absent; \
                  echo names:$(tr '\\0' '\\n' < /proc/$$/environ | cut -d= -f1 | sort | tr '\\n' ,):e\"\"nd";
    let _: serde_json::Value = call(
        local,
        method::SESSION_INPUT,
        json!({"session_id": session.id, "text": script}),
    )
    .await;
    let who = format!(
        "who:{}:{}",
        rustix::process::getuid().as_raw(),
        home.display(),
    );
    let wanted = [
        "seen:from the host:Owner",
        "absent:yes",
        ":end",
        &who,
        "\nsudo:ok",
        "\nhost:sandbox",
        "\n127.0.1.1",
        "\nhome:ok",
        "\ntool:ran",
        "\ntools:writable",
        "\ncredential:absent",
        "\nnote:shared",
        "\nkey:absent",
        "\nuv:ran",
        "\nuvx:absent",
        "\nbeside:absent",
    ];
    // The script's last words: everything before them is on the screen then.
    let shown = pohunek_test_support::wait::wait_until("the guest's answers", || {
        read_screen(socket, &session.id, &[":end"])
    })
    .await;
    for seen in wanted {
        assert!(
            shown.contains(seen),
            "the guest does not show {seen:?}: {shown}"
        );
    }
    assert!(
        shown.contains(&format!("where:{}", session.cwd.display())),
        "{shown}"
    );
    let names = shown
        .split("\nnames:")
        .nth(1)
        .and_then(|rest| rest.split(",:end").next())
        .expect("the names of the environment");
    // The host's allowed names, the guest's own, and the identity the worker
    // gives every session.
    let allowed = [
        "COLORTERM",
        "HOME",
        "LANG",
        "LOGNAME",
        "PATH",
        "SHELL",
        "TERM",
        "TZ",
        "USER",
        "POHUNEK_BACKGROUND_LABEL_MAX_BYTES",
        "POHUNEK_BACKGROUND_PROGRAM_MAX_BYTES",
        "POHUNEK_DAEMON_ID",
        "POHUNEK_ENV",
        "POHUNEK_HOOK_TRACE_MAX_BYTES",
        "POHUNEK_HOOK_TRACE_PATH",
        "POHUNEK_PROTOCOL_VERSION",
        "POHUNEK_SESSION_ID",
        "POHUNEK_WORKER_HOOK_PROTOCOL_VERSION",
        "POHUNEK_WORKER_ID",
        "POHUNEK_WORKER_INSTANCE_ID",
        "POHUNEK_WORKER_SOCKET_PATH",
    ];
    let others: Vec<&str> = names
        .split(',')
        .filter(|name| !name.starts_with("LC_") && !allowed.contains(name))
        .collect();
    assert!(others.is_empty(), "{others:?} of {names}");
}

/// What the guest may not reach is listed by inspect, and by nothing else.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn the_refused_connections_are_listed(
    local: &mut Framed<UnixStream, LinesCodec>,
    socket: &Path,
    session: &protocol::SessionInfo,
) {
    // A private address and a closed port: neither needs a network.
    // The second follows the first's listing: each arrives on its own
    // connection, so only that fixes which is the newer one.
    let mut refused = Vec::new();
    for (count, address) in [(1, "10.1.2.3/80"), (2, "45.0.0.9/22")] {
        let _: serde_json::Value = call(
            local,
            method::SESSION_INPUT,
            json!({"session_id": session.id, "text": format!("(echo > /dev/tcp/{address})")}),
        )
        .await;
        refused = pohunek_test_support::wait::wait_until("the refusal is listed", || async {
            let mut asking = connect_unix(socket).await;
            let info: protocol::SessionInfo =
                call(&mut asking, method::SESSION_INSPECT, json!(session.id)).await;
            let refused = info.sandbox?.refused;
            (refused.len() == count).then_some(refused)
        })
        .await;
    }
    let seen: Vec<(&str, Option<u16>, &str)> = refused
        .iter()
        .map(|one| (one.host.as_str(), one.port, one.reason.as_str()))
        .collect();
    assert_eq!(
        seen,
        [
            ("10.1.2.3", Some(80), "private addresses are refused"),
            ("45.0.0.9", Some(22), "port 22 is not open"),
        ]
    );
    let listed: Vec<protocol::SessionInfo> = call(local, method::SESSION_LIST, json!({})).await;
    assert!(listed
        .iter()
        .filter_map(|info| info.sandbox.as_ref())
        .all(|sandbox| sandbox.refused.is_empty()));
}

/// An added folder that turns out to be a secret refuses the create, naming it.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn refuses_a_secret_folder(
    local: &mut Framed<UnixStream, LinesCodec>,
    directory: &Path,
    repository: &Path,
) {
    let shared = directory.join("shared");
    let aside = directory.join("shared.aside");
    std::fs::rename(&shared, &aside).expect("move the folder aside");
    std::os::unix::fs::symlink(directory.join("home/.ssh"), &shared).expect("make a link");
    let refusal = refused(
        local,
        method::SESSION_NEW,
        json!({"agent": "shell", "cols": 100, "rows": 30, "sandbox": true, "repo": repository,
               "name": "secret"}),
    )
    .await;
    assert_eq!(refusal.code, "sandbox_unavailable", "{refusal:?}");
    assert!(refusal.msg.contains(".ssh"), "{refusal:?}");
    std::fs::remove_file(&shared).expect("remove the link");
    std::fs::rename(&aside, &shared).expect("put the folder back");
}

/// The toolchain the base commit pins is inside, and a file that names no
/// toolchain brings in nothing.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn takes_the_pinned_toolchain(
    local: &mut Framed<UnixStream, LinesCodec>,
    socket: &Path,
    directory: &Path,
    repository: &Path,
) {
    let toolchains = directory.join("home/.rustup/toolchains");
    for name in ["1.2.3-test", "9.9.9-other"] {
        std::fs::create_dir_all(toolchains.join(name)).expect("create a toolchain");
        std::fs::write(toolchains.join(name).join("marker"), "x").expect("write a file");
    }
    for (name, channel, listed) in [
        ("pinned", "1.2.3", "toolchains:1.2.3-test:"),
        ("hostile", "../../.ssh", "toolchains::"),
    ] {
        std::fs::write(
            repository.join("rust-toolchain.toml"),
            format!("[toolchain]\nchannel = \"{channel}\"\n"),
        )
        .expect("write the pin");
        git(repository, &["add", "rust-toolchain.toml"]);
        git(repository, &["commit", "-q", "-m", name]);
        let created: protocol::SessionNewResult = call(
            local,
            method::SESSION_NEW,
            json!({"agent": "shell", "cols": 100, "rows": 30, "sandbox": true,
                   "repo": repository, "name": name}),
        )
        .await;
        let id = created.session.id;
        let script = "printf 'toolchains:%s:\\n' \"$(ls ~/.rustup/toolchains 2>/dev/null)\"; \
                      test -e ~/.ssh || echo ssh:absent";
        let _: serde_json::Value = call(
            local,
            method::SESSION_INPUT,
            json!({"session_id": id, "text": script}),
        )
        .await;
        let wanted = [listed, "\nssh:absent"];
        pohunek_test_support::wait::wait_until("the toolchains inside", || {
            read_screen(socket, &id, &wanted)
        })
        .await;
        let _: protocol::SessionRemoveResult = call(
            local,
            method::SESSION_REMOVE_DISCARDING_WORK,
            json!({"session_id": id}),
        )
        .await;
    }
}

/// The home of the scenarios and the folder the owner adds: a tool, beside it a
/// file that holds a credential, and in the added folder a link to a secret.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn tool_folders(directory: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let home = directory.join("home");
    let shared = directory.join("shared");
    for folder in [home.join(".cargo/bin"), home.join(".ssh"), shared.clone()] {
        std::fs::create_dir_all(folder).expect("create a folder");
    }
    let tool = home.join(".cargo/bin/hello-tool");
    std::fs::write(&tool, "#!/bin/sh\necho tool:ran\n").expect("write the tool");
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755))
        .expect("make the tool runnable");
    std::fs::write(home.join(".cargo/credentials.toml"), "synthetic").expect("write a file");
    std::fs::write(home.join(".ssh/key"), "synthetic").expect("write a file");
    // uv installed as files: its own two names come in, `uvx` only as a file.
    let local = home.join(".local/bin");
    std::fs::create_dir_all(&local).expect("create a folder");
    for name in ["uv", "beside-uv"] {
        std::fs::write(local.join(name), "#!/bin/sh\necho uv:ran\n").expect("write a program");
        std::fs::set_permissions(local.join(name), std::fs::Permissions::from_mode(0o755))
            .expect("make the program runnable");
    }
    std::os::unix::fs::symlink(home.join(".ssh/key"), local.join("uvx")).expect("make a link");
    std::fs::write(shared.join("note"), "note:shared\n").expect("write a file");
    std::os::unix::fs::symlink(home.join(".ssh/key"), shared.join("key")).expect("make a link");
}

/// A repository of the host with one commit and one file that is not committed.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) fn host_repository(directory: &Path) -> PathBuf {
    let repository = directory.join("repository");
    std::fs::create_dir(&repository).expect("create the repository");
    git(&repository, &["init", "-q", "-b", "main"]);
    git(&repository, &["config", "user.name", "Owner"]);
    git(
        &repository,
        &["config", "user.email", "owner@example.invalid"],
    );
    git(
        &repository,
        &["commit", "-q", "--allow-empty", "-m", "from the host"],
    );
    std::fs::write(repository.join("uncommitted"), "stays outside").expect("write a file");
    std::fs::write(
        repository.join(".git/info/exclude"),
        "local.settings\nbuilt/\n",
    )
    .expect("ignore files");
    std::fs::write(repository.join("local.settings"), "stays outside").expect("write a file");
    std::fs::create_dir(repository.join("built")).expect("create a folder");
    std::fs::write(repository.join("built/output"), "stays outside").expect("write a file");
    repository
}

/// The commits of `origin` are fetched on the host and are inside: the head of
/// the branch and the extra ref a caller asks for. No branch of the host
/// moves, although the branch is checked out there.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn starts_from_what_origin_holds(
    local: &mut Framed<UnixStream, LinesCodec>,
    socket: &Path,
    directory: &Path,
    repository: &Path,
) {
    let origin = directory.join("origin.git");
    let other = directory.join("other");
    let path = |at: &Path| at.to_str().expect("a UTF-8 fixture path").to_owned();
    git(
        repository,
        &["clone", "-q", "--bare", &path(repository), &path(&origin)],
    );
    git(repository, &["remote", "add", "origin", &path(&origin)]);
    git(&origin, &["clone", "-q", &path(&origin), &path(&other)]);
    git(&other, &["commit", "-q", "--allow-empty", "-m", "proposed"]);
    git(&other, &["push", "-q", "origin", "HEAD:refs/pull/1/head"]);
    let proposed = head_of(&other);
    git(&other, &["reset", "-q", "--hard", "HEAD~1"]);
    git(&other, &["commit", "-q", "--allow-empty", "-m", "upstream"]);
    git(&other, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    let before = head_of(repository);

    let created: protocol::SessionNewResult = call(
        local,
        method::SESSION_NEW,
        json!({"agent": "shell", "cols": 100, "rows": 30, "sandbox": true, "repo": repository,
               "branch": "main", "branch_source": "remote",
               "fetch_ref": {"source_ref": "refs/pull/1/head", "commit": proposed}}),
    )
    .await;
    let session = created.session;
    let fetched = created.fetched_ref.expect("the extra ref");
    assert_eq!(fetched.commit, proposed);
    assert_eq!(
        session.sandbox.expect("a sandboxed session").base_commit,
        head_of(&other)
    );
    let script = format!(
        "git log -1 --format=at:%s; git log -1 --format=extra:%s {}",
        fetched.fetched_ref
    );
    let _: serde_json::Value = call(
        local,
        method::SESSION_INPUT,
        json!({"session_id": session.id, "text": script}),
    )
    .await;
    pohunek_test_support::wait::wait_until("the fetched commits", || {
        read_screen(socket, &session.id, &["at:upstream", "extra:proposed"])
    })
    .await;
    assert_eq!(head_of(repository), before, "no branch of the host moved");
    let _: serde_json::Value = call(local, method::SESSION_STOP, json!(session.id)).await;
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn head_of(repository: &Path) -> String {
    let head = std::process::Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("run git");
    String::from_utf8_lossy(&head.stdout).trim().to_owned()
}

/// The create names the uncommitted files that stay outside and the tool
/// entry it left out.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn says_what_it_left_out(session: &protocol::SessionInfo) {
    assert!(
        session
            .warnings
            .iter()
            .any(|warning| warning.kind == protocol::SessionWarningKind::UncommittedOutside),
        "{:?}",
        session.warnings
    );

    assert!(
        session.warnings.iter().any(|warning| {
            warning.kind == protocol::SessionWarningKind::SandboxToolLeftOut
                && warning.message.contains("shared/key")
        }),
        "{:?}",
        session.warnings
    );
    let outside: Vec<&str> = session
        .warnings
        .iter()
        .filter(|warning| warning.kind == protocol::SessionWarningKind::UncommittedOutside)
        .map(|warning| warning.message.as_str())
        .collect();
    assert_eq!(
        outside,
        [
            "uncommitted and ignored files of the checkout are not inside the sandbox; \
          ignored: built, local.settings"
        ]
    );
}

/// An agent runtime without a `[sandbox]` recipe, and a profile that sets a
/// host variable, a program or its arguments, are for a session on the host.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn refuses_a_host_profile(
    local: &mut Framed<UnixStream, LinesCodec>,
    agents: &Path,
    plugins: &Path,
    repository: &Path,
) {
    // Install a minimal recipe-less package runtime so this assertion stays
    // independent of official packages gaining `[sandbox]` recipes.
    let plain_toml = r#"schema = 1
id = "acme.runtime.plain-agent"
version = "1.0.0"
runtime_api = 1

[runtime]
id = "plain-agent"
name = "Plain Agent"
program = "plain-agent"
args = []
detect_manifest = "detect.toml"

[input]
bracketed_paste = false
submit_delay_ms = 0
text_policy = "unrestricted"

[resume]
supported = false

[native_reference]
strategy = "none"
"#;
    let detect_toml = r#"[[rules]]
id = "idle_prompt"
state = "idle"
priority = 100
region = "whole_recent"
any = [{ contains = "READY" }]
"#;
    let entries = vec![
        package::ArchiveEntry {
            path: "runtime.toml".to_owned(),
            executable: false,
            contents: plain_toml.as_bytes().to_vec(),
        },
        package::ArchiveEntry {
            path: "detect.toml".to_owned(),
            executable: false,
            contents: detect_toml.as_bytes().to_vec(),
        },
    ];
    let bytes = package::build_archive(&entries, &package::Limits::DEFAULT).expect("archive");
    let digest = package::read_archive(&bytes, &package::Limits::DEFAULT)
        .expect("read archive")
        .digest()
        .clone();
    let archive_path = plugins.with_file_name("plain-agent.tar.zst");
    std::fs::write(&archive_path, &bytes).expect("write plain-agent archive");
    let installed: serde_json::Value = call(
        local,
        method::PACKAGE_INSTALL,
        json!({
            "archive_path": archive_path,
            "trust": { "kind": "explicit_digest", "digest": digest },
            "enable": true,
            "select": true,
            "dry_run": false,
            "accept_commands": true
        }),
    )
    .await;
    assert_eq!(installed["status"], "installed", "{installed:?}");

    for (name, setting, named) in [
        (
            "tuned",
            "[env]\nMARK = \"from-the-host\"",
            "the profile's env",
        ),
        ("another", "program = \"/bin/sh\"", "the profile's program"),
        ("argued", "args = [\"-c\", \"true\"]", "the profile's args"),
        (
            "plain-agent",
            "",
            "an agent runtime without a [sandbox] recipe",
        ),
    ] {
        if !setting.is_empty() {
            let profile = format!("base = \"shell\"\n{setting}\n");
            std::fs::write(agents.join(format!("{name}.toml")), profile)
                .expect("write the profile");
        }
        let request = json!({"agent": name, "cols": 100, "rows": 30, "sandbox": true,
                             "repo": repository});
        let refusal = refused(local, method::SESSION_NEW, request).await;
        assert_eq!(
            refusal.code, "sandbox_agent_unsupported",
            "{name}: {refusal:?}"
        );
        assert!(refusal.msg.ends_with(named), "{name}: {refusal:?}");
    }
}

/// What the last run of `id` brought out, once the daemon recorded it.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn result_of(
    local: &mut Framed<UnixStream, LinesCodec>,
    id: &protocol::SessionId,
) -> (protocol::SessionSandbox, protocol::SandboxResult) {
    let shared = tokio::sync::Mutex::new(local);
    let shared = &shared;
    pohunek_test_support::wait::wait_until("the result of the run", || async move {
        let mut local = shared.lock().await;
        let info: protocol::SessionInfo =
            call(&mut **local, method::SESSION_INSPECT, json!(id)).await;
        let sandbox = *info.sandbox.expect("a sandboxed session");
        let result = sandbox.result.clone()?;
        Some((sandbox, result))
    })
    .await
}

/// The stopped run left an untracked file and no commit: the snapshot holds
/// it in the session's own repository on the host.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn the_result_holds_what_was_left(
    local: &mut Framed<UnixStream, LinesCodec>,
    directory: &Path,
    session: &protocol::SessionInfo,
) {
    let (sandbox, result) = result_of(local, &session.id).await;
    assert_eq!(result.commit, sandbox.base_commit, "{result:?}");
    assert_eq!(
        result.snapshot_state,
        protocol::SandboxSnapshotState::Taken,
        "{result:?}"
    );
    assert!(sandbox.fully_exported, "{sandbox:?}");
    let repository = directory
        .join("sandbox/results")
        .join(format!("{}.git", session.id.0));
    let kept = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(&repository)
        .args(["cat-file", "blob", "refs/pohunek/snapshot:kept"])
        .output()
        .expect("run git");
    assert_eq!(String::from_utf8_lossy(&kept.stdout), "last-words");
    let diff: protocol::SessionDiffResult = call(
        local,
        method::SESSION_DIFF,
        json!({"session_id": session.id}),
    )
    .await;
    assert_eq!(diff.base, sandbox.base_commit);
    assert!(diff.diff.contains("+last-words"), "{}", diff.diff);
    let host = Path::new(session.repo.as_ref().expect("a session of a repository"));
    git(host, &["commit", "-q", "--allow-empty", "-m", "moved on"]);
    let forked: protocol::SessionDiffResult = call(
        local,
        method::SESSION_DIFF,
        json!({"session_id": session.id, "base": "main"}),
    )
    .await;
    assert_eq!(forked.base, "main");
    assert!(forked.diff.contains("+last-words"), "{}", forked.diff);
    let unknown = refused(
        local,
        method::SESSION_DIFF,
        json!({"session_id": session.id, "base": "no-such-branch"}),
    )
    .await;
    assert_eq!(unknown.code, "session_diff_base_unresolved", "{unknown:?}");
}

/// A resumed session is the same guest directory on the same disk, with the
/// record of its sandbox carried over.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn resume_runs_on_the_same_disk(
    local: &mut Framed<UnixStream, LinesCodec>,
    socket: &Path,
    before: &protocol::SessionInfo,
) {
    assert!(before.capabilities.resume, "a sandboxed shell can resume");
    let listed: protocol::SessionInfo =
        call(local, method::SESSION_INSPECT, json!(before.id)).await;
    assert!(listed.capabilities.resume, "{listed:?}");
    let answer: protocol::SessionResumeResult =
        call(local, method::SESSION_RESUME, json!(before.id)).await;
    let resumed = answer.session;
    assert_eq!(resumed.id, before.id);
    assert_eq!(resumed.cwd, before.cwd);
    let sandbox = resumed.sandbox.as_deref().expect("a sandboxed session");
    assert!(!sandbox.fully_exported, "a new run may hold more");
    assert!(sandbox.result.is_some(), "what came out before stays");
    let _: serde_json::Value = call(
        local,
        method::SESSION_INPUT,
        json!({"session_id": resumed.id, "text": "echo back:$(cat kept):$(git log -1 --format=%s | tr ' ' _); test -e ~/.cargo/bin/added && hello-tool"}),
    )
    .await;
    // What the session wrote to a tool folder is still there, over the same
    // disk as before.
    pohunek_test_support::wait::wait_until("the file of before the stop", || {
        read_screen(
            socket,
            &resumed.id,
            &["back:last-words:from_the_host", "\ntool:ran"],
        )
    })
    .await;
    let _: serde_json::Value = call(local, method::SESSION_STOP, json!(resumed.id)).await;
}

/// A service manager that stops the job signals the worker alone, which ends
/// the machine with its disk synced before it exits.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn a_stop_of_the_job_ends_the_machine_first(
    local: &mut Framed<UnixStream, LinesCodec>,
    socket: &Path,
    directory: &Path,
    session: &protocol::SessionInfo,
) {
    let _: protocol::SessionResumeResult =
        call(local, method::SESSION_RESUME, json!(session.id)).await;
    let _: serde_json::Value = call(
        local,
        method::SESSION_INPUT,
        json!({"session_id": session.id, "text": "printf %s-%s shut down > later; echo wr-ote"}),
    )
    .await;
    pohunek_test_support::wait::wait_until("the file to be written", || {
        read_screen(socket, &session.id, &["\nwr-ote"])
    })
    .await;

    let worker = processes_naming(&session.id.0)
        .into_iter()
        .find(|(_, arguments)| arguments.iter().any(|argument| argument == "--session-id"))
        .expect("the worker of the session")
        .0;
    // What systemd sends the main process of a unit with `SendSIGHUP`.
    for signal in ["-TERM", "-HUP"] {
        let status = std::process::Command::new("kill")
            .args([signal, &worker.to_string()])
            .status()
            .expect("run kill");
        assert!(status.success(), "{status}");
    }
    pohunek_test_support::wait::wait_until("the worker to exit", || async {
        (!runs(worker)).then_some(())
    })
    .await;
    // Looked at the moment the worker is gone: the manager would kill the rest
    // of the job now.
    // The daemon may already be taking in the export, in a jail of its own that
    // is no part of the worker's job.
    let left: Vec<_> = processes_naming(&session.id.0)
        .into_iter()
        .filter(|(_, arguments)| !arguments.iter().any(|argument| argument == "/importer"))
        .collect();
    assert!(
        left.is_empty(),
        "processes of the sandbox outlived the worker: {left:?}"
    );
    assert_eq!(file_on_disk(directory, session, "later"), "shut-down");

    // The daemon that still runs records the end the worker reported.
    let shared = tokio::sync::Mutex::new(local);
    let shared = &shared;
    pohunek_test_support::wait::wait_until("the session to read as ended", || async move {
        let mut local = shared.lock().await;
        let info: protocol::SessionInfo =
            call(&mut **local, method::SESSION_INSPECT, json!(session.id)).await;
        info.runtime
            .is_some_and(|runtime| runtime.state == protocol::RuntimeState::Terminal)
            .then_some(())
    })
    .await;
}

/// The running processes whose arguments name `text`.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) fn processes_naming(text: &str) -> Vec<(u32, Vec<String>)> {
    std::fs::read_dir("/proc")
        .expect("read /proc")
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter(|process| runs(*process))
        .filter_map(|process| {
            let line = std::fs::read(format!("/proc/{process}/cmdline")).ok()?;
            let arguments: Vec<String> = line
                .split(|byte| *byte == 0)
                .map(|argument| String::from_utf8_lossy(argument).into_owned())
                .collect();
            arguments
                .iter()
                .any(|argument| argument.contains(text))
                .then_some((process, arguments))
        })
        .collect()
}

/// Whether `process` runs; one that only waits to be collected does not.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) fn runs(process: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{process}/stat")).is_ok_and(|status| {
        status
            .rsplit_once(") ")
            .is_some_and(|(_, rest)| !rest.starts_with('Z'))
    })
}

/// What the file `name` of the checkout holds on the session disk.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) fn file_on_disk(
    directory: &Path,
    session: &protocol::SessionInfo,
    name: &str,
) -> String {
    let disk = directory
        .join("sandbox/state/instances")
        .join(&session.id.0)
        .join("session.ext4");
    // A checkout whose path lies in the guest's memory is kept aside.
    // hermetic-allowed: #2933 the guest's own memory mounts are the subject
    let kept = ["/tmp", "/run", "/dev/shm"]
        .iter()
        .any(|memory| session.cwd.starts_with(memory));
    let tree = if kept { "/kept" } else { "/upper" };
    let read = std::process::Command::new("debugfs")
        .args(["-R", &format!("cat {tree}{}/{name}", session.cwd.display())])
        .arg(&disk)
        .output()
        .expect("run debugfs");
    String::from_utf8_lossy(&read.stdout).into_owned()
}

/// The disk holds work nothing else has, so it goes only when the removal
/// says so, with the seed no other session is using.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn removal_deletes_the_disk_on_request(
    local: &mut Framed<UnixStream, LinesCodec>,
    directory: &Path,
    session: &protocol::SessionInfo,
) {
    let instance = directory
        .join("sandbox/state/instances")
        .join(&session.id.0);
    let base = &session.sandbox.as_deref().expect("sandboxed").base_commit;
    let seed = directory.join("sandbox/seeds").join(format!("{base}.ext4"));
    assert!(seed.is_file(), "the seed of the base commit");

    let refusal = refused(local, method::SESSION_REMOVE, json!(session.id)).await;
    assert_eq!(refusal.code, "sandbox_work_not_taken", "{refusal:?}");
    assert!(
        instance.join("session.ext4").is_file(),
        "nothing is deleted"
    );

    let _: protocol::SessionRemoveResult = call(
        local,
        method::SESSION_REMOVE_DISCARDING_WORK,
        json!({"session_id": session.id}),
    )
    .await;
    assert!(!instance.exists(), "the disk goes with the session");
    assert!(!seed.exists(), "no session uses the seed");
}

/// What the program wrote just before a stop is on the session disk after it:
/// the machine syncs and powers off within the stop.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn stop_keeps_the_last_writes(
    local: &mut Framed<UnixStream, LinesCodec>,
    socket: &Path,
    directory: &Path,
    session: &protocol::SessionInfo,
) {
    // Only the file holds the two words joined: the screen shows them apart.
    let _: serde_json::Value = call(
        local,
        method::SESSION_INPUT,
        json!({"session_id": session.id, "text": "printf %s-%s last words > kept; echo '* -diff' > .gitattributes; echo wr-ote"}),
    )
    .await;
    pohunek_test_support::wait::wait_until("the file to be written", || {
        read_screen(socket, &session.id, &["\nwr-ote"])
    })
    .await;
    let refusal = refused(local, method::SESSION_REMOVE, json!(session.id)).await;
    assert_eq!(refusal.code, "sandbox_work_not_taken", "{refusal:?}");
    let step = refusal.recover.expect("a step");
    assert!(step.contains("pohunek session stop"), "{step}");
    let _: serde_json::Value = call(local, method::SESSION_STOP, json!(session.id)).await;

    assert_eq!(file_on_disk(directory, session, "kept"), "last-words");
    the_result_holds_what_was_left(local, directory, session).await;
}

/// A session started with a directory alone takes what is checked out there,
/// and what a sandbox cannot do with a target is refused rather than dropped.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn starts_from_the_named_checkout(
    local: &mut Framed<UnixStream, LinesCodec>,
    directory: &Path,
    repository: &Path,
) {
    let linked = directory.join("linked");
    let linked_name = linked.to_str().expect("a UTF-8 fixture path");
    git(
        repository,
        &["worktree", "add", "-q", "-b", "side", linked_name],
    );
    git(
        &linked,
        &["commit", "-q", "--allow-empty", "-m", "on the side"],
    );
    let below = linked.join("below");
    std::fs::create_dir(&below).expect("create a subdirectory");

    let request = |extra: serde_json::Value| {
        let mut request = json!({"agent": "shell", "cols": 100, "rows": 30, "sandbox": true});
        let fields = request.as_object_mut().expect("an object");
        fields.extend(extra.as_object().expect("an object").clone());
        request
    };
    for extra in [
        json!({"cwd": below}),
        json!({"cwd": linked, "repo": repository}),
    ] {
        let refusal = refused(local, method::SESSION_NEW, request(extra)).await;
        assert_eq!(refusal.code, "bad_request", "{refusal:?}");
    }

    let created: protocol::SessionNewResult =
        call(local, method::SESSION_NEW, request(json!({"cwd": linked}))).await;
    let session = created.session;
    let head = std::process::Command::new("git")
        .arg("-C")
        .arg(&linked)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("run git");
    assert_eq!(
        session.sandbox.expect("a sandboxed session").base_commit,
        String::from_utf8_lossy(&head.stdout).trim()
    );
    assert!(
        session
            .warnings
            .iter()
            .all(|warning| warning.kind == protocol::SessionWarningKind::SandboxToolLeftOut),
        "{:?}",
        session.warnings
    );
    let _: serde_json::Value = call(local, method::SESSION_STOP, json!(session.id)).await;
    let _: protocol::SessionRemoveResult =
        call(local, method::SESSION_REMOVE, json!(session.id)).await;
    assert!(!directory
        .join("sandbox/results")
        .join(format!("{}.git", session.id.0))
        .exists());

    // A branch that carries the derived name of a session is not its start.
    git(repository, &["branch", "sandbox/derived", "side"]);
    let created: protocol::SessionNewResult = call(
        local,
        method::SESSION_NEW,
        request(json!({"repo": repository, "name": "derived"})),
    )
    .await;
    let session = created.session;
    assert_eq!(
        session.sandbox.expect("a sandboxed session").base_commit,
        head_of(repository)
    );
    let _: serde_json::Value = call(local, method::SESSION_STOP, json!(session.id)).await;
}

/// Both forms of the host's answer say that a sandbox can be asked for.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn offers_sandboxes(client: &mut Framed<UnixStream, LinesCodec>) {
    for params in [json!({}), json!({"skip_runtime_probes": true})] {
        let inspected: serde_json::Value = call(client, method::HOST_INSPECT, params).await;
        assert_eq!(
            inspected["session_new_sandbox_supported"], true,
            "{inspected}"
        );
    }
}

/// Sets the sandbox up from the released files, in the order monitor, helper,
/// root image, kernel.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) async fn set_up(
    local: &mut Framed<UnixStream, LinesCodec>,
    directory: &Path,
    files: [&PathBuf; 4],
) {
    let names = [
        "firecracker",
        "cpu-template-helper",
        "rootfs-x86_64.ext4",
        "kernel-x86_64",
    ];
    let source = directory.join("source");
    std::fs::create_dir(&source).expect("create the source directory");
    for (name, path) in names.into_iter().zip(files) {
        std::os::unix::fs::symlink(path, source.join(name)).expect("link a file");
    }
    let params = json!({ "source_directory": source });
    let ready: SandboxStatus = call(local, method::SANDBOX_SETUP, params).await;
    assert_eq!(ready.state, SandboxSetupState::Ready, "{ready:?}");
}

/// The recent text of session `id`, once it holds every one of `wanted`.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) async fn read_screen(
    socket: &Path,
    id: &protocol::SessionId,
    wanted: &[&str],
) -> Option<String> {
    let mut local = connect_unix(socket).await;
    let read: protocol::SessionReadResult = call(
        &mut local,
        method::SESSION_READ,
        json!({"session_id": id, "source": "recent_unwrapped"}),
    )
    .await;
    wanted
        .iter()
        .all(|wanted| read.text.contains(wanted))
        .then_some(read.text)
}

/// Runs the host's git over `repository`, without the owner's configuration.
pub(crate) fn git(repository: &Path, arguments: &[&str]) {
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(repository)
        .args([
            "-c",
            "user.name=Owner",
            "-c",
            "user.email=owner@example.invalid",
        ])
        .args(arguments)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .status()
        .expect("run git");
    assert!(status.success(), "{arguments:?}");
}
