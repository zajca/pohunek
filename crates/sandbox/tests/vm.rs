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
//! - `POHUNEK_SANDBOX_GUEST`: the statically linked `pohunek-sandbox-guest`.

use std::fs::File;
use std::io::{Read as _, Write as _};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use pohunek_sandbox::control::Program;
use pohunek_sandbox::firecracker::{run, Firecracker, Images};
use pohunek_sandbox::{
    initrd, Artifact, InstanceId, Plan, Readiness, SandboxError, Vendor, VsockPort,
};
use rustix::pty::{grantpt, openpt, ptsname, unlockpt, OpenptFlags};
use rustix::termios::{tcsetwinsize, Winsize};
use tempfile::TempDir;

use crate::files::digest;

const MONITOR: &str = "POHUNEK_SANDBOX_FIRECRACKER";
const HELPER: &str = "POHUNEK_SANDBOX_CPU_HELPER";
const KERNEL: &str = "POHUNEK_SANDBOX_KERNEL";
const ROOTFS: &str = "POHUNEK_SANDBOX_ROOTFS";
const GUEST: &str = "POHUNEK_SANDBOX_GUEST";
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
        let (Some(monitor), Some(helper), Some(kernel), Some(rootfs), Some(guest)) = (
            std::env::var_os(MONITOR),
            std::env::var_os(HELPER),
            std::env::var_os(KERNEL),
            std::env::var_os(ROOTFS),
            std::env::var_os(GUEST),
        ) else {
            assert!(
                std::env::var_os(REQUIRE).is_none(),
                "this host must run the machine scenarios, but its files are not named"
            );
            eprintln!("SKIPPED, needs KVM and {MONITOR}, {HELPER}, {KERNEL}, {ROOTFS}, {GUEST}");
            return None;
        };
        let directory = pohunek_test_support::tempdir().expect("fixture directory");
        let initrd_path = directory.path().join("initrd");
        let guest = std::fs::read(PathBuf::from(guest)).expect("read the guest helper");
        let content = ramdisk.map_or_else(|| initrd::archive(&guest), <[u8]>::to_vec);
        std::fs::write(&initrd_path, content).expect("write the initrd");
        let provider = Firecracker {
            state_directory: directory.path().join("state"),
            supervisor: pohunek_test_support::bin_exe("pohunek-sandbox"),
            images: Images {
                monitor: artifact(monitor.into()),
                template_helper: artifact(helper.into()),
                kernel: artifact(kernel.into()),
                initrd: artifact(initrd_path),
                root_disk: artifact(rootfs.into()),
            },
        };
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
            vsock: vec![VsockPort::Control, VsockPort::Terminal],
            cpus: 1,
            memory_mib: 512,
        }
    }

    /// The supervisor command that runs the shell `script` in the instance.
    fn command(&self, plan: &Plan, script: &str) -> Command {
        self.provider.prepare(plan).expect("prepare");
        let launch = self.provider.launch(&plan.instance).expect("launch");
        let mut command = Command::new(launch.program);
        command
            .args(launch.args)
            .args(["--cwd", "/", "--", "/bin/sh", "-c", script])
            .env_clear()
            .env("PATH", "/usr/bin:/bin");
        command
    }

    /// Starts the supervisor of `plan` on a new terminal of the given size.
    fn start(&self, plan: &Plan, script: &str, rows: u16, cols: u16) -> Supervisor {
        let mut command = self.command(plan, script);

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
        Supervisor {
            child,
            terminal,
            seen: String::new(),
        }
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
        "stty size; echo kept > /kept; echo ready; read line; echo \"got:$line\"; \
         while [ \"$(stty size)\" != '40 120' ]; do sleep 0.05; done; echo resized; exit 7",
        30,
        100,
    );
    session.expect("30 100");
    session.expect("ready");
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
    let ended =
        run(&host.provider.state_directory, &plan.instance, program).expect_err("no report");
    // A panicking guest reboots, which ends the monitor with success; a monitor
    // that refuses its configuration ends with a failure.
    assert!(
        matches!(&ended, SandboxError::NotApplied { reason } if reason.contains("before its report: exit status: 0")),
        "{ended}"
    );
}

#[test]
fn a_launch_without_an_effective_cpu_template_ends_before_the_session_disk_is_mounted() {
    // Intel's template leaves SVM visible on AMD, which makes it a template
    // that does nothing there.
    if Vendor::of_this_processor() != Some(Vendor::Amd) {
        eprintln!("SKIPPED, needs an AMD processor to run with another vendor's template");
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
