//! The commands `pohunek` prints about a move, run against real daemons.
//!
//! Two daemons stand for this machine and `mac-mini`, each listening on a fake
//! `NetBird` overlay. A `bind()` and a `connect()` interposer carry the overlay
//! addresses over loopback, so a command with `--host mac-mini` reaches that
//! daemon as an overlay caller, with the rights such a caller has.

// Rust guideline compliant 2026-06-26

#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use pohunek_platform::supervisor::BOOTSTRAP_ENV_ALLOWLIST;
use pohunek_test_support::env::TestEnv;
use pohunek_test_support::wait::poll_until;
use pohunek_test_support::{bin_exe, bind_redirect, worker_binary};

#[path = "support/connect_redirect.rs"]
mod connect_redirect;
#[path = "support/netbird_status.rs"]
mod netbird_status;

use netbird_status::{FakeNetbird, NbPeer, NbStatus};

/// The port `overlays.toml` configures; each bind moves to a free loopback
/// port, so the number never occupies a real socket.
const PORT: u16 = 9743;
const HERE: (&str, &str, &str) = ("nb-self", "key-here", "100.92.0.6");
const THERE: (&str, &str, &str) = ("mac-mini", "key-mac", "100.92.0.7");

/// One machine: its environment, overlay and daemon.
struct Machine {
    env: TestEnv,
    bin: PathBuf,
    daemon: Child,
    /// The loopback port that stands for the daemon's overlay listener.
    port: String,
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

impl Machine {
    fn start(own: (&str, &str, &str), other: (&str, &str, &str)) -> Self {
        let env = TestEnv::new().expect("a hermetic machine");
        let bin = env.root().join("bin");
        let mut status = NbStatus::new(own.2, vec![NbPeer::new(other.0, other.1, other.2)]);
        own.0.clone_into(&mut status.this_name);
        FakeNetbird::new(env.root(), &bin).install(&status);
        let config = env.config_home().join("pohunek");
        fs::create_dir_all(&config).expect("config");
        fs::set_permissions(&config, fs::Permissions::from_mode(0o700)).expect("private config");
        let overlays = config.join("overlays.toml");
        fs::write(
            &overlays,
            format!("providers = [\"netbird\"]\nport = {PORT}\n"),
        )
        .expect("overlays.toml");
        fs::set_permissions(&overlays, fs::Permissions::from_mode(0o600)).expect("private file");

        let (bind_library, bind_capture) = bind_redirect::build(env.root());
        let log = fs::File::create(env.root().join("daemon.out")).expect("daemon log");
        let mut daemon = Command::new(bin_exe("pohunek").with_file_name("pohunekd"));
        daemon.env_clear();
        for key in BOOTSTRAP_ENV_ALLOWLIST {
            if let Some(value) = env.environment().get(std::ffi::OsStr::new(key)) {
                daemon.env(key, value);
            }
        }
        let daemon = daemon
            .env("PATH", &bin)
            .env("LD_PRELOAD", &bind_library)
            .env(bind_redirect::CAPTURE_ENV, &bind_capture)
            .env("SHELL", "/bin/sh")
            .env("POHUNEK_WORKER_LAUNCHER", "subprocess")
            .env("POHUNEK_WORKER_BIN", worker_binary())
            .stdin(Stdio::null())
            .stdout(log.try_clone().expect("duplicate the log handle"))
            .stderr(log)
            .spawn()
            .expect("spawn pohunekd");
        let bound = format!("{}:{PORT} -> 127.0.0.1:", own.2);
        let port = poll_until("the daemon to bind its overlay listener", || {
            fs::read_to_string(&bind_capture)
                .ok()?
                .lines()
                .find_map(|line| line.strip_prefix(&bound).map(str::to_owned))
        });
        poll_until("the daemon to answer", || {
            env.command(bin_exe("pohunek"))
                .env("PATH", &bin)
                .args(["session", "list"])
                .output()
                .ok()
                .filter(|output| output.status.success())
                .map(drop)
        });
        Self {
            env,
            bin,
            daemon,
            port,
        }
    }
}

struct Pair {
    here: Machine,
    there: Machine,
    connect: PathBuf,
    map: PathBuf,
}

impl Pair {
    fn start() -> Self {
        let here = Machine::start(HERE, THERE);
        let there = Machine::start(THERE, HERE);
        let (connect, _capture) = connect_redirect::build(here.env.root());
        let map = here.env.root().join("ports");
        fs::write(
            &map,
            format!("{} {}\n{} {}\n", HERE.2, here.port, THERE.2, there.port),
        )
        .expect("the port map");
        Self {
            here,
            there,
            connect,
            map,
        }
    }

    /// Starts a session on `mac-mini`, so that a command about it reaches that
    /// daemon and is not ended by the name lookup.
    fn session_there(&self) -> String {
        let (created, code) = self.paste(
            &self.there,
            "pohunek session new --agent shell --name fix-login --json",
        );
        assert_eq!(code, Some(0), "{created}");
        // Progress lines of the command follow the document.
        let created = serde_json::Deserializer::from_str(&created)
            .into_iter::<serde_json::Value>()
            .next()
            .and_then(Result::ok)
            .unwrap_or_else(|| panic!("a JSON result in {created}"));
        created["ok"]["session_id"]
            .as_str()
            .or_else(|| created["ok"]["id"].as_str())
            .unwrap_or_else(|| panic!("a session id in {created}"))
            .to_owned()
    }

    /// Runs `command` as a person pastes it into a shell of `machine`.
    fn paste(&self, machine: &Machine, command: &str) -> (String, Option<i32>) {
        let cli = bin_exe("pohunek");
        let path = std::env::join_paths([
            machine.bin.as_path(),
            cli.parent().expect("the directory of the CLI"),
        ])
        .expect("a search path");
        let output = machine
            .env
            .command(Path::new("/bin/sh"))
            .args(["-c", command])
            .env("PATH", path)
            .env("LD_PRELOAD", &self.connect)
            .env("POHUNEK_TEST_CONNECT_REDIRECT_MAP", &self.map)
            .stdin(Stdio::null())
            .output()
            .expect("run the command");
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        (text, output.status.code())
    }
}

/// The command a screen tells the person to run on `mac-mini`.
fn printed_for_there(screen: &str) -> &str {
    screen
        .lines()
        .find_map(|line| line.split_once("on mac-mini, run: "))
        .unwrap_or_else(|| panic!("a command to run on mac-mini in {screen:?}"))
        .1
}

#[test]
fn the_printed_commands_of_a_pairing_work_where_they_say_to_run_them() {
    let pair = Pair::start();

    let (paired, code) = pair.paste(
        &pair.here,
        "pohunek move allow-to mac-mini --project github.com/acme/app",
    );

    assert_eq!(code, Some(0), "{paired}");
    let (accepted, code) = pair.paste(&pair.there, printed_for_there(&paired));
    assert_eq!(code, Some(0), "{accepted}");
    assert_eq!(accepted, "Sessions from nb-self are accepted here.\n");
}

#[test]
fn a_take_back_of_another_host_is_answered_with_a_command_that_host_accepts() {
    let pair = Pair::start();
    let id = pair.session_there();

    let (refused, code) = pair.paste(
        &pair.here,
        "pohunek --host mac-mini session take-back fix-login --yes",
    );

    assert_eq!(code, Some(1), "{refused}");
    assert!(
        refused.contains("only mac-mini itself does this"),
        "{refused}"
    );
    let (answered, _code) = pair.paste(&pair.there, printed_for_there(&refused));
    // The daemon judges the session: it never moved.
    assert!(answered.contains("reason=not_moved"), "{answered}");
    let (removed, code) = pair.paste(&pair.there, &format!("pohunek session rm {id}"));
    assert_eq!(code, Some(0), "{removed}");
}

/// Every command a screen prints with `--host` has to be one that host takes
/// from an overlay caller: it is answered about the session, not about who
/// asks.
#[test]
fn the_commands_printed_with_a_host_are_taken_from_another_host() {
    let pair = Pair::start();
    let id = pair.session_there();

    for command in [
        "pohunek --host mac-mini session inspect fix-login".to_owned(),
        "pohunek --host mac-mini session keep fix-login".to_owned(),
        "pohunek --host mac-mini session resume fix-login".to_owned(),
        "pohunek --host mac-mini session move nb-self fix-login".to_owned(),
        "pohunek --host mac-mini session move nb-self fix-login --cancel".to_owned(),
        "pohunek --host mac-mini session list".to_owned(),
        "pohunek --host mac-mini session list --moved".to_owned(),
        "pohunek --host mac-mini notifications list".to_owned(),
        // Last: it deletes the session the others are about.
        format!("pohunek --host mac-mini session rm {id}"),
    ] {
        let (answered, code) = pair.paste(&pair.here, &command);

        // Exit status 2 is the command line refusing its own arguments.
        assert_ne!(code, Some(2), "{command}: {answered}");
        assert!(!answered.contains("local_only"), "{command}: {answered}");
        assert!(
            !answered.contains("session_not_found"),
            "{command}: {answered}"
        );
    }
}
