//! A private user, network and mount namespace for scenarios that need routes
//! of their own. Nothing of the computer's network is touched.
//!
//! Bubblewrap makes the namespaces and a new root, so every parent directory
//! in it is the scenario's user's. A plain user namespace shows the host's root
//! directories as another user's, and a jail that binds by path refuses them.

use std::io::{BufRead as _, BufReader};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};

/// Turns a skipped scenario into a failure.
pub(crate) const REQUIRE: &str = "POHUNEK_SANDBOX_E2E";

/// Links or directories of the root that the system's programs are found by.
const SYSTEM_ROOTS: [&str; 4] = ["/bin", "/sbin", "/lib", "/lib64"];

/// Bubblewrap that runs a program as root of its own namespaces, in a root of
/// its own that holds the system, the built binaries, the host files a
/// scenario names and an empty temporary directory.
fn namespaces() -> Command {
    let mut command = Command::new("bwrap");
    command.args([
        "--unshare-user",
        "--uid",
        "0",
        "--gid",
        "0",
        "--unshare-net",
        "--unshare-pid",
        "--cap-add",
        "ALL",
        "--die-with-parent",
        "--proc",
        "/proc",
        "--dev-bind",
        "/dev",
        "/dev",
        "--ro-bind",
        "/usr",
        "/usr",
        "--ro-bind",
        "/etc",
        "/etc",
        "--tmpfs",
        // hermetic-allowed: #2929 an empty directory of the new root, not the host's
        "/tmp",
    ]);
    for name in SYSTEM_ROOTS {
        if let Ok(target) = std::fs::read_link(name) {
            command.arg("--symlink").arg(target).arg(name);
        } else if Path::new(name).is_dir() {
            command.args(["--ro-bind", name, name]);
        }
    }
    let temporary = pohunek_test_support::temp_root();
    // hermetic-allowed: #2929 compares with the directory of the new root above
    if temporary != Path::new("/tmp") {
        command.arg("--tmpfs").arg(temporary);
    }
    // The directory of the built binaries, above the one of the test binaries.
    let test = std::env::current_exe().expect("test executable");
    let mut shown: Vec<_> = test
        .ancestors()
        .nth(2)
        .map(Path::to_path_buf)
        .into_iter()
        .collect();
    // Often a link into a directory of its own, and bound over by a scenario.
    shown.extend(std::fs::canonicalize("/etc/resolv.conf").ok());
    let named = [
        std::env::var_os("POHUNEK_SANDBOX_FIRECRACKER"),
        std::env::var_os("POHUNEK_SANDBOX_CPU_HELPER"),
        std::env::var_os("POHUNEK_SANDBOX_KERNEL"),
        std::env::var_os("POHUNEK_SANDBOX_ROOTFS"),
        std::env::var_os("POHUNEK_SANDBOX_GUEST"),
        std::env::var_os("POHUNEK_SANDBOX_SUPERVISOR"),
    ];
    for file in named.into_iter().flatten() {
        shown.extend(Path::new(&file).parent().map(Path::to_path_buf));
    }
    for path in shown {
        command.arg("--ro-bind").arg(&path).arg(&path);
    }
    command
}

/// Runs the ignored test `child` of this binary as root of its own user,
/// network and mount namespaces, and requires it to pass.
///
/// A host that cannot make them skips and says so.
pub(crate) fn run_inside(module_path: &str, child: &str, env: &[(&str, &str)]) {
    let possible = namespaces()
        .args(["ip", "link", "set", "lo", "up"])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !possible {
        assert!(
            std::env::var_os(REQUIRE).is_none(),
            "this host must run the network scenarios, but cannot make namespaces"
        );
        eprintln!("SKIPPED, this host cannot make a private network namespace");
        return;
    }
    let output = namespaces()
        .arg(std::env::current_exe().expect("test executable"))
        .args(pohunek_test_support::exact_test_filter(module_path, child))
        .args(["--ignored", "--nocapture", "--test-threads", "1"])
        .envs(env.iter().copied())
        .output()
        .expect("run the scenario in its namespaces");
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Runs `ip` with the words of `arguments`.
pub(crate) fn ip(arguments: &str) {
    let status = Command::new("ip")
        .args(arguments.split_whitespace())
        .status()
        .expect("run ip");
    assert!(status.success(), "ip {arguments}");
}

/// Another network namespace, which ends when this value is dropped.
pub(crate) struct Peer {
    holder: Child,
    _input: ChildStdin,
}

impl Peer {
    pub(crate) fn new() -> Self {
        let mut holder = Command::new("unshare")
            .args(["--net", "sh", "-c", "echo up; exec cat"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("make a peer namespace");
        let mut line = String::new();
        BufReader::new(holder.stdout.take().expect("piped output"))
            .read_line(&mut line)
            .expect("the namespace is up");
        let input = holder.stdin.take().expect("piped input");
        Self {
            holder,
            _input: input,
        }
    }

    pub(crate) fn pid(&self) -> u32 {
        self.holder.id()
    }

    /// A command that runs inside the namespace.
    pub(crate) fn command(&self, program: &str) -> Command {
        let mut command = Command::new("nsenter");
        command
            .args(["-t", &self.pid().to_string(), "-n", "--"])
            .arg(program);
        command
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.holder.kill();
        let _ = self.holder.wait();
    }
}
