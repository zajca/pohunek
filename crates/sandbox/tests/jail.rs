//! What a jailed process can reach, and when it ends.
//!
//! The jailed program is this test binary running one of its ignored tests. A
//! host that cannot make an unprivileged user namespace skips these scenarios
//! and says so; `POHUNEK_SANDBOX_E2E=1` turns the skip into a failure.
//!
//! `POHUNEK_SANDBOX_OLD_BWRAP` names a bubblewrap without `--ro-bind-fd`, such
//! as an unpatched 0.9.0, so that the path-bound way of giving a jail an opened file runs
//! too.

use std::ffi::OsString;
use std::fs::File;
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::linux::net::SocketAddrExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{SocketAddr as UnixAddr, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{ChildStdout, Command, Stdio};
use std::sync::Arc;

use nix::fcntl::{fcntl, FcntlArg};
use pohunek_sandbox::import::GitProgram;
use pohunek_sandbox::jail::{
    Access, BindMethod, Bubblewrap, Jail, JailError, JailKeeper, Mount, Network, OpenedFile,
    RunningJail, Source,
};
use pohunek_sandbox::SandboxError;
use rustix::fs::{flock, FlockOperation};
use rustix::io::{fcntl_setfd, FdFlags};

/// Turns a skipped jail scenario into a failure.
const REQUIRE: &str = "POHUNEK_SANDBOX_E2E";
/// Names a bubblewrap that cannot bind an opened file.
const OLD_BWRAP: &str = "POHUNEK_SANDBOX_OLD_BWRAP";
/// Path of the test binary inside a jail.
const PROBE: &str = "/probe";
/// The writable directory inside a jail.
const WORK: &str = "/work";
/// What the probe is given where only the opened file matters.
const PROBE_NOTHING: [(&str, &str); 3] = [
    ("PROBE_TCP", "127.0.0.1:9"),
    ("PROBE_ABSTRACT", "pohunek-sandbox-nothing"),
    ("PROBE_SECRET", "/nothing"),
];
/// Where the opened file is shown inside a jail.
const GIVEN: &str = "/given";
/// Descriptors the probe looks at, more than a test process holds.
const HIGHEST_PROBED_DESCRIPTOR: i32 = 1024;
/// The file the holder locks, in the writable directory.
const LOCK: &str = "lock";

/// Host directories a dynamically linked test binary needs.
fn system_mounts() -> Vec<Mount> {
    ["/usr", "/lib", "/lib64"]
        .into_iter()
        .filter(|path| Path::new(path).exists())
        .map(|path| Mount {
            source: Source::Path(path.into()),
            inside: path.into(),
            access: Access::ReadOnly,
        })
        .collect()
}

/// A jail that runs the ignored test `role` of this binary.
fn jail(role: &str, network: Network, work: &Path, env: &[(&str, &str)]) -> Jail {
    let mut mounts = system_mounts();
    mounts.push(Mount {
        source: Source::Path(std::env::current_exe().expect("test executable")),
        inside: PROBE.into(),
        access: Access::ReadOnly,
    });
    mounts.push(Mount {
        source: Source::Path(work.to_path_buf()),
        inside: WORK.into(),
        access: Access::ReadWrite,
    });
    Jail {
        network,
        mounts,
        program: PROBE.into(),
        args: child_arguments(role),
        keep_open: None,
        env: env
            .iter()
            .map(|(name, value)| (name.into(), value.into()))
            .collect(),
    }
}

fn child_arguments(role: &str) -> Vec<OsString> {
    pohunek_test_support::exact_test_filter(module_path!(), role)
        .into_iter()
        .chain(["--ignored", "--nocapture", "--test-threads", "1"].map(str::to_owned))
        .map(OsString::from)
        .collect()
}

/// Bubblewrap, when this host can jail with it.
fn bubblewrap(work: &Path) -> Option<Bubblewrap> {
    let trial = Jail {
        program: "/usr/bin/true".into(),
        args: Vec::new(),
        ..jail("probe_child", Network::Isolated, work, &[])
    };
    match Bubblewrap::discover().and_then(|bwrap| bwrap.check(&trial).map(|()| bwrap)) {
        Ok(bwrap) => Some(bwrap),
        Err(error) => {
            assert!(
                std::env::var_os(REQUIRE).is_none(),
                "this host must run jail scenarios: {error}"
            );
            eprintln!("SKIPPED, this host cannot jail a process: {error}");
            None
        }
    }
}

/// The value of the line of `output` that reports `name`.
fn reported<'a>(output: &'a str, name: &str) -> &'a str {
    output
        .lines()
        .find_map(|line| line.split_once(&format!("probe {name}=")))
        .unwrap_or_else(|| panic!("no report of {name}: {output}"))
        .1
}

/// The bubblewraps to run: the host's, and an older one when one is named.
///
/// A run that requires every scenario must have both ways of binding.
fn bubblewraps(work: &Path) -> Vec<Bubblewrap> {
    let mut all: Vec<Bubblewrap> = bubblewrap(work).into_iter().collect();
    if let Some(named) = std::env::var_os(OLD_BWRAP) {
        let old = Bubblewrap::at(PathBuf::from(named)).expect("the older bubblewrap");
        assert_eq!(old.binding(), BindMethod::CheckedPath, "{OLD_BWRAP}");
        all.push(old);
    }
    for way in [BindMethod::OpenedFile, BindMethod::CheckedPath] {
        if all.iter().any(|bwrap| bwrap.binding() == way) {
            continue;
        }
        assert!(
            std::env::var_os(REQUIRE).is_none(),
            "this host must run both ways of binding: none of its bubblewraps binds by {way:?}; \
             {OLD_BWRAP} names one without --ro-bind-fd"
        );
        eprintln!("SKIPPED the {way:?} way: no bubblewrap of this run binds so");
    }
    all
}

#[test]
fn a_jailed_process_reaches_only_what_it_was_given() {
    let work = pohunek_test_support::tempdir().expect("work directory");
    let outside = pohunek_test_support::tempdir().expect("directory outside the jail");
    let secret = outside.path().join("secret");
    std::fs::write(&secret, "host file").expect("write the host file");
    let bwraps = bubblewraps(work.path());
    // hermetic-allowed: #2929 the listener is kept and only the jailed probe connects to it
    let tcp = TcpListener::bind("127.0.0.1:0").expect("listen on loopback");
    let tcp_address = tcp.local_addr().expect("loopback address").to_string();
    let abstract_name = format!("pohunek-sandbox-test-{}", std::process::id());
    let _abstract = UnixListener::bind_addr(
        &UnixAddr::from_abstract_name(&abstract_name).expect("abstract address"),
    )
    .expect("listen on an abstract socket");

    // A descriptor the caller left inheritable must not reach the jail.
    let inherited = File::open(&secret).expect("open the host file");
    fcntl_setfd(&inherited, FdFlags::empty()).expect("make the descriptor inheritable");
    let given = outside.path().join("given");
    std::fs::write(&given, "checked").expect("write the given file");
    let opened = Arc::new(OpenedFile::open(&given).expect("open the given file"));
    let keeper = JailKeeper::new().expect("keeper");

    // The host's network is the control: the same program reaches both
    // listeners there, so failing to reach them is the namespace's doing.
    let cases = bwraps.iter().flat_map(|bwrap| {
        [(Network::Isolated, "no"), (Network::Host, "yes")].map(|case| (bwrap, case))
    });
    for (bwrap, (network, reaches)) in cases {
        let mut jail = jail(
            "probe_child",
            network,
            work.path(),
            &[
                ("PROBE_TCP", &tcp_address),
                ("PROBE_ABSTRACT", &abstract_name),
                ("PROBE_SECRET", secret.to_str().expect("UTF-8 path")),
            ],
        );
        jail.mounts.push(Mount {
            source: Source::Opened(Arc::clone(&opened)),
            inside: GIVEN.into(),
            access: Access::ReadOnly,
        });
        let mut command = jail.command(bwrap).expect("jail command");
        command.stdout(Stdio::piped()).stderr(Stdio::inherit());
        let output = keeper
            .spawn(command)
            .and_then(RunningJail::wait_with_output)
            .expect("run the jail");
        assert!(output.status.success(), "{network:?}: {}", output.status);
        let output = String::from_utf8(output.stdout).expect("UTF-8 report");

        assert_eq!(reported(&output, "tcp"), reaches, "{network:?}");
        assert_eq!(reported(&output, "abstract"), reaches, "{network:?}");
        assert_eq!(reported(&output, "secret"), "no");
        assert_eq!(reported(&output, "write_root"), "no");
        assert_eq!(reported(&output, "write_system"), "no");
        assert_eq!(reported(&output, "write_work"), "yes");
        assert_eq!(reported(&output, "new_namespace"), "no");
        assert_eq!(
            reported(&output, "descriptors"),
            "",
            "{:?}",
            bwrap.binding()
        );
        assert_eq!(
            reported(&output, "given"),
            "checked",
            "{:?}",
            bwrap.binding()
        );
        assert_eq!(
            reported(&output, "environment"),
            "PROBE_ABSTRACT,PROBE_SECRET,PROBE_TCP,PWD"
        );
    }
}

#[test]
fn a_jail_never_shows_another_file_than_the_one_opened() {
    let work = pohunek_test_support::tempdir().expect("work directory");
    let outside = pohunek_test_support::tempdir().expect("directory outside the jail");
    let keeper = JailKeeper::new().expect("keeper");
    for (index, bwrap) in bubblewraps(work.path()).iter().enumerate() {
        let given = outside.path().join(format!("given-{index}"));
        std::fs::write(&given, "checked").expect("write the given file");
        let opened = Arc::new(OpenedFile::open(&given).expect("open the given file"));
        let mut jail = jail(
            "probe_child",
            Network::Isolated,
            work.path(),
            &PROBE_NOTHING,
        );
        jail.mounts.push(Mount {
            source: Source::Opened(Arc::clone(&opened)),
            inside: GIVEN.into(),
            access: Access::ReadOnly,
        });
        let mut command = jail.command(bwrap).expect("jail command");
        command.stdout(Stdio::piped()).stderr(Stdio::inherit());
        std::fs::rename(&given, outside.path().join(format!("moved-{index}")))
            .expect("move the given file");
        std::fs::write(&given, "swapped").expect("put another file in its place");

        let ran = keeper
            .spawn(command)
            .and_then(RunningJail::wait_with_output);
        match bwrap.binding() {
            BindMethod::OpenedFile => {
                let output = String::from_utf8(ran.expect("run").stdout).expect("UTF-8");
                assert_eq!(reported(&output, "given"), "checked");
                std::fs::remove_file(work.path().join("new")).expect("reset the work directory");
            }
            BindMethod::CheckedPath => {
                let error = ran.expect_err("another file is shown");
                assert!(error.to_string().contains("another file"), "{error}");
                // The probe leaves this file when it runs.
                assert!(!work.path().join("new").exists(), "the program ran anyway");
            }
        }
    }
}

#[test]
fn a_path_others_can_write_is_not_bound() {
    let work = pohunek_test_support::tempdir().expect("work directory");
    let outside = pohunek_test_support::tempdir().expect("directory outside the jail");
    let shared = outside.path().join("shared");
    std::fs::create_dir(&shared).expect("create the directory");
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o770))
        .expect("let the group write");
    let given = shared.join("given");
    std::fs::write(&given, "checked").expect("write the given file");
    let link = outside.path().join("link");
    std::os::unix::fs::symlink(&given, &link).expect("link");
    OpenedFile::open(&link).expect_err("a link is not opened");

    let opened = Arc::new(OpenedFile::open(&given).expect("open the given file"));
    let mut jail = jail(
        "probe_child",
        Network::Isolated,
        work.path(),
        &PROBE_NOTHING,
    );
    jail.mounts.push(Mount {
        source: Source::Opened(opened),
        inside: GIVEN.into(),
        access: Access::ReadOnly,
    });
    for bwrap in bubblewraps(work.path()) {
        let built = jail.command(&bwrap);
        match bwrap.binding() {
            BindMethod::OpenedFile => drop(built.expect("the descriptor is bound")),
            BindMethod::CheckedPath => assert!(
                matches!(&built, Err(JailError::Writable(path)) if *path == shared),
                "{built:?}"
            ),
        }
    }
}

#[test]
#[ignore = "the jailed half of a_jailed_process_reaches_only_what_it_was_given"]
fn probe_child() {
    // Listed first, before the probe opens anything itself.
    let descriptors: Vec<String> = (3..HIGHEST_PROBED_DESCRIPTOR)
        .filter(|descriptor| fcntl(*descriptor, FcntlArg::F_GETFD).is_ok())
        .map(|descriptor| descriptor.to_string())
        .collect();
    println!("probe descriptors={}", descriptors.join(","));
    println!(
        "probe given={}",
        std::fs::read_to_string(GIVEN).unwrap_or_default()
    );
    let answer = |ok: bool| if ok { "yes" } else { "no" };
    let writes = |path: &str| answer(std::fs::write(path, "x").is_ok());

    let tcp: SocketAddr = std::env::var("PROBE_TCP")
        .expect("probe address")
        .parse()
        .expect("address");
    println!("probe tcp={}", answer(TcpStream::connect(tcp).is_ok()));
    let abstract_address =
        UnixAddr::from_abstract_name(std::env::var("PROBE_ABSTRACT").expect("probe name"))
            .expect("abstract address");
    println!(
        "probe abstract={}",
        answer(UnixStream::connect_addr(&abstract_address).is_ok())
    );
    println!(
        "probe secret={}",
        answer(std::fs::read(std::env::var_os("PROBE_SECRET").expect("probe path")).is_ok())
    );
    println!("probe write_root={}", writes("/new"));
    println!("probe write_system={}", writes("/usr/new"));
    println!("probe write_work={}", writes("/work/new"));
    let namespace = Command::new("/usr/bin/unshare")
        .args(["--user", "/usr/bin/true"])
        .status()
        .expect("run unshare");
    println!("probe new_namespace={}", answer(namespace.success()));
    let mut names: Vec<String> = std::env::vars().map(|(name, _)| name).collect();
    names.sort();
    println!("probe environment={}", names.join(","));
}

/// Locks a file in the writable directory, reports it, and echoes lines until
/// it is killed. Its lock is released only by the end of its process.
#[test]
#[ignore = "the jailed process whose end the lifetime scenarios observe"]
fn holder_child() {
    let lock = File::create(Path::new(WORK).join(LOCK)).expect("create the lock file");
    flock(&lock, FlockOperation::LockExclusive).expect("lock");
    let mut out = std::io::stdout();
    writeln!(out, "held").expect("report");
    for line in std::io::stdin().lines() {
        writeln!(out, "echo {}", line.expect("line")).expect("echo");
    }
    // A closed input must not end the process: only the jail's end may.
    loop {
        std::thread::park();
    }
}

/// Reads lines until one contains `wanted`.
fn read_until(lines: &mut BufReader<ChildStdout>, wanted: &str) {
    let mut line = String::new();
    while !line.contains(wanted) {
        line.clear();
        let read = lines.read_line(&mut line).expect("read the child");
        assert_ne!(read, 0, "the child ended before it wrote {wanted:?}");
    }
}

/// Returns once no process holds the holder's lock.
fn wait_for_release(work: &Path) {
    let lock = File::open(work.join(LOCK)).expect("open the lock file");
    flock(&lock, FlockOperation::LockExclusive).expect("wait for the holder to end");
}

#[test]
fn a_jail_outlives_the_thread_that_asked_for_it_and_ends_with_its_keeper() {
    let work = pohunek_test_support::tempdir().expect("work directory");
    let Some(bwrap) = bubblewrap(work.path()) else {
        return;
    };
    let keeper = JailKeeper::new().expect("keeper");
    let kept = Arc::new(File::create(work.path().join("kept")).expect("create a file"));
    flock(&*kept, FlockOperation::LockExclusive).expect("lock it");
    let mut holder = jail("holder_child", Network::Isolated, work.path(), &[]);
    holder.keep_open = Some(Arc::clone(&kept));
    let mut command = holder.command(&bwrap).expect("jail command");
    command.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = std::thread::scope(|scope| {
        scope
            .spawn(|| keeper.spawn(command))
            .join()
            .expect("asking thread")
    })
    .expect("spawn the jail");
    let mut output = BufReader::new(child.take_stdout().expect("piped output"));
    let mut input = child.take_stdin().expect("piped input");
    read_until(&mut output, "held");
    writeln!(input, "ping").expect("write to the jail");
    read_until(&mut output, "echo ping");

    // The jail alone keeps the lock once the caller closed its file.
    drop(kept);
    drop(holder);
    let observer = File::open(work.path().join("kept")).expect("open the file");
    flock(&observer, FlockOperation::NonBlockingLockExclusive)
        .expect_err("the running jail holds the lock");

    drop(keeper);
    wait_for_release(work.path());
    child.wait().expect("reap the jail");
    flock(&observer, FlockOperation::LockExclusive).expect("free once the jail is gone");
}

#[test]
fn a_jail_ends_when_its_supervisor_is_killed() {
    let work = pohunek_test_support::tempdir().expect("work directory");
    if bubblewrap(work.path()).is_none() {
        return;
    }
    let mut supervisor = Command::new(std::env::current_exe().expect("test executable"))
        .args(child_arguments("supervisor_child"))
        .env("PROBE_WORK", work.path())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start the supervisor");
    let mut output = BufReader::new(supervisor.stdout.take().expect("piped output"));
    read_until(&mut output, "supervising");

    supervisor.kill().expect("kill the supervisor");
    supervisor.wait().expect("reap the supervisor");
    wait_for_release(work.path());
}

#[test]
#[ignore = "the killed half of a_jail_ends_when_its_supervisor_is_killed"]
fn supervisor_child() {
    let work = PathBuf::from(std::env::var_os("PROBE_WORK").expect("work directory"));
    let bwrap = Bubblewrap::discover().expect("bubblewrap");
    let keeper = JailKeeper::new().expect("keeper");
    let mut command = jail("holder_child", Network::Isolated, &work, &[])
        .command(&bwrap)
        .expect("jail command");
    command.stdout(Stdio::piped());
    let mut child = keeper.spawn(command).expect("spawn the jail");
    let mut output = BufReader::new(child.take_stdout().expect("piped output"));
    read_until(&mut output, "held");
    println!("supervising");
    // The holder never exits, so this waits until the supervisor is killed.
    child.wait().expect("wait for the jail");
}

/// A `bwrap` in `directory` that has every option a jail needs and then fails
/// as `says`.
fn failing_bubblewrap(directory: &Path, name: &str, says: &str) -> Bubblewrap {
    let path = directory.join(name);
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = --help ]; then\n  echo --sync-fd --disable-userns \
         --die-with-parent --new-session --info-fd --block-fd --ro-bind-fd\n  exit 0\nfi\n\
         echo '{says}' >&2\nexit 1\n"
    );
    pohunek_test_support::fs::write_file(&path, script.as_bytes()).expect("write the stand-in");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
        .expect("make the stand-in runnable");
    Bubblewrap::at(path).expect("the stand-in has the options")
}

/// A host that keeps bubblewrap from its namespaces is told how to allow it,
/// not to install a git that is there.
#[test]
fn the_git_probe_tells_a_host_without_jails_from_a_git_that_does_not_run() {
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let switch = directory
        .path()
        .join("proc/sys/kernel/apparmor_restrict_unprivileged_userns");
    std::fs::create_dir_all(switch.parent().expect("a folder")).expect("create");
    std::fs::write(&switch, "1\n").expect("restrict the host");
    let git = GitProgram::of([PathBuf::from("/usr/bin/git")]).expect("the host's git");
    let refusal = |name: &str, says: &str| {
        let bubblewrap = failing_bubblewrap(directory.path(), name, says);
        match git.check(directory.path(), &bubblewrap) {
            Err(SandboxError::Unavailable { what, remedy }) => (what, remedy),
            other => panic!("{name}: {other:?}"),
        }
    };

    let (what, remedy) = refusal(
        "restricted",
        "bwrap: loopback: Failed RTM_NEWADDR: Operation not permitted",
    );
    assert!(
        what.contains("apparmor_restrict_unprivileged_userns=1"),
        "{what}"
    );
    assert!(what.contains("RTM_NEWADDR"), "{what}");
    assert!(
        remedy.contains("apparmor_parser -r /etc/apparmor.d/bwrap"),
        "{remedy}"
    );

    for (name, says) in [
        (
            "without-the-program",
            "bwrap: execvp /usr/bin/git: No such file or directory",
        ),
        (
            "broken",
            "git: error while loading shared libraries: libz.so.1",
        ),
    ] {
        let (what, remedy) = refusal(name, says);
        assert!(
            what.starts_with("git does not run in the import jail"),
            "{what}"
        );
        assert!(remedy.starts_with("Install git"), "{remedy}");
    }
}

/// Host process identifiers whose command line contains `marker`.
fn processes_named(marker: &str) -> Vec<u32> {
    std::fs::read_dir("/proc")
        .expect("read /proc")
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let pid = entry.file_name().to_str()?.parse::<u32>().ok()?;
            let cmdline = std::fs::read(entry.path().join("cmdline")).ok()?;
            String::from_utf8_lossy(&cmdline)
                .contains(marker)
                .then_some(pid)
        })
        .collect()
}

/// Killing a jail immediately after bubblewrap forks its inner PID 1 monitor
/// must leave no orphaned monitor or child process behind (#2951).
#[test]
fn killing_a_jail_right_after_spawn_leaves_no_process() {
    const TRIALS: usize = 32;
    const DRAIN_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);
    let work = pohunek_test_support::tempdir().expect("work directory");
    let Some(bwrap) = bubblewrap(work.path()) else {
        return;
    };
    let keeper = JailKeeper::new().expect("keeper");
    for trial in 0..TRIALS {
        let marker = format!("pohunek-kill-race-{}-{trial}", std::process::id());
        let command = Jail {
            network: Network::Isolated,
            mounts: system_mounts(),
            program: "/usr/bin/sh".into(),
            args: vec!["-c".into(), "sleep 60".into(), marker.clone().into()],
            keep_open: None,
            env: Vec::new(),
        }
        .command(&bwrap)
        .expect("jail command");
        let mut running = keeper.spawn(command).expect("spawn the jail");
        let outer = running.id();
        // Poll outer bwrap's direct children list (one file read, no full
        // /proc scan) so the kill lands right after clone(), inside the
        // pre-PDEATHSIG startup window on unfixed code.
        let children = format!("/proc/{outer}/task/{outer}/children");
        let wait_deadline = std::time::Instant::now() + DRAIN_LIMIT;
        while std::time::Instant::now() < wait_deadline {
            match std::fs::read_to_string(&children) {
                Ok(text) if !text.trim().is_empty() => break,
                Err(_) => break,
                Ok(_) => std::thread::yield_now(),
            }
        }
        running.kill().expect("kill the jail");
        running.wait().expect("reap the jail");
        let drain_deadline = std::time::Instant::now() + DRAIN_LIMIT;
        let leftovers = loop {
            let found = processes_named(&marker);
            if found.is_empty() || std::time::Instant::now() >= drain_deadline {
                break found;
            }
            std::thread::yield_now();
        };
        for &pid in &leftovers {
            if let Ok(raw) = i32::try_from(pid) {
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(raw),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
        }
        assert!(
            leftovers.is_empty(),
            "trial {trial}: jail processes survived kill (outer={outer}): {leftovers:?}"
        );
    }
}
