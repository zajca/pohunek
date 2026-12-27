//! The provider with a real Firecracker and KVM.
//!
//! These scenarios run when the variables below name the host files, and
//! otherwise say that they were skipped. `POHUNEK_SANDBOX_E2E=1` turns the
//! skip into a failure.
//!
//! - `POHUNEK_SANDBOX_FIRECRACKER`, `POHUNEK_SANDBOX_CPU_HELPER`: the release
//!   binaries of one Firecracker version;
//! - `POHUNEK_SANDBOX_KERNEL`, `POHUNEK_SANDBOX_ROOTFS`: a guest kernel and
//!   root image, in a directory only the owner writes;
//! - `POHUNEK_SANDBOX_GUEST`: the statically linked `pohunek-sandbox-guest`;
//! - `POHUNEK_SANDBOX_SUPERVISOR`: the statically linked `pohunek-sandbox`.

use std::fs::File;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpStream;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use pohunek_sandbox::control::{GuestUser, Program};
use pohunek_sandbox::egress::Policy;
use pohunek_sandbox::firecracker::{run, Firecracker, Images, Session};
use pohunek_sandbox::host_command::{Action, Reply, Request};
use pohunek_sandbox::import::{import, GitProgram, Request as ImportRequest, Verdict, LIMITS};
use pohunek_sandbox::ExtraRef;
use pohunek_sandbox::{
    initrd, Artifact, Checkout, InstanceId, Plan, Readiness, ReapOutcome, SandboxError,
    StopOutcome, Vendor, VsockPort,
};
use rustix::fs::{flock, FlockOperation};
use rustix::pty::{grantpt, openpt, ptsname, unlockpt, OpenptFlags};
use rustix::termios::{tcsetwinsize, Winsize};
use tempfile::TempDir;

use crate::files::digest;
use crate::netns::{ip, run_inside, Peer};

const MONITOR: &str = "POHUNEK_SANDBOX_FIRECRACKER";
const HELPER: &str = "POHUNEK_SANDBOX_CPU_HELPER";
const KERNEL: &str = "POHUNEK_SANDBOX_KERNEL";
const ROOTFS: &str = "POHUNEK_SANDBOX_ROOTFS";
const GUEST: &str = "POHUNEK_SANDBOX_GUEST";
const SUPERVISOR: &str = "POHUNEK_SANDBOX_SUPERVISOR";
const REQUIRE: &str = "POHUNEK_SANDBOX_E2E";

/// One set-up provider with its files in a directory of its own.
struct Host {
    directory: TempDir,
    provider: Firecracker,
}

fn artifact(path: PathBuf) -> Artifact {
    let content = std::fs::read(&path).expect("read the host file");
    Artifact {
        sha256: digest(&content),
        path,
    }
}

impl Host {
    /// A provider whose guest runs the helper, or `None` with a message when
    /// the host files are not named.
    fn set_up() -> Option<Self> {
        Self::set_up_with(None)
    }

    /// Like [`Host::set_up`], with `ramdisk` in place of the helper's.
    fn set_up_with(ramdisk: Option<&[u8]>) -> Option<Self> {
        let (directory, provider) = Self::unprepared(ramdisk)?;
        let missing = provider.probe();
        assert!(
            matches!(&missing, Readiness::Missing { what, .. } if what.contains("not set up")),
            "{missing:?}"
        );
        provider.setup().expect("setup checks the CPU template");
        let ready = provider.probe();
        assert!(matches!(ready, Readiness::Ready { .. }), "{ready:?}");
        Some(Self {
            directory,
            provider,
        })
    }

    /// The provider before its setup, and the directory of its files.
    fn unprepared(ramdisk: Option<&[u8]>) -> Option<(TempDir, Firecracker)> {
        let (Some(monitor), Some(helper), Some(kernel), Some(rootfs), Some(guest), Some(binary)) = (
            std::env::var_os(MONITOR),
            std::env::var_os(HELPER),
            std::env::var_os(KERNEL),
            std::env::var_os(ROOTFS),
            std::env::var_os(GUEST),
            std::env::var_os(SUPERVISOR),
        ) else {
            assert!(
                std::env::var_os(REQUIRE).is_none(),
                "this host must run the machine scenarios, but its files are not named"
            );
            eprintln!(
                "SKIPPED, needs KVM and {MONITOR}, {HELPER}, {KERNEL}, {ROOTFS}, {GUEST}, \
                 {SUPERVISOR}"
            );
            return None;
        };
        let directory = pohunek_test_support::tempdir().expect("fixture directory");
        let initrd_path = directory.path().join("initrd");
        let guest = std::fs::read(PathBuf::from(guest)).expect("read the guest helper");
        let content = ramdisk.map_or_else(|| initrd::archive(&guest), <[u8]>::to_vec);
        std::fs::write(&initrd_path, content).expect("write the initrd");
        let provider = Firecracker {
            state_directory: directory.path().join("state"),
            supervisor: binary.into(),
            images: Images {
                monitor: artifact(monitor.into()),
                template_helper: artifact(helper.into()),
                kernel: artifact(kernel.into()),
                initrd: artifact(initrd_path),
                root_disk: artifact(rootfs.into()),
            },
        };
        Some((directory, provider))
    }

    fn session_disk(&self, instance: &str) -> PathBuf {
        self.provider
            .state_directory
            .join("instances")
            .join(instance)
            .join("session.ext4")
    }

    fn plan(&self, instance: &str) -> Plan {
        Plan {
            instance: InstanceId::new(instance).expect("instance id"),
            kernel: self.provider.images.kernel.clone(),
            initrd: self.provider.images.initrd.clone(),
            read_only_disks: vec![self.provider.images.root_disk.clone()],
            session_disk: self.session_disk(instance),
            session_disk_mib: 256,
            checkout: None,
            user: None,
            tool_disks: Vec::new(),
            network: None,
            login: None,
            vsock: vec![VsockPort::Control, VsockPort::Terminal, VsockPort::Hooks],
            cpus: 1,
            memory_mib: 512,
        }
    }

    /// The supervisor command that runs the shell `script` in the instance.
    fn command(&self, plan: &Plan, script: &str) -> Command {
        self.command_with(plan, script, None)
    }

    /// Like [`Host::command`], with a hook socket for the guest's reports.
    fn command_with(&self, plan: &Plan, script: &str, hook_socket: Option<&Path>) -> Command {
        self.provider.prepare(plan).expect("prepare");
        let launch = self.provider.launch(&plan.instance).expect("launch");
        let mut command = Command::new(launch.program);
        command.args(launch.args).args(["--stop-grace-ms", "10000"]);
        if let Some(socket) = hook_socket {
            command.arg("--hook-socket").arg(socket);
        }
        command
            .args(["--cwd", "/", "--", "/bin/sh", "-c", script])
            .env_clear()
            .env("PATH", "/usr/bin:/bin");
        command
    }

    /// Starts the supervisor of `plan` on a new terminal of the given size.
    fn start(&self, plan: &Plan, script: &str, rows: u16, cols: u16) -> Supervisor {
        Supervisor::on_a_terminal(self.command(plan, script), rows, cols)
    }
}

fn resize(terminal: &File, rows: u16, cols: u16) {
    tcsetwinsize(
        terminal,
        Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )
    .expect("set the terminal size");
}

/// A running supervisor seen through its terminal.
struct Supervisor {
    child: Child,
    terminal: File,
    seen: String,
}

/// A scenario that fails leaves no machine: the jail ends with its supervisor.
impl Drop for Supervisor {
    fn drop(&mut self) {
        // Both fail for a supervisor already waited for.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Supervisor {
    /// Starts `command` on a new terminal of the given size.
    fn on_a_terminal(mut command: Command, rows: u16, cols: u16) -> Self {
        let terminal = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC)
            .expect("open a terminal");
        grantpt(&terminal).expect("grant");
        unlockpt(&terminal).expect("unlock");
        let slave_path = ptsname(&terminal, Vec::new()).expect("terminal path");
        let slave = File::options()
            .read(true)
            .write(true)
            .open(slave_path.to_str().expect("UTF-8 path"))
            .expect("open the terminal's other side");
        let terminal = File::from(terminal);
        resize(&terminal, rows, cols);
        let child = command
            .stdin(Stdio::from(slave.try_clone().expect("clone")))
            .stdout(Stdio::from(slave.try_clone().expect("clone")))
            .stderr(Stdio::from(slave))
            .spawn()
            .expect("start the supervisor");
        // The command holds the other side open until it is dropped.
        drop(command);
        Self {
            child,
            terminal,
            seen: String::new(),
        }
    }

    /// Reads the terminal until it has shown `wanted`.
    fn expect(&mut self, wanted: &str) {
        let mut buffer = [0; 4096];
        while !self.seen.contains(wanted) {
            // A terminal nobody holds any more reports an error, not an end.
            let read = self.terminal.read(&mut buffer).unwrap_or(0);
            assert_ne!(read, 0, "ended without {wanted:?}: {:?}", self.seen);
            self.seen
                .push_str(&String::from_utf8_lossy(&buffer[..read]));
        }
    }

    fn signal(&self, signal: Signal) {
        let pid = i32::try_from(self.child.id()).expect("process id");
        kill(Pid::from_raw(pid), signal).expect("signal the supervisor");
    }

    /// The supervisor's exit code, after its terminal drained.
    fn exit_code(&mut self) -> (Option<i32>, String) {
        let mut buffer = [0; 4096];
        while let Ok(read @ 1..) = self.terminal.read(&mut buffer) {
            self.seen
                .push_str(&String::from_utf8_lossy(&buffer[..read]));
        }
        let status = self.child.wait().expect("wait for the supervisor");
        (status.code(), std::mem::take(&mut self.seen))
    }
}

#[test]
fn a_program_in_the_machine_gets_a_terminal_input_resizes_and_a_stop() {
    let Some(host) = Host::set_up() else {
        return;
    };

    let plan = host.plan("s-terminal");
    let mut session = host.start(
        &plan,
        "stty size; echo cache:$(tr ' ' - < /sys/block/vdb/queue/write_cache); \
         echo kept > /kept; echo ready; read line; echo \"got:$line\"; \
         while [ \"$(stty size)\" != '40 120' ]; do sleep 0.05; done; echo resized; exit 7",
        30,
        100,
    );
    session.expect("30 100");
    session.expect("ready");
    // The session disk takes flushes, so what the guest syncs reaches the
    // host's disk. The program prints this before it says it is ready.
    assert!(
        session.seen.contains("cache:write-back"),
        "{:?}",
        session.seen
    );
    session.terminal.write_all(b"hello\r").expect("type");
    session.expect("got:hello");
    resize(&session.terminal, 40, 120);
    // The terminal is not the supervisor's controlling one, so the signal the
    // kernel would send is sent here.
    session.signal(Signal::SIGWINCH);
    session.expect("resized");
    let (code, output) = session.exit_code();
    assert_eq!(code, Some(7), "{output}");

    // The same instance again: the session disk kept what the program wrote.
    let mut session = host.start(
        &plan,
        "trap 'echo stopping; exit 3' TERM; cat /kept; echo waiting; \
         while :; do sleep 0.05; done",
        24,
        80,
    );
    session.expect("kept");
    session.expect("waiting");
    session.signal(Signal::SIGTERM);
    session.expect("stopping");
    let (code, output) = session.exit_code();
    assert_eq!(code, Some(3), "{output}");

    // A program that writes much and ends at once loses nothing of it.
    let mut session = host.start(&plan, "seq 1 150000", 24, 80);
    let (code, output) = session.exit_code();
    assert_eq!(code, Some(0));
    let lines: Vec<&str> = output.lines().map(str::trim_end).collect();
    assert_eq!(lines.len(), 150_000, "lines of output");
    assert!(
        lines
            .iter()
            .enumerate()
            .all(|(index, line)| *line == (index + 1).to_string()),
        "a line is missing or damaged"
    );
}

/// Runs the host's git over `repository`, without the owner's configuration.
fn host_git(repository: &Path, arguments: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repository)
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
}

#[test]
fn a_checkout_from_the_seed_disk_takes_commits_that_survive_a_launch() {
    let Some(host) = Host::set_up() else {
        return;
    };
    let seed = host.directory.path().join("seed.git");
    let source = host.directory.path().join("source");
    std::fs::create_dir(&source).expect("create the repository");
    host_git(&source, &["init", "-q", "-b", "main"]);
    std::fs::write(source.join("tracked"), "from the host\n").expect("write a file");
    host_git(&source, &["add", "tracked"]);
    host_git(
        &source,
        &[
            "-c",
            "user.name=Host",
            "-c",
            "user.email=host@example.invalid",
            "commit",
            "-qm",
            "base",
        ],
    );
    let commit = host_git(&source, &["rev-parse", "HEAD"]);
    host_git(
        &source,
        &[
            "clone",
            "-q",
            "--bare",
            ".",
            seed.to_str().expect("UTF-8 path"),
        ],
    );
    let image = host.directory.path().join("seed.ext4");
    host.provider
        .seed(&seed, &image)
        .expect("write the seed disk");

    let mut plan = host.plan("s-checkout");
    plan.read_only_disks.push(artifact(image));
    plan.vsock.push(VsockPort::Git);
    plan.checkout = Some(Checkout {
        path: "/home/owner/work/project".to_owned(),
        commit: commit.clone(),
        branch: "sandbox/scenario".to_owned(),
        author_name: "Inside".to_owned(),
        author_email: "inside@example.invalid".to_owned(),
        started: 0,
        extra_ref: None,
    });
    a_checkout_that_fails_is_made_again(&host, &mut plan);
    let mut session = host.start(
        &plan,
        "cd /home/owner/work/project && test -z \"$(git remote)\" && echo alone \
         && cat tracked && git rev-parse --abbrev-ref HEAD \
         && echo change >> tracked && git commit -qam inside && echo made:$(git rev-list --count HEAD):$(git log -1 --format=%an) \
         && echo loose > untracked && git init -q dep \
         && git clone -q . mirror && git init -q vendor \
         && git -C vendor -c user.name=v -c user.email=v@example.invalid \
         commit -q --allow-empty -m only-here && git add mirror vendor && git commit -qm pointers \
         && { setsid sh -c 'trap \"echo late > on-term; exit 0\" TERM; : > /home/owner/trapped; sleep 60 & wait' \
         </dev/null >/dev/null 2>&1 & } && while [ ! -e /home/owner/trapped ]; do sleep 0.01; done",
        24,
        100,
    );
    session.expect("alone");
    session.expect("from the host");
    session.expect("sandbox/scenario");
    session.expect("made:2:Inside");
    let (code, output) = session.exit_code();
    assert_eq!(code, Some(0), "{output}");

    taken_in(&host, "s-checkout", &seed, &commit);

    // The next launch leaves the work as it was.
    let mut session = host.start(
        &plan,
        "cd /home/owner/work/project && echo kept:$(git rev-list --count HEAD):$(tail -1 tracked)",
        24,
        100,
    );
    session.expect("kept:3:change");
    let (code, output) = session.exit_code();
    assert_eq!(code, Some(0), "{output}");
}

/// The guest's `/tmp`, `/run` and `/dev/shm` are memory. A checkout or a home
/// whose host path lies below one of them is kept on the session disk all the
/// same: everything in it is there after a stop and the next launch.
#[test]
fn work_whose_path_lies_in_the_guests_memory_outlasts_a_stop() {
    let Some(host) = Host::set_up() else {
        return;
    };
    let source = host.directory.path().join("source");
    std::fs::create_dir(&source).expect("create the repository");
    host_git(&source, &["init", "-q", "-b", "main"]);
    std::fs::write(source.join("tracked"), "from the host\n").expect("write a file");
    host_git(&source, &["add", "tracked"]);
    host_git(
        &source,
        &[
            "-c",
            "user.name=Host",
            "-c",
            "user.email=host@example.invalid",
            "commit",
            "-qm",
            "base",
        ],
    );
    let commit = host_git(&source, &["rev-parse", "HEAD"]);
    let seed = host.directory.path().join("seed.git");
    let bare = seed.to_str().expect("UTF-8 path");
    host_git(&source, &["clone", "-q", "--bare", ".", bare]);
    let image = host.directory.path().join("seed.ext4");
    host.provider
        .seed(&seed, &image)
        .expect("write the seed disk");

    // Below a memory mount; directly in one; inside a home that is in one.
    for (number, (path, home)) in [
        ("/dev/shm/owner/work/project", "/home/owner"),
        // hermetic-allowed: #2933 the guest's own /tmp is the subject
        ("/tmp/project", "/home/owner"),
        ("/run/owner/work/project", "/run/owner"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut plan = host.plan(&format!("s-memory-{number}"));
        plan.read_only_disks.push(artifact(image.clone()));
        plan.vsock.push(VsockPort::Git);
        plan.user = GuestUser::of("owner", 1000, 1000, home);
        plan.checkout = Some(Checkout {
            path: path.to_owned(),
            commit: commit.clone(),
            branch: "sandbox/scenario".to_owned(),
            author_name: "Inside".to_owned(),
            author_email: "inside@example.invalid".to_owned(),
            started: 0,
            extra_ref: None,
        });
        // An ignored file, a stash, a second branch and a file written last.
        let mut session = host.start(
            &plan,
            &format!(
                "cd {path} && echo '*.ignored' >> .git/info/exclude && echo kept > a.ignored \
                 && echo more >> tracked && git stash -q && git branch second \
                 && echo in-home > $HOME/note && echo last-words > last && echo wr\"\"ote"
            ),
            24,
            100,
        );
        session.expect("wrote");
        let (code, output) = session.exit_code();
        assert_eq!(code, Some(0), "{path}: {output}");
        // Nothing is left for a mount to replay.
        let header = Command::new("dumpe2fs")
            .arg("-h")
            .arg(host.session_disk(&format!("s-memory-{number}")))
            .output()
            .expect("run dumpe2fs");
        let header = String::from_utf8_lossy(&header.stdout);
        assert!(header.contains("has_journal"), "{header}");
        assert!(!header.contains("needs_recovery"), "{path}: {header}");

        let mut session = host.start(
            &plan,
            &format!(
                "cd {path} && echo all:$(cat a.ignored):$(git stash list | wc -l):$(git rev-parse \
                 --abbrev-ref second):$(cat $HOME/note):$(cat last)"
            ),
            24,
            100,
        );
        session.expect("all:kept:1:second:in-home:last-words");
        let (code, output) = session.exit_code();
        assert_eq!(code, Some(0), "{path}: {output}");
    }
}

/// A first launch that cannot finish its checkout, which the next one must
/// not take for a finished one.
fn a_checkout_that_fails_is_made_again(host: &Host, plan: &mut Plan) {
    let checkout = plan.checkout.as_mut().expect("a checkout");
    checkout.extra_ref = Some(ExtraRef {
        name: "refs/pohunek/extra".to_owned(),
        // No object of the seed: the checkout ends at this step.
        commit: "1".repeat(40),
    });
    let mut session = host.start(plan, "echo ran", 24, 100);
    let (code, output) = session.exit_code();
    assert_eq!(code, Some(1), "{output}");
    assert!(output.contains("the guest failed"), "{output}");
    plan.checkout.as_mut().expect("a checkout").extra_ref = None;
    // The instance is described again for the plan that works; its session
    // disk, with what the launch left, stays.
    let record = host
        .provider
        .state_directory
        .join("instances/s-checkout/instance.json");
    std::fs::remove_file(record).expect("forget the plan");
}

/// What the guest sent as it ended passes the import jail: its commit, the
/// uncommitted file on top of it, and the folder with its own repository named
/// as left out.
fn taken_in(host: &Host, instance: &str, seed: &Path, base: &str) {
    let spool = host
        .provider
        .state_directory
        .join("instances")
        .join(instance)
        .join("export/final");
    let packs = host.directory.path().join("packs");
    std::fs::create_dir(&packs).expect("create the pack directory");
    let git = GitProgram::find(std::env::var_os("PATH").as_deref()).expect("a git");
    let answer = import(&ImportRequest {
        program: &host.provider.supervisor,
        spool: &spool,
        output: &host.directory.path().join("import"),
        seed,
        packs: &packs,
        base,
        known: &[],
        git: &git,
        limits: LIMITS,
    })
    .expect("import");
    let (Verdict::Accepted { tip: head, .. }, Verdict::Accepted { tip: snapshot, .. }) =
        (&answer.commits, &answer.snapshot)
    else {
        panic!("not accepted: {answer:?}");
    };
    assert_ne!(head, snapshot);
    // "dep" and "vendor", in hex. "mirror" points at a commit the export
    // carries; the commit "vendor" points at is nowhere else.
    assert_eq!(answer.left_out, ["646570", "76656e646f72"], "{answer:?}");
    assert!(!answer.unexported_refs, "{answer:?}");

    // The accepted packs beside the seed hold exactly what was made.
    let taken = host.directory.path().join("taken.git");
    host_git(
        host.directory.path(),
        &[
            "clone",
            "-q",
            "--bare",
            "--shared",
            seed.to_str().expect("UTF-8 path"),
            "taken.git",
        ],
    );
    for entry in std::fs::read_dir(&packs).expect("read the packs") {
        let path = entry.expect("a pack").path();
        let name = path.file_name().expect("a name");
        std::fs::copy(&path, taken.join("objects/pack").join(name)).expect("copy a pack");
    }
    let files = host_git(&taken, &["ls-tree", "--name-only", snapshot]);
    // "on-term" is what a process left behind wrote as it was ended.
    assert_eq!(files, "mirror\non-term\ntracked\nuntracked\nvendor");
    assert_eq!(host_git(&taken, &["rev-parse", &format!("{head}~2")]), base);
}

#[test]
fn a_machine_whose_guest_reports_nothing_ends_as_not_applied() {
    // Not an initial ramdisk: the kernel panics and the monitor exits, so no
    // report ever arrives.
    let Some(host) = Host::set_up_with(Some(b"no helper")) else {
        return;
    };
    let plan = host.plan("s-gate");
    host.provider.prepare(&plan).expect("prepare");
    host.provider.prepare(&plan).expect("prepare again");
    let other = Plan {
        memory_mib: 768,
        ..plan.clone()
    };
    host.provider
        .prepare(&other)
        .expect_err("another plan under one id");

    let program = Program {
        argv: vec!["/bin/true".to_owned()],
        env: Vec::new(),
        cwd: "/".to_owned(),
    };
    let session = Session {
        program,
        hook_socket: None,
        stop_grace: Duration::from_secs(10),
        confirm: None,
    };
    let ended =
        run(&host.provider.state_directory, &plan.instance, session).expect_err("no report");
    // A panicking guest reboots, which ends the monitor with success; a monitor
    // that refuses its configuration ends with a failure.
    assert!(
        matches!(&ended, SandboxError::NotApplied { reason } if reason.contains("before its report: exit status: 0")),
        "{ended}"
    );

    // Without the helper or the supervisor nothing launches, and the reason
    // names the file.
    let without_supervisor = Firecracker {
        supervisor: host.directory.path().join("no-supervisor"),
        ..host.provider.clone()
    };
    std::fs::remove_file(&host.provider.images.initrd.path).expect("remove the initrd");
    for (provider, absent) in [
        (&host.provider, "initrd is absent"),
        (&without_supervisor, "no-supervisor is absent"),
    ] {
        let state = provider.probe();
        assert!(
            matches!(&state, Readiness::Missing { what, .. } if what.ends_with(absent)),
            "{state:?}"
        );
        provider.launch(&plan.instance).expect_err(absent);
    }
}

#[test]
fn the_guest_reaches_the_owner_only_through_the_relay() {
    let Some(host) = Host::set_up() else {
        return;
    };
    // The worker's hook socket, in a directory of its own.
    let hook_directory = host.directory.path().join("h");
    std::fs::create_dir(&hook_directory).expect("hook directory");
    let hook_socket = hook_directory.join("hook.sock");
    let worker = UnixListener::bind(&hook_socket).expect("hook socket");
    // Answers the report of each of the two launches.
    let answering = std::thread::spawn(move || {
        [(); 2].map(|()| {
            let (stream, _) = worker.accept().expect("a report");
            let mut line = String::new();
            BufReader::new(&stream)
                .read_line(&mut line)
                .expect("read the report");
            (&stream).write_all(b"accepted\n").expect("answer");
            line
        })
    });
    // Unique to this run, so a match in an argument list is this value.
    let secret = format!("synthetic-secret-{}", std::process::id());

    let plan = host.plan("s-relay");
    host.provider.prepare(&plan).expect("prepare");
    let script = "python3 -c 'import os,socket\n\
s=socket.socket(socket.AF_UNIX)\n\
s.connect(os.environ[\"POHUNEK_WORKER_SOCKET_PATH\"])\n\
s.sendall(b\"{\\\"type\\\":\\\"identity_report\\\"}\\n\")\n\
print(\"answer\", s.makefile().readline().strip())'; \
        printf 'a\\033]52;c;aGk=\\007b\\n'; echo \"token:${TOKEN:+set}\"; read line";
    let mut command = host.command_with(&plan, script, Some(&hook_socket));
    command
        .env("TOKEN", &secret)
        .env("POHUNEK_WORKER_SOCKET_PATH", &hook_socket);
    let mut session = Supervisor::on_a_terminal(command, 24, 80);
    session.expect("answer accepted");
    session.expect("token:set");

    // The program has the value while no argument list on the host does.
    let listed = std::fs::read_dir("/proc")
        .expect("list processes")
        .filter_map(|entry| std::fs::read(entry.ok()?.path().join("cmdline")).ok())
        .filter(|cmdline| String::from_utf8_lossy(cmdline).contains(&secret))
        .count();
    assert_eq!(listed, 0, "an argument list shows the value");

    session.terminal.write_all(b"\r").expect("type");
    let (code, output) = session.exit_code();
    assert_eq!(code, Some(0), "{output:?}");
    assert!(
        output.contains("ab") && !output.contains("]52;"),
        "{output:?}"
    );

    // Again on the same disk, where the first launch left its hook socket.
    let mut command = host.command_with(&plan, script, Some(&hook_socket));
    command.env("POHUNEK_WORKER_SOCKET_PATH", &hook_socket);
    let mut session = Supervisor::on_a_terminal(command, 24, 80);
    session.expect("answer accepted");
    session.terminal.write_all(b"\r").expect("type");
    let (code, output) = session.exit_code();
    assert_eq!(code, Some(0), "{output:?}");
    let report = "{\"type\":\"identity_report\"}\n";
    assert_eq!(answering.join().expect("worker"), [report, report]);

    // A plan without the hook port carries no report to the worker.
    let without = Plan {
        vsock: vec![VsockPort::Control, VsockPort::Terminal],
        ..host.plan("s-no-hooks")
    };
    let mut command = host.command_with(&without, script, Some(&hook_socket));
    command.env("POHUNEK_WORKER_SOCKET_PATH", &hook_socket);
    let mut session = Supervisor::on_a_terminal(command, 24, 80);
    // The read at the end of the script shows that the report was answered or
    // given up.
    session.expect("token:");
    session.terminal.write_all(b"\r").expect("type");
    let (code, output) = session.exit_code();
    assert_eq!(code, Some(0), "{output:?}");
    assert!(!output.contains("accepted"), "{output:?}");
}

#[test]
fn a_guest_that_cannot_run_the_program_says_why() {
    let Some(host) = Host::set_up() else {
        return;
    };
    let plan = host.plan("s-broken");
    host.provider.prepare(&plan).expect("prepare");
    let disk = File::options()
        .write(true)
        .open(host.session_disk("s-broken"))
        .expect("open the session disk");
    // Without a file system the guest cannot put its root on the disk.
    disk.set_len(0).expect("empty the disk");
    disk.set_len(16 * 1024 * 1024).expect("size the disk");

    let output = host
        .command(&plan, "echo ran")
        .stdin(Stdio::null())
        .output()
        .expect("run the supervisor");
    let shown = String::from_utf8_lossy(&output.stdout);
    let error = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{shown} {error}");
    assert!(
        shown.contains("the guest failed") && shown.contains("mount"),
        "{shown:?} {error}"
    );
    assert!(!shown.contains("ran\r"), "{shown:?}");

    // A program too large to be sent is refused before any machine starts.
    let plan = host.plan("s-oversized");
    let mut command = host.command(&plan, "echo ran");
    for name in ["ONE", "TWO", "THREE", "FOUR", "FIVE", "SIX"] {
        command.env(name, "x".repeat(100 * 1024));
    }
    let disk = host.session_disk("s-oversized");
    let before = digest(&std::fs::read(&disk).expect("read the new disk"));
    let output = command
        .stdin(Stdio::null())
        .output()
        .expect("run the supervisor");
    let error = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{error}");
    assert!(error.contains("more than"), "{error}");
    let after = digest(&std::fs::read(&disk).expect("read the disk"));
    assert_eq!(before, after, "the session disk was written");
}

/// The vendor and model of this computer's processor, as the kernel names them.
fn processor() -> String {
    let info = std::fs::read_to_string("/proc/cpuinfo").expect("read the processor");
    ["vendor_id", "model name"]
        .map(|key| {
            info.lines()
                .find(|line| line.starts_with(key))
                .and_then(|line| line.split_once(':'))
                .map_or("an unnamed processor", |(_, value)| value.trim())
        })
        .join(" ")
}

#[test]
fn a_launch_without_an_effective_cpu_template_ends_before_the_session_disk_is_mounted() {
    // Intel's template leaves SVM visible on AMD, which makes it a template
    // that does nothing there.
    if Vendor::of_this_processor() != Some(Vendor::Amd) {
        // No processor setting of this scenario applies elsewhere, so it is not
        // a failure of a required run.
        eprintln!(
            "SKIPPED a_launch_without_an_effective_cpu_template on {}: its template that does \
             nothing is Intel's on an AMD processor",
            processor()
        );
        return;
    }
    let Some(host) = Host::set_up() else {
        return;
    };
    let record = host.provider.state_directory.join("setup.json");
    let applied = std::fs::read_to_string(&record).expect("setup record");
    let ineffective = applied.replace("\"vendor\":\"amd\"", "\"vendor\":\"intel\"");
    assert_ne!(applied, ineffective);

    let plan = host.plan("s-template");
    host.provider.prepare(&plan).expect("prepare");
    let disk = host.session_disk("s-template");
    let before = digest(&std::fs::read(&disk).expect("read the new disk"));
    let mut command = host.command(&plan, "echo ran");
    std::fs::write(&record, ineffective).expect("replace the template");

    let output = command
        .stdin(Stdio::null())
        .output()
        .expect("run the supervisor");
    let error = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{error}");
    assert!(
        error.contains("sandbox not applied") && error.contains("SVM"),
        "{error}"
    );
    assert!(output.stdout.is_empty(), "the program did not run");
    let after = digest(&std::fs::read(&disk).expect("read the disk"));
    assert_eq!(before, after, "the session disk was written");
    // Held until here, so the files of the host live as long as the machine.
    drop(host.directory);
}

#[test]
fn a_guest_reaches_a_public_server_by_name_and_nothing_private() {
    if std::env::var_os(GUEST).is_none() {
        // `Host::set_up` reports what is missing, or fails a required run.
        let _ = Host::set_up();
        return;
    }
    run_inside(module_path!(), "network_child", &[]);
}

/// Answers the address of `pohunek.test` and "no such name" for the rest.
const NAME_SERVER: &str = "import socket, struct, sys
server = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
server.bind((sys.argv[1], 53))
label = sys.argv[2].encode()
wanted = bytes([len(label)]) + label + b'\\x04test\\x00'
print('listening', flush=True)
while True:
    query, sender = server.recvfrom(512)
    end = query.index(0, 12) + 5
    name, kind = query[12:end - 4], query[end - 4:end - 2]
    known = name.lower() == wanted
    answer = known and kind == b'\\x00\\x01'
    flags = b'\\x81\\x80' if known else b'\\x81\\x83'
    reply = query[:2] + flags + query[4:6] + struct.pack('>HHH', int(answer), 0, 0) + query[12:end]
    if answer:
        reply += b'\\xc0\\x0c' + struct.pack('>HHIH', 1, 1, 60, 4) + bytes([45, 0, 0, 9])
    server.sendto(reply, sender)
";
/// A name server in `peer` at `address` that knows `<label>.test`.
fn name_server(peer: &Peer, address: &str, label: &str) -> Child {
    let mut names = peer
        .command("python3")
        .args(["-I", "-c", NAME_SERVER, address, label])
        .stdout(Stdio::piped())
        .spawn()
        .expect("start the name server");
    let mut listening = String::new();
    BufReader::new(names.stdout.take().expect("piped output"))
        .read_line(&mut listening)
        .expect("the name server listens");
    names
}

/// How long the peer's web server may take to listen.
const SERVER_DEADLINE: Duration = Duration::from_secs(10);

#[test]
#[ignore = "runs inside namespaces made by the scenario above"]
fn network_child() {
    let Some(host) = Host::set_up() else {
        return;
    };
    // The "internet" is another namespace at the end of a virtual cable: a
    // gateway with a public server behind it, and a private address.
    ip("link set lo up");
    let peer = Peer::new();
    ip(&format!(
        "link add wan0 type veth peer name peer0 netns {}",
        peer.pid()
    ));
    ip("addr add 10.99.0.2/24 dev wan0");
    ip("link set wan0 up");
    ip("route add default via 10.99.0.1 dev wan0");
    for arguments in [
        "link set lo up",
        "addr add 10.99.0.1/24 dev peer0",
        "addr add 45.0.0.9/32 dev lo",
        "addr add 45.0.0.10/32 dev lo",
        "addr add 10.0.0.1/32 dev lo",
        "link set peer0 up",
    ] {
        let status = peer
            .command("ip")
            .args(arguments.split_whitespace())
            .status()
            .expect("run ip in the peer");
        assert!(status.success(), "{arguments}");
    }
    let served = host.directory.path().join("www");
    std::fs::create_dir(&served).expect("create the served directory");
    std::fs::write(served.join("file"), "served-through-egress\n").expect("write");
    let web = peer
        .command("python3")
        .args(["-I", "-m", "http.server", "80", "--directory"])
        .arg(&served)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the server");
    let deadline = Instant::now() + SERVER_DEADLINE;
    while TcpStream::connect("10.0.0.1:80").is_err() && TcpStream::connect("45.0.0.9:80").is_err() {
        assert!(Instant::now() < deadline, "the server does not listen");
        std::thread::yield_now();
    }
    // The names exist only here: the resolver file of these namespaces names a
    // server behind the gateway. The file is one of the namespaces' own, which
    // is later replaced as a network change replaces it.
    let mut first = name_server(&peer, "45.0.0.9", "pohunek");
    let second = name_server(&peer, "45.0.0.10", "second");
    let mounted = Command::new("mount")
        .args(["-t", "tmpfs", "tmpfs", "/etc"])
        .status()
        .expect("run mount");
    assert!(mounted.success(), "an /etc of these namespaces");
    std::fs::write("/etc/resolv.conf", "nameserver 45.0.0.9\n").expect("write the resolver file");

    let plan = Plan {
        network: Some(Policy {
            ports: vec![80],
            names: None,
        }),
        vsock: vec![VsockPort::Control, VsockPort::Terminal, VsockPort::Net],
        ..host.plan("s-network")
    };
    let script = "curl -sS -m 20 http://pohunek.test/file; \
        curl -sS -m 20 http://45.0.0.9/file; \
        curl -sS -m 20 http://10.0.0.1/file || echo private-refused; \
        curl -sS -m 20 http://no-such.invalid/ || echo name-unknown; \
        echo moved; read line; tries=0; \
        until curl -sS -m 5 http://second.test/file; do \
        tries=$((tries + 1)); [ $tries -ge 8 ] && break; sleep 0.25; done";
    let mut session = host.start(&plan, script, 24, 200);
    session.expect("moved");
    // The first server is gone, and the file that names the second takes the
    // old one's place by a rename.
    first.kill().expect("stop the first name server");
    std::fs::write("/etc/resolv.new", "nameserver 45.0.0.10\n").expect("write the new file");
    std::fs::rename("/etc/resolv.new", "/etc/resolv.conf").expect("replace the resolver file");
    session.terminal.write_all(b"\r").expect("type");
    let (code, output) = session.exit_code();
    for mut process in [web, first, second] {
        process.kill().expect("stop a server");
        process.wait().expect("reap a server");
    }

    assert_eq!(code, Some(0), "{output}");
    // By name, by the literal address, and by a name only the new server knows.
    assert_eq!(
        output.matches("served-through-egress").count(),
        3,
        "{output}"
    );
    assert!(output.contains("private-refused"), "{output}");
    assert!(
        output.contains("name-unknown") && output.contains("Could not resolve host"),
        "{output}"
    );
}

/// Every process below `root`, each with its start time, which tells it apart
/// from a later process with the same number.
fn descendants(root: u32) -> Vec<(u32, String)> {
    let stat = |pid: u32| {
        let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let fields: Vec<&str> = text.rsplit_once(") ")?.1.split(' ').collect();
        Some((fields[1].parse::<u32>().ok()?, fields[19].to_owned()))
    };
    let all: Vec<(u32, u32, String)> = std::fs::read_dir("/proc")
        .expect("list processes")
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .filter_map(|pid| stat(pid).map(|(parent, started)| (pid, parent, started)))
        .collect();
    let mut found: Vec<(u32, String)> = Vec::new();
    let mut parents = vec![root];
    while let Some(parent) = parents.pop() {
        for (pid, of, started) in &all {
            if *of == parent {
                parents.push(*pid);
                found.push((*pid, started.clone()));
            }
        }
    }
    found
}

/// Whether the process that had this number and start time still runs.
fn runs(pid: u32, started: &str) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|text| {
        text.rsplit_once(") ").is_some_and(|(_, rest)| {
            let fields: Vec<&str> = rest.split(' ').collect();
            fields[19] == started && fields[0] != "Z" && fields[0] != "X"
        })
    })
}

/// How long the processes of an instance have to be gone.
const GONE_DEADLINE: Duration = Duration::from_secs(30);

fn wait_until_gone(processes: &[(u32, String)]) {
    let deadline = Instant::now() + GONE_DEADLINE;
    while let Some((pid, _)) = processes.iter().find(|(pid, started)| runs(*pid, started)) {
        assert!(Instant::now() < deadline, "process {pid} is left");
        std::thread::yield_now();
    }
}

/// A running session with a network, and the processes it is made of.
fn running(host: &Host, instance: &str) -> (Plan, Supervisor, Vec<(u32, String)>) {
    let plan = Plan {
        network: Some(Policy::default()),
        vsock: vec![VsockPort::Control, VsockPort::Terminal, VsockPort::Net],
        ..host.plan(instance)
    };
    let mut session = host.start(&plan, "echo up; sleep 600", 24, 80);
    session.expect("up");
    let processes = descendants(session.child.id());
    (plan, session, processes)
}

/// The process of `processes` whose command line has `argument`.
fn named(processes: &[(u32, String)], argument: &str) -> u32 {
    processes
        .iter()
        .find(|(pid, _)| {
            std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|line| {
                let mut parts = line.split(|&byte| byte == 0);
                let program = parts.next().unwrap_or_default();
                // The jailed process itself, not the bubblewrap around it.
                !program.ends_with(b"bwrap") && parts.any(|part| part == argument.as_bytes())
            })
        })
        .unwrap_or_else(|| panic!("no process with {argument}"))
        .0
}

fn kill_now(pid: u32) {
    let pid = i32::try_from(pid).expect("process id");
    kill(Pid::from_raw(pid), Signal::SIGKILL).expect("kill");
}

#[test]
fn nothing_is_left_after_any_part_of_a_session_dies() {
    let Some(host) = Host::set_up() else {
        return;
    };

    // The supervisor.
    let (plan, session, processes) = running(&host, "s-kill-supervisor");
    assert!(
        processes.len() >= 3,
        "monitor, relay and egress: {processes:?}"
    );
    session.signal(Signal::SIGKILL);
    wait_until_gone(&processes);
    assert_eq!(
        host.provider.reap(&plan.instance).expect("reap"),
        ReapOutcome::Gone
    );

    // The monitor, the relay and the egress. The supervisor ends the rest.
    for (instance, part) in [("s-kill-monitor", "--no-api"), ("s-kill-relay", "relay")] {
        let (_, mut session, processes) = running(&host, instance);
        kill_now(named(&processes, part));
        let (code, output) = session.exit_code();
        assert_eq!(code, Some(1), "{part}: {output}");
        wait_until_gone(&processes);
    }
    let (plan, session, processes) = running(&host, "s-kill-egress");
    kill_now(named(&processes, "egress"));
    // The session goes on without its network and still stops cleanly.
    assert_eq!(
        host.provider
            .stop(&plan.instance, Duration::from_secs(10))
            .expect("stop"),
        StopOutcome::Stopped
    );
    wait_until_gone(&processes);
    drop(session);

    // The worker: its end closes the terminal, which hangs up the supervisor.
    let (_, mut session, processes) = running(&host, "s-hang-up");
    session.signal(Signal::SIGHUP);
    let (_, output) = session.exit_code();
    wait_until_gone(&processes);
    drop(output);
}

#[test]
fn an_instance_runs_once_and_is_stopped_or_reaped_from_outside() {
    let Some(host) = Host::set_up() else {
        return;
    };
    let (plan, mut session, processes) = running(&host, "s-once");
    // The record that is waited for names the monitor itself.
    let record = host
        .provider
        .state_directory
        .join("instances")
        .join("s-once")
        .join("monitor.json");
    let recorded: serde_json::Value =
        serde_json::from_slice(&std::fs::read(record).expect("monitor record")).expect("JSON");
    assert!(
        recorded["processes"]
            .as_array()
            .expect("a list")
            .iter()
            .any(
                |process| std::fs::read_to_string(format!("/proc/{}/comm", process["pid"]))
                    .is_ok_and(|name| name == "firecracker\n")
            ),
        "{recorded}"
    );

    let second = host
        .command(&plan, "echo ran")
        .stdin(Stdio::null())
        .output()
        .expect("run a second supervisor");
    let error = String::from_utf8_lossy(&second.stderr);
    assert_eq!(second.status.code(), Some(1), "{error}");
    assert!(error.contains("already runs"), "{error}");
    assert!(second.stdout.is_empty(), "no second program ran");

    assert_eq!(
        host.provider
            .stop(&plan.instance, Duration::from_secs(20))
            .expect("stop"),
        StopOutcome::Stopped
    );
    // The program's own end: `sleep` was asked to terminate.
    let (code, output) = session.exit_code();
    assert_eq!(code, Some(143), "{output}");
    wait_until_gone(&processes);
    // Stopping what does not run succeeds.
    assert_eq!(
        host.provider
            .stop(&plan.instance, Duration::from_secs(1))
            .expect("stop again"),
        StopOutcome::Stopped
    );

    let (plan, session, processes) = running(&host, "s-reaped");
    assert_eq!(
        host.provider.reap(&plan.instance).expect("reap"),
        ReapOutcome::Gone
    );
    wait_until_gone(&processes);
    drop(session);
    let never = InstanceId::new("s-never").expect("instance id");
    assert_eq!(
        host.provider.reap(&never).expect("reap the unknown"),
        ReapOutcome::Gone
    );
    what_cannot_be_ended_is_uncertain(&host);
}

/// A lock that names a process which is not the supervisor, and a recorded
/// monitor that does not end: nothing is signalled, the answer is uncertain,
/// and no second machine starts.
fn what_cannot_be_ended_is_uncertain(host: &Host) {
    let plan = host.plan("s-uncertain");
    host.provider.prepare(&plan).expect("prepare");
    let directory = host
        .provider
        .state_directory
        .join("instances")
        .join("s-uncertain");
    let mut other = Command::new("sleep")
        .arg("600")
        .spawn()
        .expect("start an unrelated process");

    // As a jail that outlives its supervisor holds it, with the supervisor's
    // number now another process's.
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(directory.join("lock"))
        .expect("open the lock");
    flock(&lock, FlockOperation::NonBlockingLockExclusive).expect("hold the lock");
    (&lock)
        .write_all(format!("{} 1", other.id()).as_bytes())
        .expect("name a process");
    let outcome = host
        .provider
        .stop(&plan.instance, Duration::from_secs(1))
        .expect("stop");
    assert!(
        matches!(outcome, StopOutcome::Uncertain { .. }),
        "{outcome:?}"
    );
    assert!(
        other.try_wait().expect("look at the process").is_none(),
        "a process that is not the supervisor was signalled"
    );
    drop(lock);

    // The lock is free, but a process recorded for the machine still runs.
    let status = std::fs::read_to_string(format!("/proc/{}/stat", other.id())).expect("status");
    let start = status
        .rsplit_once(')')
        .and_then(|(_, fields)| fields.split_whitespace().nth(19))
        .expect("start time");
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").expect("boot id");
    let record = |boot: &str| {
        std::fs::write(
            directory.join("monitor.json"),
            format!(
                "{{\"boot\":\"{boot}\",\"processes\":[{{\"pid\":{},\"start\":{start}}}]}}",
                other.id()
            ),
        )
        .expect("record the process");
    };
    // The same number and start time of another boot name another process.
    record("an-earlier-boot");
    assert_eq!(
        host.provider.reap(&plan.instance).expect("reap"),
        ReapOutcome::Gone
    );
    host.provider.prepare(&plan).expect("prepare again");
    record(boot.trim());
    let outcome = host.provider.reap(&plan.instance).expect("reap");
    assert!(
        matches!(outcome, ReapOutcome::Uncertain { .. }),
        "{outcome:?}"
    );
    let second = host
        .command(&plan, "echo ran")
        .stdin(Stdio::null())
        .output()
        .expect("run a supervisor");
    let error = String::from_utf8_lossy(&second.stderr);
    assert!(error.contains("has not ended"), "{error}");
    assert!(second.stdout.is_empty(), "no second machine ran");

    other.kill().expect("end the process");
    other.wait().expect("collect it");
    assert_eq!(
        host.provider.reap(&plan.instance).expect("reap"),
        ReapOutcome::Gone
    );
    let mut left: Vec<_> = std::fs::read_dir(&directory)
        .expect("the directory of the session disk")
        .map(|entry| directory.join(entry.expect("an entry").file_name()))
        .collect();
    left.sort();
    assert_eq!(
        left,
        [
            directory.join("instance.json"),
            directory.join("lock"),
            plan.session_disk
        ],
        "the disk, its lock and the record it runs again from stay"
    );
}

/// A host without KVM or without bubblewrap is told apart before anything is
/// installed or started, each with the one step that helps. The views are made
/// by bubblewrap itself, so nothing of the real host changes.
#[test]
fn a_host_without_kvm_or_bubblewrap_says_which() {
    let Some((_directory, provider)) = Host::unprepared(None) else {
        return;
    };
    let request = Request {
        state_directory: provider.state_directory.clone(),
        images: provider.images.clone(),
        action: Action::Preflight { needed_bytes: 1 },
    };
    let input = serde_json::to_vec(&request).expect("encode the request");
    let ask = |view: &[&str]| -> (String, String) {
        let mut child = Command::new("/usr/bin/bwrap")
            .args(["--ro-bind", "/", "/", "--proc", "/proc"])
            .args(view)
            .arg("--")
            .arg(&provider.supervisor)
            .arg("host")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start the host command in the view");
        child
            .stdin
            .take()
            .expect("its input")
            .write_all(&input)
            .expect("send the request");
        let output = child.wait_with_output().expect("the host command ends");
        assert!(output.status.success(), "{}", output.status);
        match serde_json::from_slice(&output.stdout).expect("decode the reply") {
            Reply::Unavailable { what, remedy } => (what, remedy),
            other => panic!("{other:?}"),
        }
    };

    // A `/dev` of its own has no KVM.
    let (what, remedy) = ask(&["--dev", "/dev"]);
    assert!(what.contains("/dev/kvm cannot be opened"), "{what}");
    assert!(remedy.contains("join the group of /dev/kvm"), "{remedy}");

    // Empty program folders have no bubblewrap.
    let (what, remedy) = ask(&["--dev-bind", "/dev", "/dev", "--tmpfs", "/usr/bin"]);
    assert_eq!(what, "bubblewrap is not installed", "{remedy}");
    assert_eq!(remedy, "Install bubblewrap");
}

/// What the daemon asks `pohunek-sandbox host`, from a host without files to a
/// reaped instance.
#[test]
fn the_host_command_checks_sets_up_prepares_and_reaps() {
    let Some((directory, provider)) = Host::unprepared(None) else {
        return;
    };
    let ask = |images: &Images, action: Action| -> Reply {
        let request = Request {
            state_directory: provider.state_directory.clone(),
            images: images.clone(),
            action,
        };
        let mut child = Command::new(&provider.supervisor)
            .arg("host")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start the host command");
        let input = serde_json::to_vec(&request).expect("encode the request");
        child
            .stdin
            .take()
            .expect("its input")
            .write_all(&input)
            .expect("send the request");
        let output = child.wait_with_output().expect("the host command ends");
        assert!(output.status.success(), "{}", output.status);
        serde_json::from_slice(&output.stdout).expect("decode the reply")
    };
    let images = &provider.images;
    let unavailable = |reply: Reply, expected: &str| {
        let Reply::Unavailable { what, .. } = &reply else {
            panic!("{reply:?}");
        };
        assert!(what.contains(expected), "{what}");
    };

    let preflight = |needed_bytes| ask(images, Action::Preflight { needed_bytes });
    assert_eq!(preflight(1), Reply::Done);
    unavailable(preflight(u64::MAX), "MiB free");
    unavailable(ask(images, Action::Probe), "not set up");
    assert_eq!(ask(images, Action::Setup), Reply::Done);
    let ready = ask(images, Action::Probe);
    assert!(matches!(ready, Reply::Ready { .. }), "{ready:?}");

    let host = Host {
        directory,
        provider: provider.clone(),
    };
    let plan = host.plan("s-01HOSTCOMMAND");
    let prepare = |images: &Images, plan: &Plan| {
        let plan = Box::new(plan.clone());
        ask(images, Action::Prepare { plan })
    };
    let prepared = prepare(images, &plan);
    assert!(
        matches!(&prepared, Reply::Prepared { arguments } if arguments.first().is_some_and(|first| first == "run")),
        "{prepared:?}"
    );
    assert!(plan.session_disk.is_file(), "the session disk is created");

    // A newer guest helper, as an upgrade of the programs installs one.
    let mut newer = images.clone();
    let mut ramdisk = std::fs::read(&images.initrd.path).expect("read the initrd");
    ramdisk.extend_from_slice(&[0; 4]);
    let path = host.directory.path().join("initrd-newer");
    std::fs::write(&path, ramdisk).expect("write the newer initrd");
    newer.initrd = artifact(path);
    unavailable(ask(&newer, Action::Probe), "changed since the setup");
    assert_eq!(ask(&newer, Action::Setup), Reply::Done);
    let moved = Plan {
        initrd: newer.initrd.clone(),
        ..plan.clone()
    };
    let again = prepare(&newer, &moved);
    assert!(matches!(again, Reply::Prepared { .. }), "{again:?}");
    let resized = Plan { cpus: 2, ..moved };
    let refused = prepare(&newer, &resized);
    assert!(
        matches!(&refused, Reply::Failed { message } if message.contains("another plan")),
        "{refused:?}"
    );

    stopped_instance_runs_again_and_goes(|action| ask(&newer, action), &plan);
}

/// A stopped instance is reaped, runs again on its disk without ever taking a
/// blank one, and goes with it when removed.
fn stopped_instance_runs_again_and_goes(ask: impl Fn(Action) -> Reply, plan: &Plan) {
    let instance = || plan.instance.clone();
    let resume = || {
        ask(Action::Resume {
            instance: instance(),
            login: None,
        })
    };
    let missing = |reply: Reply, expected: &str| {
        let Reply::Unavailable { what, .. } = &reply else {
            panic!("{reply:?}");
        };
        assert!(what.contains(expected), "{what}");
    };
    let reaped = ask(Action::Reap {
        instance: instance(),
    });
    assert_eq!(reaped, Reply::Gone);
    assert!(plan.session_disk.is_file(), "the session disk stays");

    let resumed = resume();
    assert!(matches!(resumed, Reply::Prepared { .. }), "{resumed:?}");
    let disk = std::fs::read(&plan.session_disk).expect("read the session disk");
    std::fs::remove_file(&plan.session_disk).expect("lose the session disk");
    missing(resume(), "session disk is missing");
    assert!(!plan.session_disk.exists(), "no blank disk takes its place");
    std::fs::write(&plan.session_disk, disk).expect("restore the session disk");

    let removed = ask(Action::Remove {
        instance: instance(),
    });
    assert_eq!(removed, Reply::Gone);
    assert!(!plan.session_disk.exists(), "the session disk goes");
    missing(resume(), "nothing of the session's sandbox is left");
}

/// Run on its own by the CI job of an `AppArmor` host, before the profile the
/// remedy names is loaded.
#[test]
#[ignore = "needs a host that AppArmor keeps from making user namespaces, and no profile for bubblewrap"]
fn a_host_that_apparmor_restricts_is_missing_with_the_step_that_fixes_it() {
    let restriction =
        std::fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns")
            .expect("this host has the AppArmor restriction switch");
    assert_eq!(restriction.trim(), "1", "the restriction is off here");
    let (_directory, provider) = Host::unprepared(None).expect("the host files are named");
    let state = provider.probe();
    let Readiness::Missing { what, remedy } = &state else {
        panic!("the provider must not be ready: {state:?}");
    };
    println!("what: {what}\nremedy: {remedy}");
    assert!(
        what.contains("apparmor_restrict_unprivileged_userns=1"),
        "{what}"
    );
    assert!(
        remedy.contains(include_str!("../apparmor/bwrap"))
            && remedy.contains("apparmor_parser -r /etc/apparmor.d/bwrap"),
        "{remedy}"
    );
}
