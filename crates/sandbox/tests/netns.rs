//! A private user, network and mount namespace for scenarios that need routes
//! of their own. Nothing of the computer's network is touched.

use std::io::{BufRead as _, BufReader};
use std::process::{Child, ChildStdin, Command, Stdio};

/// Turns a skipped scenario into a failure.
pub(crate) const REQUIRE: &str = "POHUNEK_SANDBOX_E2E";

/// Runs the ignored test `child` of this binary as root of its own user,
/// network and mount namespaces, and requires it to pass.
///
/// A host that cannot make them skips and says so.
pub(crate) fn run_inside(module_path: &str, child: &str, env: &[(&str, &str)]) {
    let namespaces = ["--user", "--map-root-user", "--net", "--mount"];
    let possible = Command::new("unshare")
        .args(namespaces)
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
    let output = Command::new("unshare")
        .args(namespaces)
        // Ends everything the child started when it ends.
        .args(["--pid", "--fork", "--kill-child", "--mount-proc"])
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
