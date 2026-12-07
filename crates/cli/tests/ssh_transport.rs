//! SSH as an alternative remote transport (#2554).
//!
//! Every scenario runs the real `pohunek` CLI on this machine against a real
//! `pohunekd` in a second hermetic home, the owner's "box". The box daemon
//! serves its owner-only Unix socket alone (`--local-only`), so nothing but the
//! SSH channel can reach it and no TCP listener exists for it.
//!
//! A fake `ssh` is the operator's ssh client: it records its argv and the pid of
//! every connection, then runs the real `pohunek bridge` in the box home's
//! environment, which is what `ssh <host> pohunek bridge` runs remotely. The
//! local home's fake `netbird` reports a connected daemon with no peers, so
//! discovery has nothing to find and the box is reachable only through SSH.
//!
//! Covered here: `session list` and `session new` over SSH, attach with the
//! Ctrl-] detach and a reattach, `notifications watch --all-hosts` across the
//! local and the SSH host, a dropped SSH link in the middle of an attach, the
//! fixed host key policy and its refusal of a hostile option, the documented
//! opt-in for a weakened policy, and the absence of the SSH host from overlay
//! discovery.

// Rust guideline compliant 2026-10-26

#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use pohunek_client::Client;
use pohunek_test_support::env::TestEnv;
use pohunek_test_support::fs::write_executable;
use pohunek_test_support::spawned_daemon::use_test_host_view;
use pohunek_test_support::wait::poll_until;
use pohunek_test_support::{bin_exe, worker_binary};
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use protocol::{
    NotificationCreateParams, NotificationKind, NotificationSeverity, NotificationSource,
};
use serde_json::Value;

/// Rows of the terminal every attach scenario runs on.
const TERMINAL_ROWS: u16 = 24;

/// Columns of the terminal every attach scenario runs on.
const TERMINAL_COLS: u16 = 80;

/// Owner-private directory mode the configuration and runtime trees require.
const PRIVATE_DIR_MODE: u32 = 0o700;

/// Owner-only file mode of `hosts.toml`.
const PRIVATE_FILE_MODE: u32 = 0o600;

/// Name the owner types after `--host` for the SSH host.
const SSH_HOST: &str = "box";

/// SSH destination the configured host names.
const SSH_DESTINATION: &str = "box.example.net";

/// The SSH port the configured host names, so the argv carries `-p`.
const SSH_PORT: u16 = 2222;

/// Byte the attach client treats as the detach shortcut (Ctrl-]).
const DETACH_BYTE: u8 = 0x1d;

/// Line the shell session prints while the first attach is open.
const ATTACH_MARKER: &str = "ssh-attach-marker";

/// The command that makes the shell print [`ATTACH_MARKER`].
///
/// The marker is split by quoting so the terminal's echo of the typed command
/// does not contain it: waiting for the marker then proves the session's own
/// output reached the client, not merely that the keystrokes arrived.
const PRINT_ATTACH_MARKER: &str = "echo ssh-attach-\"marker\"\n";

/// Line the shell session prints after the dropped link was replaced.
const RECONNECT_MARKER: &str = "ssh-reconnect-marker";

/// The command that makes the shell print [`RECONNECT_MARKER`], split by
/// quoting for the same reason as [`PRINT_ATTACH_MARKER`].
const PRINT_RECONNECT_MARKER: &str = "echo ssh-reconnect-\"marker\"\n";

/// Record separator the fake ssh writes between recorded arguments.
const ARGUMENT_SEPARATOR: char = '\u{1f}';

/// A `netbird status` document of a connected daemon with no peers, from the
/// netbird crate's own fixtures.
const NO_PEERS_STATUS: &str =
    include_str!("../../netbird/tests/fixtures/status_owner_no_peers.json");

/// The socket of a test daemon below its runtime directory.
const SOCKET: &str = "pohunek/daemon.sock";

/// One hermetic pair: the operator's machine and the SSH host it reaches.
struct Fixture {
    // Declared first, so a panic reaps the daemon before the homes go away.
    daemon: Option<Child>,
    local: TestEnv,
    remote: TestEnv,
    bin: PathBuf,
    argv: PathBuf,
    pids: PathBuf,
    daemon_log: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(mut daemon) = self.daemon.take() {
            let _ = daemon.kill();
            let _ = daemon.wait();
        }
    }
}

impl Fixture {
    /// A pair of homes with the fake ssh and netbird installed and a
    /// `hosts.toml` naming the SSH host. `extra` is appended to the entry.
    fn new(hosts_entry: &str) -> Self {
        let local = TestEnv::new().expect("create the operator environment");
        let remote = TestEnv::new().expect("create the SSH host environment");
        let bin = local.root().join("bin");
        fs::create_dir_all(&bin).expect("create the executable directory");
        write_executable(
            bin.join("netbird"),
            format!("#!/bin/sh\nprintf '%s\\n' '{NO_PEERS_STATUS}'\n"),
        )
        .expect("write the fake netbird");
        let fixture = Self {
            daemon: None,
            argv: local.root().join("ssh.argv"),
            pids: local.root().join("ssh.pids"),
            daemon_log: remote.root().join("daemon.out"),
            bin,
            local,
            remote,
        };
        fixture.write_hosts(&format!(
            "[[host]]\nname = \"{SSH_HOST}\"\ntransport = \"ssh\"\n\
             ssh_host = \"{SSH_DESTINATION}\"\nssh_port = {SSH_PORT}\n{hosts_entry}"
        ));
        fixture.write_ssh();
        fixture
    }

    /// Rewrites `hosts.toml` with one entry naming the SSH host.
    fn write_hosts(&self, body: &str) {
        let dir = self.local.config_home().join("pohunek");
        fs::create_dir_all(&dir).expect("create the config directory");
        fs::set_permissions(&dir, fs::Permissions::from_mode(PRIVATE_DIR_MODE))
            .expect("make the config directory private");
        let file = dir.join("hosts.toml");
        fs::write(&file, body).expect("write hosts.toml");
        fs::set_permissions(&file, fs::Permissions::from_mode(PRIVATE_FILE_MODE))
            .expect("make hosts.toml private");
    }

    /// Writes the fake `ssh` client: it records its argv and pid, then becomes
    /// the remote side of the channel by running the real bridge in the box
    /// home.
    fn write_ssh(&self) {
        let quoted = |value: &Path| value.display().to_string();
        let script = format!(
            "#!/bin/sh\n\
             # Fake ssh client of the SSH transport scenarios.\n\
             record=''\n\
             for argument do\n\
             record=\"$record$argument{separator}\"\n\
             done\n\
             printf '%s\\n' \"$record\" >> '{argv}'\n\
             printf '%s\\n' \"$$\" >> '{pids}'\n\
             export HOME='{home}'\n\
             export XDG_CONFIG_HOME='{config}'\n\
             export XDG_DATA_HOME='{data}'\n\
             export XDG_STATE_HOME='{state}'\n\
             export XDG_CACHE_HOME='{cache}'\n\
             export XDG_RUNTIME_DIR='{runtime}'\n\
             export TMPDIR='{tmp}'\n\
             exec '{cli}' bridge\n",
            separator = ARGUMENT_SEPARATOR,
            argv = quoted(&self.argv),
            pids = quoted(&self.pids),
            home = quoted(self.remote.home()),
            config = quoted(self.remote.config_home()),
            data = quoted(self.remote.data_home()),
            state = quoted(self.remote.state_home()),
            cache = quoted(self.remote.cache_home()),
            runtime = quoted(self.remote.runtime_dir()),
            tmp = quoted(self.remote.tmp_dir()),
            cli = bin_exe("pohunek").display(),
        );
        write_executable(self.bin.join("ssh"), script).expect("write the fake ssh");
    }

    /// Starts the box daemon, which serves its owner-only socket alone.
    fn start_daemon(&mut self) {
        let log = fs::File::create(&self.daemon_log).expect("create the daemon log");
        let err = log.try_clone().expect("duplicate the daemon log handle");
        let mut command = self
            .remote
            .command(bin_exe("pohunek").with_file_name("pohunekd"));
        command
            .arg("--local-only")
            .env("SHELL", "/bin/sh")
            .env("POHUNEK_WORKER_LAUNCHER", "subprocess")
            .env("POHUNEK_WORKER_BIN", worker_binary())
            .stdin(Stdio::null())
            .stdout(log)
            .stderr(err);
        // Session removal is decided by this fixture's processes, not by an
        // unrelated non-dumpable process another test left behind (#2592).
        use_test_host_view(&mut command);
        let child = command.spawn().expect("spawn the box daemon");
        self.daemon = Some(child);
        let socket = self.socket();
        poll_until("the box daemon accepts connections", || {
            UnixStream::connect(&socket).ok().map(drop)
        });
    }

    fn socket(&self) -> PathBuf {
        self.remote.runtime_dir().join(SOCKET)
    }

    /// Removes a session on the box, so the test leaves no live worker behind.
    fn remove_session(&self, id: &str) {
        let output = self.run(&["--host", SSH_HOST, "session", "rm", id, "--json"]);
        assert!(
            output.status.success(),
            "removing {id} on the box: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// The CLI as the operator runs it: the fake ssh and netbird on its path.
    fn cli(&self) -> Command {
        let mut command = self.local.command(bin_exe("pohunek"));
        command.env("PATH", &self.bin);
        command
    }

    fn run(&self, arguments: &[&str]) -> Output {
        self.cli()
            .args(arguments)
            .output()
            .expect("run the pohunek CLI")
    }

    /// Runs a command and returns its output once it exits, bounded by the hang
    /// guard so a daemon that stops answering fails the test instead of
    /// hanging it.
    fn run_until_exit(&self, arguments: &[&str]) -> Output {
        let mut child = self
            .cli()
            .args(arguments)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start the pohunek CLI");
        poll_until("the pohunek CLI to answer", || {
            child.try_wait().expect("poll the pohunek CLI")
        });
        child
            .wait_with_output()
            .expect("collect the pohunek CLI output")
    }

    /// Runs a command that must succeed and returns its `ok` JSON payload.
    fn ok(&self, arguments: &[&str]) -> Value {
        let mut all = arguments.to_vec();
        all.push("--json");
        let output = self.run(&all);
        let document: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "stdout of {all:?} is one JSON document ({error}): {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        });
        assert!(
            output.status.success(),
            "{all:?} failed: {document}\nstderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        document["ok"].clone()
    }

    /// The argv of every ssh the CLI has spawned so far, in call order.
    fn ssh_calls(&self) -> Vec<Vec<String>> {
        let text = fs::read_to_string(&self.argv).unwrap_or_default();
        text.lines()
            .map(|line| {
                line.split(ARGUMENT_SEPARATOR)
                    .filter(|argument| !argument.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .collect()
    }

    /// The pids of the ssh processes the CLI spawned, oldest first.
    fn ssh_pids(&self) -> Vec<i32> {
        fs::read_to_string(&self.pids)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.trim().parse().ok())
            .collect()
    }

    /// Creates a shell session on the box through SSH and returns its id.
    ///
    /// A remote start needs a project or a repository path valid on that host,
    /// so the box's working directory becomes a git repository first.
    fn create_session(&self, name: &str) -> String {
        let repo = self.remote.cwd().display().to_string();
        let init = self
            .remote
            .git_command()
            .args(["-c", "init.defaultBranch=main", "init", "-q"])
            .arg(&repo)
            .output()
            .expect("run git init on the box");
        assert!(init.status.success(), "git init on the box failed");
        let created = self.ok(&[
            "--host", SSH_HOST, "session", "new", "--agent", "shell", "--cwd", &repo, "--repo",
            &repo, "--name", name, "--yes",
        ]);
        created["session"]["id"]
            .as_str()
            .or_else(|| created["id"].as_str())
            .expect("created session id")
            .to_owned()
    }

    /// Starts `pohunek --host box attach <id>` on a terminal of this test, as
    /// the operator runs it. `take` passes `--take`, which claims the owner role
    /// of a session whose owner is still inside its grace window.
    fn attach(&self, id: &str, take: bool) -> Attached {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: TERMINAL_ROWS,
                cols: TERMINAL_COLS,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("open a pty");
        let configured = self.cli();
        let mut command = CommandBuilder::new(configured.get_program());
        command.env_clear();
        for (name, value) in configured.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        if take {
            command.args(["--host", SSH_HOST, "attach", "--take", id]);
        } else {
            command.args(["--host", SSH_HOST, "attach", id]);
        }
        command.cwd(self.local.cwd());
        let child = pair
            .slave
            .spawn_command(command)
            .expect("start the attach client");
        drop(pair.slave);
        let reader = pair.master.try_clone_reader().expect("pty reader");
        let writer = pair.master.take_writer().expect("pty writer");
        let output = Arc::new(Mutex::new(Vec::new()));
        collect(reader, Arc::clone(&output));
        Attached {
            child,
            writer: Some(writer),
            output,
        }
    }

    /// The daemon's last log lines, for a failing assertion.
    fn daemon_log(&self) -> String {
        let text = fs::read_to_string(&self.daemon_log).unwrap_or_default();
        let lines: Vec<&str> = text.lines().collect();
        let start = lines.len().saturating_sub(25);
        lines[start..].join("\n")
    }
}

/// Collects everything `reader` yields into `sink`.
fn collect<R>(reader: R, sink: Arc<Mutex<Vec<u8>>>)
where
    R: std::io::Read + Send + 'static,
{
    let mut reader = reader;
    thread::spawn(move || {
        let mut buffer = [0_u8; 4096];
        while let Ok(read) = reader.read(&mut buffer) {
            if read == 0 {
                break;
            }
            sink.lock()
                .expect("attach output sink")
                .extend_from_slice(&buffer[..read]);
        }
    });
}

/// Everything `sink` has collected so far, as text.
fn collected(sink: &Mutex<Vec<u8>>) -> String {
    String::from_utf8_lossy(&sink.lock().expect("attach output sink")).into_owned()
}

/// One running attach client on a terminal of this test, and everything it
/// printed.
struct Attached {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    writer: Option<Box<dyn std::io::Write + Send>>,
    output: Arc<Mutex<Vec<u8>>>,
}

impl Attached {
    fn send(&mut self, bytes: &[u8]) {
        let writer = self.writer.as_mut().expect("open attach terminal");
        writer.write_all(bytes).expect("write to the attach client");
        writer.flush().expect("flush the attach client");
    }

    fn output(&self) -> String {
        collected(&self.output)
    }

    /// Waits until the attach client printed `needle`. A terminal exposes its
    /// output only by polling, so the condition names what was awaited.
    fn wait_for(&mut self, fixture: &Fixture, needle: &str, what: &str) {
        let output = Arc::clone(&self.output);
        self.wait_until(fixture, what, || collected(&output).contains(needle));
    }

    /// Polls `ready` until it holds, and fails the moment the attach client
    /// exits instead: a client that refused, errored or dropped its stream
    /// names itself with its status, its terminal and the box daemon's log,
    /// and never idles here to the hang guard with the cause in a process
    /// nobody reads.
    fn wait_until(&mut self, fixture: &Fixture, what: &str, mut ready: impl FnMut() -> bool) {
        poll_until(what, || {
            if ready() {
                return Some(());
            }
            if let Some(status) = self.child.try_wait().expect("poll the attach client") {
                panic!(
                    "{what}: the attach client exited with {status} before it did; \
                     its terminal said:\n{}\nbox daemon log:\n{}",
                    self.output(),
                    fixture.daemon_log()
                );
            }
            None
        });
    }

    /// Sends the detach shortcut and returns the exit status, bounded by the hang
    /// guard so a client that ignores the shortcut fails the test.
    fn detach(mut self) -> portable_pty::ExitStatus {
        self.send(&[DETACH_BYTE]);
        poll_until(
            "the attach client to exit after the detach shortcut",
            || self.child.try_wait().expect("poll the attach client"),
        )
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The ids of a `session list` payload.
fn list_session_ids(document: &Value) -> Vec<String> {
    listed_sessions(document)
        .iter()
        .filter_map(|session| session["id"].as_str().map(str::to_owned))
        .collect()
}

/// The `session list` payload of the box as a JSON array.
fn listed_sessions(document: &Value) -> Vec<Value> {
    document["sessions"]
        .as_array()
        .or_else(|| document.as_array())
        .unwrap_or_else(|| panic!("sessions in {document}"))
        .clone()
}

/// Creates a notification record on the box through its local owner socket.
///
/// This is the fixture's event producer: the scenario's subject is the watcher
/// that must receive it over SSH, not how the record was created.
async fn create_box_notification(fixture: &Fixture, title: &str) {
    let mut client = Client::connect_local(fixture.socket())
        .await
        .expect("connect to the box daemon");
    client
        .create_notification(NotificationCreateParams {
            source: NotificationSource {
                provider: "ssh-transport-scenario".to_owned(),
                provider_event: "scenario".to_owned(),
                host_local_source_id: title.to_owned(),
            },
            kind: NotificationKind::AgentBlocked,
            severity: NotificationSeverity::ActionRequired,
            title: title.to_owned(),
            body: String::new(),
            metadata: std::collections::BTreeMap::new(),
            session_id: None,
            agent_kind: None,
            source_id: None,
            dedupe_key: None,
            project_id: None,
            retryable_admission: false,
        })
        .await
        .expect("create the notification on the box");
}

/// The fixed command line is what runs: no pseudo-terminal, `BatchMode` and
/// `StrictHostKeyChecking` first, the configured port, then the destination and
/// the bridge. `session list` and `session new` reach the box this way, and the
/// daemon sees an ordinary local owner connection.
#[test]
fn sessions_are_created_and_listed_over_ssh() {
    let mut fixture = Fixture::new("");
    fixture.start_daemon();

    let created = fixture.create_session("ssh-created");
    let listed = fixture.ok(&["--host", SSH_HOST, "session", "list"]);
    let ids = list_session_ids(&listed);
    assert!(
        ids.contains(&created),
        "the session created over SSH is listed over SSH: {listed}"
    );
    // The bridge reaches the owner-only socket, so the daemon audits the create
    // as a local owner connection: no new transport, no new authentication.
    let audit = fs::read_to_string(&fixture.daemon_log).unwrap_or_default();
    assert!(
        audit
            .lines()
            .any(|line| line.contains("\"kind\":\"session.new\"")
                && line.contains("\"transport\":\"local\"")),
        "the box daemon audited the remote create as a local owner connection:\n{}",
        fixture.daemon_log()
    );
    fixture.remove_session(&created);

    let calls = fixture.ssh_calls();
    assert!(!calls.is_empty(), "the CLI spawned the ssh client");
    for call in &calls {
        assert!(
            call.len() == 12,
            "the ssh command line has the fixed shape: {call:?}"
        );
        assert_eq!(call[0], "-T", "{call:?}");
        assert_eq!(call[1], "-o", "{call:?}");
        assert_eq!(call[2], "BatchMode=yes", "{call:?}");
        assert_eq!(call[3], "-o", "{call:?}");
        assert_eq!(call[4], "StrictHostKeyChecking=yes", "{call:?}");
        assert_eq!(call[5], "-o", "{call:?}");
        assert!(
            call[6].starts_with("ConnectTimeout="),
            "the connect budget is bounded on the ssh command line: {call:?}"
        );
        assert_eq!(call[7], "-p", "{call:?}");
        assert_eq!(call[8], SSH_PORT.to_string(), "{call:?}");
        assert_eq!(call[9], SSH_DESTINATION, "{call:?}");
        assert_eq!(call[10], "pohunek", "{call:?}");
        assert_eq!(call[11], "bridge", "{call:?}");
    }
}

/// The SSH host is explicit owner configuration: overlay discovery never lists
/// it, and an `--all-hosts` fan-out still reaches it, here with a notification
/// record created on the box.
#[test]
fn notifications_watch_all_hosts_reaches_the_ssh_host() {
    let mut fixture = Fixture::new("");
    fixture.start_daemon();

    let discovered = fixture.ok(&["host", "discover"]);
    let names: Vec<String> = listed_records(&discovered)
        .iter()
        .filter_map(|record| record["name"].as_str().map(str::to_owned))
        .collect();
    assert!(
        !names.iter().any(|name| name == SSH_HOST),
        "an SSH host is not an overlay discovery record: {discovered}"
    );

    let mut watcher = fixture
        .cli()
        .args(["notifications", "watch", "--all-hosts", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start the all-hosts watcher");
    let stdout = watcher.stdout.take().expect("piped watcher stdout");
    let lines = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&lines);
    thread::spawn(move || {
        let mut reader = std::io::BufReader::new(stdout);
        let mut line = String::new();
        loop {
            match std::io::BufRead::read_line(&mut reader, &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    sink.lock().expect("watcher lines").push(line.clone());
                    line.clear();
                }
            }
        }
    });
    // The subscriptions are established per host; the record is created only
    // after the SSH host's connection exists, so it cannot be missed.
    poll_until("the watcher's ssh connection", || {
        (!fixture.ssh_calls().is_empty()).then_some(())
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime for the notification fixture");
    runtime.block_on(create_box_notification(&fixture, "ssh-watch-marker"));

    poll_until("the watcher to print the box record", || {
        let printed = lines.lock().expect("watcher lines").join("");
        printed.contains("ssh-watch-marker").then_some(())
    });
    let _ = watcher.kill();
    let _ = watcher.wait();
    let printed = lines.lock().expect("watcher lines").join("");
    let event: Value = printed
        .lines()
        .find(|line| line.contains("ssh-watch-marker"))
        .and_then(|line| serde_json::from_str(line).ok())
        .unwrap_or_else(|| panic!("one event document with the record: {printed}"));
    assert!(
        event.to_string().contains(SSH_HOST),
        "the event names the SSH host: {event}"
    );
}

/// The records of a `host discover` payload.
fn listed_records(document: &Value) -> Vec<Value> {
    document
        .as_array()
        .or_else(|| document["records"].as_array())
        .or_else(|| document["hosts"].as_array())
        .unwrap_or_else(|| panic!("records in {document}"))
        .clone()
}

/// The option values OpenSSH resolves for `argv`, read back from `ssh -G`.
///
/// `config` is passed as `-F` when the test wants the owner's own configuration
/// to be read; `None` passes `-F /dev/null`, which keeps the host's
/// `~/.ssh/config` out of the answer. The real OpenSSH client of this host does
/// the resolving, so the values are OpenSSH's own view of the argv the CLI
/// built, not a re-implementation of its rules.
fn resolved_options(argv: &[String], config: Option<&Path>) -> BTreeMap<String, String> {
    let mut command = Command::new("ssh");
    command.arg("-G").arg("-F").arg(match config {
        Some(path) => path.as_os_str(),
        None => OsStr::new("/dev/null"),
    });
    command.args(argv);
    let output = command.output().unwrap_or_else(|error| {
        panic!("run `ssh -G` to resolve the effective options (an OpenSSH client is required): {error}")
    });
    assert!(
        output.status.success(),
        "`ssh -G` resolves the recorded argv: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let mut values = BTreeMap::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if let Some((key, value)) = line.split_once(' ') {
            values
                .entry(key.to_owned())
                .or_insert_with(|| value.to_owned());
        }
    }
    values
}

/// Whether an `ssh -G` value means "on": OpenSSH prints booleans as `yes` for
/// some keys and `true` for others.
fn is_on(value: Option<&String>) -> bool {
    matches!(value.map(String::as_str), Some("yes" | "true"))
}

/// Attach over SSH, detach with Ctrl-], and reattach: the session outlives the
/// client because the box's worker owns the PTY.
#[test]
fn an_ssh_attach_detaches_with_ctrl_bracket_and_reattaches() {
    let mut fixture = Fixture::new("");
    fixture.start_daemon();
    let id = fixture.create_session("ssh-attach");

    let mut attach = fixture.attach(&id, false);
    attach.send(PRINT_ATTACH_MARKER.as_bytes());
    attach.wait_for(
        &fixture,
        ATTACH_MARKER,
        "the shell output to reach the attach client",
    );
    let status = attach.detach();
    assert!(
        status.success(),
        "Ctrl-] detaches cleanly: {status}\n{}",
        fixture.daemon_log()
    );

    let listed = fixture.ok(&["--host", SSH_HOST, "session", "list"]);
    let running = listed_sessions(&listed)
        .iter()
        .any(|session| session["id"].as_str() == Some(id.as_str()));
    assert!(running, "the session runs after the detach: {listed}");

    let mut again = fixture.attach(&id, false);
    again.wait_for(
        &fixture,
        ATTACH_MARKER,
        "the reattached client to repaint the session",
    );
    let status = again.detach();
    assert!(status.success(), "the reattached client detaches: {status}");
    fixture.remove_session(&id);
}

/// A dropped SSH link in the middle of an attach: every ssh process of the
/// attach dies, the attach client reconnects over a fresh SSH connection, and
/// the session keeps running on the box.
#[test]
fn a_dropped_ssh_link_mid_attach_leaves_the_session_running() {
    let mut fixture = Fixture::new("");
    fixture.start_daemon();
    let id = fixture.create_session("ssh-drop");

    let mut attach = fixture.attach(&id, false);
    attach.send(PRINT_ATTACH_MARKER.as_bytes());
    attach.wait_for(
        &fixture,
        ATTACH_MARKER,
        "the shell output to reach the attach client",
    );

    // Every ssh the attach holds dies with the link: the control channel and the
    // attach stream both go away without the daemon closing anything.
    let dropped = fixture.ssh_pids();
    assert!(!dropped.is_empty(), "the attach spawned its ssh processes");
    let dropped_count = dropped.len();
    for pid in dropped {
        match kill(Pid::from_raw(pid), Signal::SIGKILL) {
            Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
            Err(error) => panic!("kill the ssh process {pid}: {error}"),
        }
    }

    // The attach client reconnects on its own: it notices the lost stream and
    // opens a fresh ssh connection without the operator doing anything. A resumed
    // reconnect writes no retry line, so the new ssh process is the signal.
    attach.wait_until(
        &fixture,
        "the attach client to reconnect over a fresh ssh",
        || fixture.ssh_pids().len() > dropped_count,
    );
    // The dropped client is replaced rather than detached: its relayed keystrokes
    // would race the reconnect it is still running.
    drop(attach);

    // The box answers a fresh CLI call over a new SSH connection.
    let listed = fixture.run_until_exit(&["--host", SSH_HOST, "session", "list", "--json"]);
    assert!(
        listed.status.success(),
        "the box answers a fresh CLI call after the drop: {:?} ssh calls, stderr {:?}",
        fixture.ssh_calls().len(),
        String::from_utf8_lossy(&listed.stderr)
    );

    // The session kept running on the box.
    let listed = fixture.ok(&["--host", SSH_HOST, "session", "list"]);
    let running = listed_sessions(&listed)
        .iter()
        .any(|session| session["id"].as_str() == Some(id.as_str()));
    assert!(
        running,
        "the session survived the dropped SSH link: {listed}\n{}",
        fixture.daemon_log()
    );

    // A reattach after the drop carries output and input again. `--take` claims
    // the role the dropped client reserves during the daemon's owner grace
    // window, which a plain reconnect cannot assume: a client that attaches as
    // a viewer is never promoted (#2539), so the operator's recovery is this
    // purposeful reattach.
    let mut again = fixture.attach(&id, true);
    again.wait_for(
        &fixture,
        ATTACH_MARKER,
        "the reattached client to repaint the session",
    );
    again.send(PRINT_RECONNECT_MARKER.as_bytes());
    again.wait_for(
        &fixture,
        RECONNECT_MARKER,
        "the reattached client to forward input after the drop",
    );
    let status = again.detach();
    assert!(
        status.success(),
        "the session is reattachable after the drop: {status}"
    );
    fixture.remove_session(&id);
}

/// A hostile option is refused before any ssh runs: the error names the option,
/// points at the admitted list, and the ssh client never sees the command line.
///
/// `StrictHostKeyChecking=no` is the blunt attempt; the second case is the one a
/// denylist missed, `KnownHostsCommand` with `%K`, which would hand the client
/// whatever key the server offers.
#[test]
fn a_hostile_ssh_option_is_refused_before_ssh_runs() {
    for option in [
        "StrictHostKeyChecking=no",
        "KnownHostsCommand=/bin/echo %H %t %K",
    ] {
        let fixture = Fixture::new(&format!("options = [\"{option}\"]\n"));
        let output = fixture.run(&["--host", SSH_HOST, "session", "list", "--json"]);
        let document: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "one JSON document ({error}) for {option}: stdout {}; stderr {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        });
        assert!(
            !output.status.success(),
            "the hostile option {option} fails the command: {document}"
        );
        assert_eq!(
            document["err"]["code"], "ssh_option_not_allowed",
            "{document}"
        );
        let key = option
            .split_once('=')
            .map(|(key, _value)| key.to_ascii_lowercase())
            .expect("one Key=Value pair");
        let message = document["err"]["msg"]
            .as_str()
            .expect("error message")
            .to_ascii_lowercase();
        assert!(
            message.contains(&key),
            "the error names the option key {key}: {message}"
        );
        let recover = document["err"]["recover"].as_str().expect("recovery hint");
        assert!(
            recover.contains("docs/cli.md"),
            "the recovery points at the documented admitted list: {recover}"
        );
        assert!(
            fixture.ssh_calls().is_empty(),
            "no ssh ran for the refused option {option}: {:?}",
            fixture.ssh_calls()
        );
    }
}

/// An admitted option reaches the command line and is the value the ssh client
/// resolves, while the two pinned keys stay at their fixed values.
///
/// The effective values are read back from `ssh -G`, the same way OpenSSH
/// resolves its own options, over the exact argv the CLI recorded.
#[test]
fn an_admitted_option_reaches_the_command_line_and_stays_untrusted() {
    let mut fixture = Fixture::new("options = [\"ServerAliveInterval=30\"]\n");
    fixture.start_daemon();

    let listed = fixture.ok(&["--host", SSH_HOST, "session", "list"]);
    assert!(
        listed_sessions(&listed).is_empty(),
        "the box lists no session yet: {listed}"
    );
    let calls = fixture.ssh_calls();
    assert!(!calls.is_empty(), "the CLI spawned the ssh client");
    let argv = &calls[0];
    assert!(
        argv.iter()
            .any(|argument| argument == "ServerAliveInterval=30"),
        "the admitted option reaches the ssh command line: {argv:?}"
    );
    let effective = resolved_options(argv, None);
    assert!(
        is_on(effective.get("stricthostkeychecking")),
        "the host key check stays strict with an admitted option: {effective:?}"
    );
    assert!(
        is_on(effective.get("batchmode")),
        "batch mode stays on with an admitted option: {effective:?}"
    );
    assert_eq!(
        effective.get("serveraliveinterval").map(String::as_str),
        Some("30"),
        "the admitted option is the value ssh resolves: {effective:?}"
    );
}

/// The fixed policy survives the owner's own `~/.ssh/config`, because the two
/// pinned keys are on the command line.
#[test]
fn the_owner_ssh_config_cannot_switch_off_the_two_pinned_keys() {
    let mut fixture = Fixture::new("options = [\"ServerAliveInterval=30\"]\n");
    fixture.start_daemon();
    let ssh_dir = fixture.local.home().join(".ssh");
    fs::create_dir_all(&ssh_dir).expect("create the owner ssh directory");
    fs::write(
        ssh_dir.join("config"),
        "Host *\n  StrictHostKeyChecking no\n  BatchMode no\n  ConnectTimeout 120\n",
    )
    .expect("write the owner ssh config");

    let listed = fixture.ok(&["--host", SSH_HOST, "session", "list"]);
    assert!(
        listed_sessions(&listed).is_empty(),
        "the box lists no session yet: {listed}"
    );
    let calls = fixture.ssh_calls();
    let argv = &calls[0];
    let effective = resolved_options(argv, Some(&ssh_dir.join("config")));
    assert!(
        is_on(effective.get("stricthostkeychecking")),
        "the argv keeps the host key check strict over the owner config: {effective:?}"
    );
    assert!(
        is_on(effective.get("batchmode")),
        "the argv keeps batch mode on over the owner config: {effective:?}"
    );
    // The connect budget is the client's, derived from the caller's deadline and
    // emitted first, so the owner config cannot stretch it. That is also why an
    // entry cannot set `ConnectTimeout`: its value would lose here without a
    // word, which is why the allowlist refuses the key.
    let pinned = argv
        .iter()
        .find_map(|argument| argument.strip_prefix("ConnectTimeout="))
        .expect("the argv pins the connect budget");
    assert_eq!(
        effective.get("connecttimeout").map(String::as_str),
        Some(pinned),
        "the pinned connect budget {pinned} beats the owner config's 120: {effective:?}"
    );
}

/// A configuration that names the derived connect budget is refused, so an
/// owner never believes a value took effect that OpenSSH would discard.
#[test]
fn the_derived_connect_budget_is_refused_like_a_trust_key() {
    let fixture = Fixture::new("options = [\"ConnectTimeout=30\"]\n");
    let output = fixture.run(&["--host", SSH_HOST, "session", "list", "--json"]);
    assert!(
        !output.status.success(),
        "a connect budget in hosts.toml is refused"
    );
    let document: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "one JSON document ({error}): stdout {}; stderr {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    assert_eq!(
        document["err"]["code"], "ssh_option_not_allowed",
        "{document}"
    );
    let message = document["err"]["msg"]
        .as_str()
        .expect("error message")
        .to_ascii_lowercase();
    assert!(
        message.contains("connecttimeout"),
        "the refusal names the key: {message}"
    );
    assert!(
        fixture.ssh_calls().is_empty(),
        "the refusal happens before any ssh runs: {:?}",
        fixture.ssh_calls()
    );
}

/// An explicit overlay entry takes no ssh keys and runs no ssh client: the
/// transport switch never changes what an overlay name does.
#[test]
fn an_overlay_entry_keeps_overlay_behaviour() {
    // The transport switch is explicit: an entry that names the overlay
    // transport takes no ssh keys and runs no ssh client.
    let fixture = Fixture::new("");
    fixture.write_hosts("[[host]]\nname = \"plain\"\ntransport = \"overlay\"\n");

    let output = fixture.run(&["--host", "plain", "session", "list", "--json"]);
    assert!(
        !output.status.success(),
        "an overlay name without an overlay peer keeps failing as before"
    );
    assert!(
        fixture.ssh_calls().is_empty(),
        "the overlay transport spawns no ssh: {:?}",
        fixture.ssh_calls()
    );
}
