//! Process-level scenarios of `pohunekd` with `NetBird` and Tailscale together.
//!
//! A real daemon runs with the bootstrap environment of a service job and fake
//! `netbird` and `tailscale` binaries in one `PATH` directory. A `bind()`
//! interposer records the address each listener asks the OS to bind and moves
//! the socket to loopback, so a scenario learns what the daemon bound without
//! an overlay interface.

#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

use pohunek_platform::supervisor::BOOTSTRAP_ENV_ALLOWLIST;
use pohunek_test_support::env::TestEnv;
use pohunek_test_support::wait::poll_until;
use pohunek_test_support::{bin_exe, bind_redirect, worker_binary};
use serde_json::Value;

#[path = "support/netbird_status.rs"]
mod netbird_status;
#[path = "support/tailscale_status.rs"]
mod tailscale_status;

use netbird_status::{FakeNetbird, NbStatus};
use tailscale_status::{FakeTailscale, Status};

/// The port `overlays.toml` configures. Each listener's bind is moved to an
/// ephemeral loopback port, so the number never occupies a real socket.
const PORT: u16 = 9742;

/// This machine's `NetBird` address in the fixtures.
const NETBIRD_ADDRESS: &str = "100.92.0.7";

/// This machine's Tailscale address in the fixtures.
const TAILSCALE_ADDRESS: &str = "100.64.0.7";

/// A daemon process, killed and reaped on drop.
struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// One hermetic daemon environment with `providers = ["netbird", "tailscale"]`.
struct Host {
    env: TestEnv,
    tailscale: FakeTailscale,
    netbird: FakeNetbird,
    bind_library: PathBuf,
    bind_capture: PathBuf,
    log: PathBuf,
}

impl Host {
    fn new() -> Self {
        let env = TestEnv::new().expect("create the hermetic test environment");
        let tailscale = FakeTailscale::new(env.root());
        fs::create_dir_all(tailscale.bin_dir()).expect("create the bin directory");
        let netbird = FakeNetbird::new(env.root(), tailscale.bin_dir());
        let dir = env.config_home().join("pohunek");
        fs::create_dir_all(&dir).expect("create the config directory");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
            .expect("make the config directory private");
        let file = dir.join("overlays.toml");
        fs::write(
            &file,
            format!("providers = [\"netbird\", \"tailscale\"]\nport = {PORT}\n"),
        )
        .expect("write overlays.toml");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600))
            .expect("make overlays.toml private");
        let (bind_library, bind_capture) = bind_redirect::build(env.root());
        let log = env.root().join("daemon.out");
        Self {
            env,
            tailscale,
            netbird,
            bind_library,
            bind_capture,
            log,
        }
    }

    /// Starts the daemon with the environment of the service job: the
    /// bootstrap allowlist and the executable search path, nothing else.
    fn start(&self) -> Daemon {
        let mut daemon = Command::new(bin_exe("pohunek").with_file_name("pohunekd"));
        daemon.env_clear();
        for key in BOOTSTRAP_ENV_ALLOWLIST {
            if let Some(value) = self.env.environment().get(std::ffi::OsStr::new(key)) {
                daemon.env(key, value);
            }
        }
        let log = fs::File::create(&self.log).expect("create the daemon log");
        let child = daemon
            .env("PATH", self.tailscale.bin_dir())
            .env("LD_PRELOAD", &self.bind_library)
            .env(bind_redirect::CAPTURE_ENV, &self.bind_capture)
            .env("SHELL", "/bin/sh")
            .env("POHUNEK_WORKER_LAUNCHER", "subprocess")
            .env("POHUNEK_WORKER_BIN", worker_binary())
            .stdin(Stdio::null())
            .stdout(log.try_clone().expect("duplicate the log handle"))
            .stderr(log)
            .spawn()
            .expect("spawn pohunekd");
        Daemon(child)
    }

    /// The bind lines captured so far, one `<ip>:<port> -> 127.0.0.1:<port>`
    /// per bind.
    fn binds(&self) -> Vec<String> {
        fs::read_to_string(&self.bind_capture)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// Waits until the capture holds `count` binds.
    fn wait_for_binds(&self, count: usize) -> Vec<String> {
        poll_until(&format!("the daemon to bind {count} time(s)"), || {
            Some(self.binds()).filter(|binds| binds.len() >= count)
        })
    }

    /// The doctor checks once the daemon answers `daemon.doctor` with the
    /// listener check of `overlay`.
    fn doctor_with_listener(&self, overlay: &str) -> Vec<Value> {
        let name = format!("overlay_{overlay}_listener");
        poll_until("the daemon to report its listener check", || {
            let output = self
                .env
                .command(bin_exe("pohunek"))
                .env("PATH", self.tailscale.bin_dir())
                .args(["doctor", "--json"])
                .output()
                .expect("run doctor");
            let document: Value = serde_json::from_slice(&output.stdout).ok()?;
            let checks = document["ok"]["checks"].as_array()?.clone();
            checks
                .iter()
                .any(|check| check["name"] == name.as_str())
                .then_some(checks)
        })
    }

    fn log_text(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// Waits until the daemon log carries `fragment`.
    fn wait_for_log(&self, fragment: &str) {
        poll_until(&format!("the daemon log to carry {fragment:?}"), || {
            self.log_text().contains(fragment).then_some(())
        });
    }
}

/// The local port a captured bind line was redirected to.
fn redirected_port(line: &str, original: &str) -> u16 {
    line.strip_prefix(&format!("{original} -> 127.0.0.1:"))
        .unwrap_or_else(|| panic!("{line:?} binds {original}"))
        .parse()
        .expect("the redirected loopback port")
}

fn netbird_status() -> NbStatus {
    NbStatus::new(NETBIRD_ADDRESS, vec![])
}

fn tailscale_status() -> Status {
    Status::running(TAILSCALE_ADDRESS, vec![])
}

/// Both overlays configured and healthy: the daemon binds one listener per
/// overlay, each on its own address and the shared port.
#[test]
fn the_daemon_binds_one_listener_per_overlay_on_the_shared_port() {
    let host = Host::new();
    host.netbird.install(&netbird_status());
    host.tailscale.install(&tailscale_status());
    let _daemon = host.start();

    let binds = host.wait_for_binds(2);

    assert_eq!(binds.len(), 2, "one listener per overlay: {binds:?}");
    redirected_port(
        binds
            .iter()
            .find(|bind| bind.starts_with(NETBIRD_ADDRESS))
            .unwrap_or_else(|| panic!("a NetBird bind in {binds:?}")),
        &format!("{NETBIRD_ADDRESS}:{PORT}"),
    );
    redirected_port(
        binds
            .iter()
            .find(|bind| bind.starts_with(TAILSCALE_ADDRESS))
            .unwrap_or_else(|| panic!("a Tailscale bind in {binds:?}")),
        &format!("{TAILSCALE_ADDRESS}:{PORT}"),
    );
}

/// A failing provider does not stop the other listener: Tailscale binds and
/// keeps answering while `NetBird` is missing, and the retry binds `NetBird`
/// once its CLI appears.
#[test]
fn one_missing_overlay_does_not_stop_the_other_listener() {
    let host = Host::new();
    host.tailscale.install(&tailscale_status());
    let _daemon = host.start();

    let binds = host.wait_for_binds(1);
    let tailscale_port = redirected_port(&binds[0], &format!("{TAILSCALE_ADDRESS}:{PORT}"));
    host.wait_for_log("overlay CLI missing; serving local-only and retrying");
    assert_eq!(
        host.binds().len(),
        1,
        "NetBird is not bound without its CLI"
    );
    poll_until("the Tailscale listener to accept connections", || {
        std::net::TcpStream::connect(("127.0.0.1", tailscale_port))
            .ok()
            .map(drop)
    });

    host.netbird.install(&netbird_status());
    let binds = host.wait_for_binds(2);

    redirected_port(&binds[1], &format!("{NETBIRD_ADDRESS}:{PORT}"));
    assert!(
        std::net::TcpStream::connect(("127.0.0.1", tailscale_port)).is_ok(),
        "the Tailscale listener answers throughout"
    );
}

/// With a daemon running, `pohunek doctor` merges its own coexistence warning
/// with the daemon's into one row, with no `local:` / `daemon:` split.
#[test]
fn a_running_daemon_leaves_one_coexistence_row_in_doctor() {
    let host = Host::new();
    host.netbird.install(&netbird_status());
    host.tailscale.install(&tailscale_status());
    let _daemon = host.start();

    let checks = host.doctor_with_listener("tailscale");

    let rows = checks
        .iter()
        .filter(|check| check["name"] == "overlay_coexistence")
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), 1, "exactly one coexistence row: {checks:?}");
    assert_eq!(rows[0]["status"], "warn", "{:?}", rows[0]);
    let detail = rows[0]["detail"].as_str().expect("detail");
    assert!(
        !detail.contains("local:") && !detail.contains("daemon:"),
        "the CLI and the daemon agree, so the merge keeps one detail: {detail}"
    );
}
