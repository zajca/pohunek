//! Caller classification by kernel peer and the per-session target rule, through
//! the real daemon, workers and CLI (#2005).
//!
//! A manager session and its workers run a fake Claude agent that executes the
//! commands the test sends it through `session input`, so a `pohunek` command
//! runs inside the PTY tree of a session. The same command run from the test
//! process is the owner's terminal. The daemon is a `pohunekd` subprocess with
//! subprocess workers, so there are no worker units: ancestry is the only
//! evidence that places a caller.

// Rust guideline compliant 2026-11-15

#![cfg(unix)]

#[path = "support/background_host.rs"]
#[expect(
    dead_code,
    reason = "this file uses the daemon start, the CLI calls and session inspection of the host"
)]
mod background_host;
#[path = "../../daemon/tests/support/official_runtimes.rs"]
mod official_runtimes;

use std::ffi::OsStr;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use background_host::Host;
use pohunek_test_support::env::TestEnv;
use pohunek_test_support::fs::write_executable;
use pohunek_test_support::wait::poll_until;
use serde_json::Value;

/// Agent profile whose sessions run the `claude` runtime.
const AGENT_PROFILE: &str = "rights-claude";

/// Agent profile whose sessions run the `shell` runtime.
const SHELL_PROFILE: &str = "rights-shell";

/// Daemon id the scenario gives to the sessions that spawn others. The daemon
/// records the pair as claimed by the owner's own process.
const SPAWNER_DAEMON: &str = "d-rights-scenario";

/// Owner-only directory mode for the config tree the daemon trusts.
const PRIVATE_DIR_MODE: u32 = 0o700;

/// Text the audit line of a refusal starts with.
const REFUSAL_LINE: &str = "session right refused";

/// Input text of a refused request; no audit line may carry it.
const INPUT_MARKER: &str = "RightsMarkerQ9k4";

/// The fake agent. It answers the version probe of the official package, then
/// runs `run:<command>` lines in a child shell, prints the frame file a
/// `show:<file>` line names and moves to the directory a `cd:<dir>` line names.
fn agent_script() -> String {
    format!(
        "#!/bin/sh\n{}set -u\nprintf 'rights-agent ready\\n'\n\
         while IFS= read -r line; do\n\
         case \"$line\" in\n\
         run:*) sh -c \"${{line#run:}}\"; printf 'rights-ran\\n';;\n\
         show:*) cat \"${{line#show:}}\";;\n\
         cd:*) cd \"${{line#cd:}}\";;\n\
         quit) exit 0;;\n\
         esac\n\
         done\n",
        official_runtimes::sh_version_answer("claude")
    )
}

/// A daemon with a manager session, workers and a shell session.
struct Scenario {
    host: Host,
    cli: PathBuf,
    results: PathBuf,
    next_result: std::cell::Cell<u32>,
}

impl Scenario {
    fn start() -> Self {
        let inputs = pohunek_test_support::tempdir().expect("input directory");
        let env = TestEnv::new().expect("hermetic test environment");
        let host = Host::start(env, inputs.path());
        let agent = host.env.root().join("agents").join("rights-agent.sh");
        write_executable(&agent, agent_script()).expect("write the rights agent");
        let agents_dir = host.env.config_home().join("pohunek").join("agents");
        let claude = format!(
            "base = \"claude\"\n{}program = \"{}\"\nargs = []\n\n\
             [input_rules]\nbracketed_paste = false\n",
            official_runtimes::profile_pin("claude"),
            agent.display(),
        );
        let shell = format!(
            "base = \"shell\"\nprogram = \"/bin/sh\"\nargs = [\"{}\"]\n\n\
             [input_rules]\nbracketed_paste = false\n",
            agent.display(),
        );
        for (name, body) in [(AGENT_PROFILE, claude), (SHELL_PROFILE, shell)] {
            let path = agents_dir.join(format!("{name}.toml"));
            fs::write(&path, body).expect("write the agent profile");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
                .expect("keep the agent profile private");
        }
        let results = host.env.root().join("rights-results");
        fs::DirBuilder::new()
            .mode(PRIVATE_DIR_MODE)
            .create(&results)
            .expect("create the results directory");
        Self {
            host,
            cli: pohunek_test_support::bin_exe("pohunek"),
            results,
            next_result: std::cell::Cell::new(0),
        }
    }

    /// Writes the profile `name`, the claude scenario profile plus `rights`
    /// as its `[rights]` table body.
    fn add_profile(&self, name: &str, rights: &str) {
        let agents_dir = self.host.env.config_home().join("pohunek").join("agents");
        let base = fs::read_to_string(agents_dir.join(format!("{AGENT_PROFILE}.toml")))
            .expect("read the scenario profile");
        let path = agents_dir.join(format!("{name}.toml"));
        fs::write(&path, format!("{base}\n[rights]\n{rights}\n")).expect("write the profile");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
            .expect("keep the profile private");
    }

    /// The `file_digest` `plugin profile list` reports for the profile `name`.
    fn digest_of(&self, name: &str) -> String {
        let (code, listed) = self.host.json(&["plugin", "profile", "list", "--all"]);
        assert_eq!(code, 0, "{listed}");
        listed["ok"]["profiles"]
            .as_array()
            .expect("profiles")
            .iter()
            .find(|entry| entry["name"] == name)
            .and_then(|entry| entry["file_digest"].as_str())
            .unwrap_or_else(|| panic!("{name} is listed with a digest: {listed}"))
            .to_owned()
    }

    /// The path of the profile file `name`.
    fn profile_path(&self, name: &str) -> PathBuf {
        self.host
            .env
            .config_home()
            .join("pohunek")
            .join("agents")
            .join(format!("{name}.toml"))
    }

    /// The session `id` records as its parent, if any.
    fn parent_of(&self, id: &str) -> Option<String> {
        self.state(id)["spawned_by"]["session_id"]
            .as_str()
            .map(str::to_owned)
    }

    /// Creates a session of `profile`, spawned by `parent` when given, and
    /// waits until its agent runs.
    fn spawn(&self, profile: &str, name: &str, parent: Option<&str>) -> String {
        let cwd = self.host.env.cwd().display().to_string();
        self.spawn_at(profile, name, parent, &["--cwd", &cwd])
    }

    /// [`Self::spawn`] in the directory the `place` arguments of `session new`
    /// name.
    fn spawn_at(&self, profile: &str, name: &str, parent: Option<&str>, place: &[&str]) -> String {
        let mut args = vec![
            "session", "new", "--agent", profile, "--name", name, "--json",
        ];
        args.extend_from_slice(place);
        let markers: Vec<(&str, &OsStr)> = parent
            .map(|id| {
                vec![
                    ("POHUNEK_SESSION_ID", OsStr::new(id)),
                    ("POHUNEK_DAEMON_ID", OsStr::new(SPAWNER_DAEMON)),
                ]
            })
            .unwrap_or_default();
        let output = self.host.run_with_env(&args, &markers);
        let document: Value = serde_json::from_slice(&output.stdout).expect("session JSON");
        assert_eq!(output.status.code(), Some(0), "{document}");
        let created = &document["ok"];
        let id = created["session"]["id"]
            .as_str()
            .or_else(|| created["id"].as_str())
            .expect("created session id")
            .to_owned();
        self.host.wait_screen_line(&id, "rights-agent ready");
        id
    }

    /// Runs `pohunek <arguments>` inside the PTY tree of `session` and returns
    /// its exit code and combined output.
    fn inside(&self, session: &str, arguments: &str) -> (i32, String) {
        self.inside_with(session, "", arguments)
    }

    /// [`Self::inside`] with `assignments` (`NAME=value ...`) in the command's
    /// environment.
    fn inside_with(&self, session: &str, assignments: &str, arguments: &str) -> (i32, String) {
        let number = self.next_result.get();
        self.next_result.set(number + 1);
        let result = self.results.join(format!("{number}.txt"));
        let command = format!(
            "{assignments} {} {arguments} >{} 2>&1; echo rc=$? >>{}",
            self.cli.display(),
            result.display(),
            result.display()
        );
        self.send(session, &format!("run:{command}"));
        read_result(&result)
    }

    /// Runs `pohunek <arguments>` from a process that left the session's tree.
    ///
    /// The escape is the reparent, which is what a double fork does and which
    /// `setsid` alone does not do (it keeps the parent; macOS has no `setsid`
    /// command). A background subshell waits on a FIFO until the agent's child
    /// shell has exited. The agent reads its next line only after that shell
    /// ended, so by the time the second line releases the subshell it has been
    /// reparented away from the PTY root.
    fn detached(&self, session: &str, arguments: &str) -> (i32, String) {
        let number = self.next_result.get();
        self.next_result.set(number + 1);
        let result = self.results.join(format!("{number}.txt"));
        let fifo = self.results.join(format!("{number}.fifo"));
        self.send(session, &format!("run:mkfifo {}", fifo.display()));
        let command = format!(
            "( read _ <{} ; {} {arguments} >{} 2>&1; echo rc=$? >>{} ) &",
            fifo.display(),
            self.cli.display(),
            result.display(),
            result.display()
        );
        self.send(session, &format!("run:{command}"));
        self.send(session, &format!("run:echo go >{}", fifo.display()));
        read_result(&result)
    }

    fn send(&self, session: &str, line: &str) {
        self.host.ok(&["session", "input", session, line]);
    }

    fn state(&self, session: &str) -> Value {
        self.host.inspect(session)
    }

    fn is_live(&self, session: &str) -> bool {
        self.state(session)["runtime"]["state"] == "live"
    }

    /// The distinct audit lines of refused requests the daemon logged so far.
    fn refusals(&self) -> Vec<String> {
        let mut lines = Vec::new();
        collect_lines(self.host.env.root(), REFUSAL_LINE, &mut lines);
        lines.sort_unstable();
        lines.dedup();
        lines
    }

    /// Stops and removes every session, so no worker outlives the test.
    fn finish(self) {
        let (code, listed) = self.host.json(&["session", "list"]);
        assert_eq!(code, 0, "{listed}");
        let ids: Vec<String> = listed["ok"]
            .as_array()
            .expect("sessions")
            .iter()
            .filter_map(|session| session["id"].as_str().map(str::to_owned))
            .collect();
        for id in &ids {
            if self.is_live(id) {
                self.host.stop_session(id);
            }
            let (code, removed) = self.host.json(&["session", "rm", id]);
            assert_eq!(code, 0, "{removed}");
        }
    }
}

fn read_result(path: &Path) -> (i32, String) {
    poll_until("the command run inside the session to finish", || {
        let text = fs::read_to_string(path).ok()?;
        let (output, code) = text.rsplit_once("rc=")?;
        let code = code.trim().parse().ok()?;
        Some((code, output.to_owned()))
    })
}

/// Lines holding [`REFUSAL_LINE`] in the regular files below `dir`.
fn collect_lines(dir: &Path, needle: &str, lines: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            collect_lines(&path, needle, lines);
        } else if kind.is_file() {
            if let Ok(text) = fs::read_to_string(&path) {
                lines.extend(
                    text.lines()
                        .filter(|l| l.contains(needle))
                        .map(str::to_owned),
                );
            }
        }
    }
}

fn assert_denied(result: &(i32, String), reason: &str) {
    assert_ne!(result.0, 0, "{}", result.1);
    assert!(result.1.contains("session_right_denied"), "{}", result.1);
    assert!(
        result.1.contains(&format!("reason={reason}")),
        "reason {reason}: {}",
        result.1
    );
}

/// Rows 1-4, 8 and 9: a worker is confined to its descendants, the owner is
/// not, a manager reaches its worker, and a worker answers its manager.
#[test]
fn the_daemon_says_that_it_moves_sessions() {
    let scenario = Scenario::start();
    let inspected = scenario.host.ok(&["host", "inspect", "local"]);
    assert_eq!(inspected["session_move_supported"], true, "{inspected}");
}

#[test]
fn a_session_reaches_its_descendants_and_its_parent_only() {
    let scenario = Scenario::start();
    let manager = scenario.spawn(AGENT_PROFILE, "manager", None);
    let w1 = scenario.spawn(AGENT_PROFILE, "worker-one", Some(&manager));
    let w2 = scenario.spawn(AGENT_PROFILE, "worker-two", Some(&manager));

    // Row 1: a sibling is out of reach, and nothing happened to it.
    let stop = scenario.inside(&w1, &format!("session stop {w2} --json"));
    assert_denied(&stop, "not_descendant");
    assert!(
        scenario.is_live(&w2),
        "the refused stop left the sibling running"
    );
    let input = scenario.inside(&w1, &format!("session input {w2} {INPUT_MARKER} --json"));
    assert_denied(&input, "not_descendant");
    let attach = scenario.inside(&w1, &format!("attach {w2}"));
    assert_denied(&attach, "not_descendant");

    // A session's own session keeps the existing refusals, with or without
    // the markers the CLI sends.
    let own_stop = scenario.inside(&w1, &format!("session stop {w1} --json"));
    assert_ne!(own_stop.0, 0, "{}", own_stop.1);
    assert!(
        own_stop.1.contains("plugin_self_target_denied"),
        "{}",
        own_stop.1
    );
    let own_attach = scenario.inside(&w1, &format!("attach {w1}"));
    assert_ne!(own_attach.0, 0, "{}", own_attach.1);
    assert!(
        own_attach.1.contains("refusing to attach to session"),
        "{}",
        own_attach.1
    );

    // The audit lines name the refusal and never the request's text.
    poll_until("the audit lines of the three refusals", || {
        (scenario.refusals().len() >= 3).then_some(())
    });
    let lines = scenario.refusals();
    assert!(
        lines
            .iter()
            .all(|line| line.contains("\"reason\":\"not_descendant\"")
                && line.contains(&w2)
                && !line.contains(INPUT_MARKER)),
        "{lines:?}"
    );

    // Row 3: a manager reaches its worker.
    let to_worker = scenario.inside(&manager, &format!("session input {w1} hello --json"));
    assert_eq!(to_worker.0, 0, "{}", to_worker.1);
    // Row 4: a worker answers its idle manager.
    let to_manager = scenario.inside(&w1, &format!("session input {manager} done --json"));
    assert_eq!(to_manager.0, 0, "{}", to_manager.1);
    // Toward the manager only input is allowed.
    let stop_parent = scenario.inside(&w1, &format!("session stop {manager} --json"));
    assert_denied(&stop_parent, "not_descendant");

    // Row 9: a manager removes a worker tree.
    let w1a = scenario.spawn(AGENT_PROFILE, "worker-one-child", Some(&w1));
    scenario.host.stop_session(&w1a);
    let removed = scenario.inside(&manager, &format!("session rm {w1} --with-children --json"));
    assert_eq!(removed.0, 0, "{}", removed.1);
    let (code, listed) = scenario.host.json(&["session", "list"]);
    assert_eq!(code, 0, "{listed}");
    let ids: Vec<&str> = listed["ok"]
        .as_array()
        .expect("sessions")
        .iter()
        .filter_map(|session| session["id"].as_str())
        .collect();
    assert!(
        !ids.contains(&w1.as_str()) && !ids.contains(&w1a.as_str()),
        "{ids:?}"
    );

    // Row 2: the owner's terminal is not confined.
    scenario.host.stop_session(&w2);
    scenario.finish();
}

/// Row 5: a worker cannot type into a parent that waits on a dialog.
#[test]
fn a_worker_cannot_answer_a_blocked_parent() {
    let scenario = Scenario::start();
    let manager = scenario.spawn(AGENT_PROFILE, "manager", None);
    let worker = scenario.spawn(AGENT_PROFILE, "worker", Some(&manager));
    let frame = pohunek_test_support::workspace_root().join("compat/claude/screens/approval.txt");
    scenario.host.ok(&[
        "session",
        "input",
        &manager,
        &format!("show:{}", frame.display()),
    ]);
    poll_until("the manager to read as blocked", || {
        (scenario.state(&manager)["activity"] == "blocked").then_some(())
    });
    let answer = scenario.inside(&worker, &format!("session input {manager} 1 --json"));
    assert_denied(&answer, "parent_blocked");
    scenario.finish();
}

/// Row 6: a managed shell session keeps owner rights unless a session spawned it.
#[test]
fn a_shell_session_keeps_owner_rights() {
    let scenario = Scenario::start();
    let manager = scenario.spawn(AGENT_PROFILE, "manager", None);
    let victim = scenario.spawn(AGENT_PROFILE, "victim", Some(&manager));
    let worker = scenario.spawn(AGENT_PROFILE, "worker", Some(&manager));
    let shell = scenario.spawn(SHELL_PROFILE, "shell", None);
    // The control: the same command from a worker of the same tree is refused.
    let refused = scenario.inside(&worker, &format!("session stop {victim} --json"));
    assert_denied(&refused, "not_descendant");
    assert!(scenario.is_live(&victim));
    // A shell a worker spawned has the rights of its own tree, not the owner's.
    let spawned = scenario.inside(
        &worker,
        &format!("session new --agent {SHELL_PROFILE} --json"),
    );
    assert_eq!(spawned.0, 0, "{}", spawned.1);
    let document: Value = serde_json::from_str(&spawned.1).expect("session new JSON");
    let child_shell = document["ok"]["session"]["id"]
        .as_str()
        .or_else(|| document["ok"]["id"].as_str())
        .expect("spawned shell id")
        .to_owned();
    scenario
        .host
        .wait_screen_line(&child_shell, "rights-agent ready");
    let from_child = scenario.inside(&child_shell, &format!("session stop {victim} --json"));
    assert_denied(&from_child, "not_descendant");
    let stop = scenario.inside(&shell, &format!("session stop {victim} --json"));
    assert_eq!(stop.0, 0, "{}", stop.1);
    poll_until("the victim to stop", || {
        (!scenario.is_live(&victim)).then_some(())
    });
    scenario.finish();
}

/// Row 7: a process that leaves the session tree keeps owner rights where only
/// ancestry places a caller, and the doctor states that limit.
#[test]
fn a_process_that_left_the_tree_keeps_owner_rights() {
    let scenario = Scenario::start();
    let manager = scenario.spawn(AGENT_PROFILE, "manager", None);
    let w1 = scenario.spawn(AGENT_PROFILE, "worker-one", Some(&manager));
    let w2 = scenario.spawn(AGENT_PROFILE, "worker-two", Some(&manager));
    let inside = scenario.inside(&w1, &format!("session stop {w2} --json"));
    assert_denied(&inside, "not_descendant");
    let escaped = scenario.detached(&w1, &format!("session stop {w2} --json"));
    assert_eq!(escaped.0, 0, "{}", escaped.1);
    poll_until("the sibling to stop", || {
        (!scenario.is_live(&w2)).then_some(())
    });

    // The doctor exits non-zero when a provider on the host is out of range,
    // which says nothing about the rights check read below.
    let (_, doctor) = scenario.host.json(&["doctor"]);
    let check = doctor["ok"]["checks"]
        .as_array()
        .expect("doctor checks")
        .iter()
        .find(|check| check["name"] == "session_rights")
        .expect("the session_rights check");
    assert_eq!(check["status"], "ok", "{check}");
    let detail = check["detail"].as_str().expect("detail");
    assert!(
        detail.contains("processes that leave a session tree keep owner rights"),
        "{detail}"
    );
    // Workers of this daemon are direct children, so only ancestry places a caller.
    assert!(
        detail.contains("placement: ancestry") && !detail.contains("cgroup"),
        "{detail}"
    );
    scenario.finish();
}

/// Runs `session new` for `profile` inside `session` and returns the created
/// session's id, or the refused result.
fn spawn_inside(
    scenario: &Scenario,
    session: &str,
    profile: &str,
    prefix: &str,
) -> Result<String, (i32, String)> {
    let cwd = scenario.host.env.cwd().display().to_string();
    let result = scenario.inside_with(
        session,
        prefix,
        &format!("session new --agent {profile} --cwd {cwd} --json"),
    );
    if result.0 != 0 {
        return Err(result);
    }
    let document: Value = serde_json::from_str(&result.1).expect("session new JSON");
    Ok(document["ok"]["session"]["id"]
        .as_str()
        .or_else(|| document["ok"]["id"].as_str())
        .expect("created session id")
        .to_owned())
}

/// Rows 10 and 11: a session spawns under itself whatever markers it sends.
#[test]
fn a_session_spawns_under_itself_and_cannot_name_another_origin() {
    let scenario = Scenario::start();
    let manager = scenario.spawn(AGENT_PROFILE, "manager", None);
    let w1 = scenario.spawn(AGENT_PROFILE, "worker-one", Some(&manager));

    let child = spawn_inside(&scenario, &w1, AGENT_PROFILE, "").expect("a worker spawns a child");
    assert_eq!(scenario.parent_of(&child).as_deref(), Some(w1.as_str()));

    let before = scenario.host.json(&["session", "list"]).1["ok"]
        .as_array()
        .expect("sessions")
        .len();
    let forged = format!("POHUNEK_SESSION_ID={manager} POHUNEK_DAEMON_ID={SPAWNER_DAEMON}");
    let refused = spawn_inside(&scenario, &w1, AGENT_PROFILE, &forged)
        .expect_err("markers naming another session are refused");
    assert_denied(&refused, "origin_mismatch");
    let after = scenario.host.json(&["session", "list"]).1["ok"]
        .as_array()
        .expect("sessions")
        .len();
    assert_eq!(before, after, "the refused request created no session");

    // The owner's own request records the markers it sends.
    let adopted = scenario.spawn(AGENT_PROFILE, "owner-made", Some(&manager));
    assert_eq!(
        scenario.parent_of(&adopted).as_deref(),
        Some(manager.as_str())
    );
    scenario.finish();
}

/// Rows 12-15: the owner moves a session under a new parent, and the rights
/// follow the link; a session cannot adopt, and a loop is refused.
#[test]
fn adopt_moves_a_session_and_its_rights_to_the_new_parent() {
    let scenario = Scenario::start();
    let m1 = scenario.spawn(AGENT_PROFILE, "manager-one", None);
    let m2 = scenario.spawn(AGENT_PROFILE, "manager-two", None);
    let w1 = scenario.spawn(AGENT_PROFILE, "worker", Some(&m1));

    let before = scenario.inside(&m2, &format!("session input {w1} hello --json"));
    assert_denied(&before, "not_descendant");

    let adopt = scenario.host.ok(&["session", "adopt", &w1, &m2]);
    assert_eq!(
        adopt["session"]["spawned_by"]["session_id"],
        m2.as_str(),
        "{adopt}"
    );
    assert_eq!(scenario.parent_of(&w1).as_deref(), Some(m2.as_str()));

    let after = scenario.inside(&m2, &format!("session input {w1} hello --json"));
    assert_eq!(after.0, 0, "{}", after.1);
    let old = scenario.inside(&m1, &format!("session input {w1} hello --json"));
    assert_denied(&old, "not_descendant");

    // A session cannot give itself, or anything, a new parent.
    let from_inside = scenario.inside(&m1, &format!("session adopt {w1} {m1} --json"));
    assert_denied(&from_inside, "owner_only");
    assert_eq!(scenario.parent_of(&w1).as_deref(), Some(m2.as_str()));

    // A loop and a self-parent are refused for the owner too.
    let (code, cycle) = scenario.host.json(&["session", "adopt", &m2, &w1]);
    assert_ne!(code, 0, "{cycle}");
    assert!(
        cycle.to_string().contains("session_adopt_refused"),
        "{cycle}"
    );
    assert!(cycle.to_string().contains("reason=cycle"), "{cycle}");
    let (code, own) = scenario.host.json(&["session", "adopt", &w1, &w1]);
    assert_ne!(code, 0, "{own}");
    assert!(own.to_string().contains("reason=self_parent"), "{own}");
    assert_eq!(scenario.parent_of(&m2), None);
    scenario.finish();
}

/// Rows 16-18: `spawn_profiles` lists exactly the profiles a session may
/// launch, and an empty list forbids spawning.
#[test]
fn spawn_profiles_limit_what_a_session_launches() {
    let scenario = Scenario::start();
    scenario.add_profile(
        "rights-lead",
        &format!("spawn_profiles = [\"{AGENT_PROFILE}\"]"),
    );
    scenario.add_profile("rights-closed", "spawn_profiles = []");
    let lead = scenario.spawn("rights-lead", "lead", None);
    let closed = scenario.spawn("rights-closed", "closed", None);

    spawn_inside(&scenario, &lead, AGENT_PROFILE, "").expect("a listed profile is launched");
    let refused = spawn_inside(&scenario, &lead, SHELL_PROFILE, "")
        .expect_err("a profile off the list is refused");
    assert_denied(&refused, "spawn_profile_not_allowed");
    let none = spawn_inside(&scenario, &closed, AGENT_PROFILE, "")
        .expect_err("an empty list forbids spawning");
    assert_denied(&none, "spawn_profile_not_allowed");

    // A preset has the rights of its parent, and a profile that grants owner
    // rights is launched only by a session whose list names it.
    let agents_dir = scenario
        .host
        .env
        .config_home()
        .join("pohunek")
        .join("agents");
    let preset = agents_dir.join("rights-closed-preset.toml");
    fs::write(&preset, "[preset]\nparent = \"rights-closed\"\n").expect("write the preset");
    fs::set_permissions(&preset, fs::Permissions::from_mode(0o600)).expect("keep it private");
    let from_preset = scenario.spawn("rights-closed-preset", "closed-preset", None);
    let refused = spawn_inside(&scenario, &from_preset, AGENT_PROFILE, "")
        .expect_err("a preset of a closed profile cannot spawn");
    assert_denied(&refused, "spawn_profile_not_allowed");
    scenario.add_profile("rights-manager", "owner_equivalent = true");
    let plain = scenario.spawn(AGENT_PROFILE, "plain", None);
    let escalate = spawn_inside(&scenario, &plain, "rights-manager", "")
        .expect_err("a session without a list cannot launch an owner-equivalent profile");
    assert_denied(&escalate, "spawn_profile_not_allowed");
    scenario.add_profile(
        "rights-lead-manager",
        &format!("spawn_profiles = [\"rights-manager\", \"{AGENT_PROFILE}\"]"),
    );
    let lead_manager = scenario.spawn("rights-lead-manager", "lead-manager", None);
    spawn_inside(&scenario, &lead_manager, "rights-manager", "")
        .expect("a list that names the profile launches it");

    // A table the daemon cannot read grants nothing and does not load.
    scenario.add_profile("rights-bad", "owner_equivalent = \"yes\"");
    let (code, bad) = scenario
        .host
        .json(&["session", "new", "--agent", "rights-bad"]);
    assert_ne!(code, 0, "{bad}");
    assert!(bad.to_string().contains("invalid_profile"), "{bad}");
    scenario.finish();
}

/// Row 19: a profile with `owner_equivalent` gives its session the owner's
/// rights, and a profile without it does not.
#[test]
fn an_owner_equivalent_profile_acts_like_the_owner() {
    let scenario = Scenario::start();
    scenario.add_profile("rights-manager", "owner_equivalent = true");
    let manager = scenario.spawn("rights-manager", "manager", None);
    let plain = scenario.spawn(AGENT_PROFILE, "plain", None);
    let w1 = scenario.spawn(AGENT_PROFILE, "worker-one", None);
    let w2 = scenario.spawn(AGENT_PROFILE, "worker-two", None);

    // The control: a session without the flag cannot reach a non-descendant.
    let refused = scenario.inside(&plain, &format!("session stop {w1} --json"));
    assert_denied(&refused, "not_descendant");
    assert!(scenario.is_live(&w1));

    let stop = scenario.inside(&manager, &format!("session stop {w2} --json"));
    assert_eq!(stop.0, 0, "{}", stop.1);
    poll_until("the worker to stop", || {
        (!scenario.is_live(&w2)).then_some(())
    });
    // The same profile spawns under the caller's own session and may adopt.
    let adopt = scenario.inside(&manager, &format!("session adopt {w1} {manager} --json"));
    assert_eq!(adopt.0, 0, "{}", adopt.1);
    assert_eq!(scenario.parent_of(&w1).as_deref(), Some(manager.as_str()));
    scenario.finish();
}

/// A session cannot rewrite the profile files its rights are read from, and
/// the rights it was launched with only narrow while it runs.
#[test]
fn a_session_cannot_rewrite_the_profiles_its_rights_come_from() {
    let scenario = Scenario::start();
    scenario.add_profile("rights-manager", "owner_equivalent = true");
    let plain = scenario.spawn(AGENT_PROFILE, "plain", None);
    let sibling = scenario.spawn(AGENT_PROFILE, "sibling", None);
    let before = scenario.digest_of(AGENT_PROFILE);

    // Re-pointing its own profile at the manager profile would give the
    // session owner rights on its next connection.
    let replace = scenario.inside(
        &plain,
        &format!(
            "plugin profile create {AGENT_PROFILE} --preset-of rights-manager --replace {before} --json"
        ),
    );
    assert_denied(&replace, "owner_only");
    let create = scenario.inside(
        &plain,
        "plugin profile create rights-evil --preset-of rights-manager --json",
    );
    assert_denied(&create, "owner_only");
    let remove = scenario.inside(
        &plain,
        &format!("plugin profile rm {AGENT_PROFILE} --digest {before} --json"),
    );
    assert_denied(&remove, "owner_only");
    assert_eq!(scenario.digest_of(AGENT_PROFILE), before);
    let still = scenario.inside(&plain, &format!("session stop {sibling} --json"));
    assert_denied(&still, "not_descendant");
    assert!(scenario.is_live(&sibling));

    // The owner widening a profile does not widen a session that runs it.
    let narrow = scenario.spawn(AGENT_PROFILE, "narrow", None);
    let base = fs::read_to_string(scenario.profile_path(AGENT_PROFILE)).expect("read the profile");
    fs::write(
        scenario.profile_path(AGENT_PROFILE),
        format!("{base}\n[rights]\nowner_equivalent = true\n"),
    )
    .expect("widen the profile");
    let widened = scenario.inside(&narrow, &format!("session stop {sibling} --json"));
    assert_denied(&widened, "not_descendant");
    fs::write(scenario.profile_path(AGENT_PROFILE), base).expect("restore the profile");

    // Narrowing it takes effect: a manager whose profile file stops granting
    // owner rights loses them, and so does one whose file cannot be read.
    let manager = scenario.spawn("rights-manager", "manager", None);
    let reach = scenario.inside(&manager, &format!("session stop {sibling} --json"));
    assert_eq!(reach.0, 0, "{}", reach.1);
    poll_until("the sibling to stop", || {
        (!scenario.is_live(&sibling)).then_some(())
    });
    let victim = scenario.spawn(AGENT_PROFILE, "victim", None);
    let path = scenario.profile_path("rights-manager");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).expect("hide the profile");
    // The guard restores the profile on every exit path, so a panic in the
    // exchange below cannot leave it unreadable for the fixture cleanup.
    let profile_mode = pohunek_test_support::fs::ModeRestoreOnDrop::new(&path);
    let lost = scenario.inside(&manager, &format!("session stop {victim} --json"));
    assert_denied(&lost, "not_descendant");
    drop(profile_mode);
    scenario.finish();
}

/// `--replace` keeps the `[rights]` table of the profile it replaces, and a
/// preset cannot replace a profile that has one.
#[test]
fn a_replaced_profile_keeps_its_rights_table() {
    let scenario = Scenario::start();
    let path = scenario.profile_path("rights-kept");
    fs::write(
        &path,
        "base = \"shell\"\n\n[rights]\nowner_equivalent = true\nspawn_profiles = []\n",
    )
    .expect("write the profile");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("keep it private");
    let digest = scenario.digest_of("rights-kept");

    let (code, replaced) = scenario.host.json(&[
        "plugin",
        "profile",
        "create",
        "rights-kept",
        "--base",
        "shell",
        "--replace",
        &digest,
    ]);
    assert_eq!(code, 0, "{replaced}");
    let text = fs::read_to_string(&path).expect("read the profile");
    assert!(text.contains("owner_equivalent = true"), "{text}");
    assert!(text.contains("spawn_profiles = []"), "{text}");

    let digest = scenario.digest_of("rights-kept");
    let (code, refused) = scenario.host.json(&[
        "plugin",
        "profile",
        "create",
        "rights-kept",
        "--preset-of",
        AGENT_PROFILE,
        "--replace",
        &digest,
    ]);
    assert_ne!(code, 0, "{refused}");
    assert_eq!(
        refused["err"]["code"], "package_profile_unusable",
        "{refused}"
    );
    assert_eq!(fs::read_to_string(&path).expect("read the profile"), text);
    scenario.finish();
}

/// An owner-equivalent profile keeps its spawn list, and a resume launches a
/// profile only when the list names it.
#[test]
fn an_owner_equivalent_manager_still_honours_its_spawn_list() {
    let scenario = Scenario::start();
    scenario.add_profile(
        "rights-listed-manager",
        &format!("owner_equivalent = true\nspawn_profiles = [\"{AGENT_PROFILE}\"]"),
    );
    scenario.add_profile(
        "rights-lead",
        &format!("spawn_profiles = [\"{AGENT_PROFILE}\"]"),
    );
    let manager = scenario.spawn("rights-listed-manager", "manager", None);
    let lead = scenario.spawn("rights-lead", "lead", None);
    let other = scenario.spawn(AGENT_PROFILE, "other", None);

    spawn_inside(&scenario, &manager, AGENT_PROFILE, "").expect("a listed profile is launched");
    let refused = spawn_inside(&scenario, &manager, SHELL_PROFILE, "")
        .expect_err("a profile off the list is refused");
    assert_denied(&refused, "spawn_profile_not_allowed");
    // The owner rights stay: the manager reaches a session it did not spawn.
    let stop = scenario.inside(&manager, &format!("session stop {other} --json"));
    assert_eq!(stop.0, 0, "{}", stop.1);

    // A resume relaunches the stopped session's profile, so it needs the list.
    let shell = scenario.spawn(SHELL_PROFILE, "shell", Some(&lead));
    scenario.host.stop_session(&shell);
    let resume = scenario.inside(&lead, &format!("session resume {shell} --json"));
    assert_denied(&resume, "spawn_profile_not_allowed");
    scenario.finish();
}

/// A tiny socket driver run inside a session PTY: it sends one prebuilt
/// request line to the daemon socket and prints what came back.
const SOCKET_DRIVER: &str = r#"
import socket, sys

socket_path, line_path = sys.argv[1], sys.argv[2]
with open(line_path) as handle:
    line = handle.readline()
sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
sock.settimeout(3)
sock.connect(socket_path)
sock.sendall(line.encode())
buf = b""
try:
    while b"\n" not in buf:
        chunk = sock.recv(65536)
        if not chunk:
            break
        buf += chunk
except socket.timeout:
    # An accepted attach prelude answers nothing: the connection becomes the
    # raw attach stream, and the first bytes are screen, not a reply.
    pass
sock.close()
sys.stdout.buffer.write(buf)
"#;

fn daemon_socket(scenario: &Scenario) -> PathBuf {
    scenario.host.env.runtime_dir().join("pohunek/daemon.sock")
}

/// The protocol version range every request in this module declares.
fn version_range() -> Value {
    serde_json::json!({
        "minimum": protocol::MIN_PROTOCOL_VERSION,
        "maximum": protocol::PROTOCOL_VERSION,
    })
}

/// One `session.attach` mint request for `session_id`.
fn attach_request(session_id: &str) -> String {
    serde_json::json!({
        "v": version_range(),
        "id": "rights-mint",
        "method": protocol::method::SESSION_ATTACH,
        "params": {"session_id": session_id},
    })
    .to_string()
}

/// One `session.detach` request for `stream_id`. Every detach here carries the
/// same request id, so two replies can be compared byte for byte.
fn detach_request(stream_id: &str) -> String {
    serde_json::json!({
        "v": version_range(),
        "id": "rights-detach",
        "method": protocol::method::SESSION_DETACH,
        "params": {"stream_id": stream_id},
    })
    .to_string()
}

/// One `session.claim_ownership` request for `stream_id`. Every claim here
/// carries the same request id, so two replies can be compared byte for byte.
fn claim_request(stream_id: &str) -> String {
    serde_json::json!({
        "v": version_range(),
        "id": "rights-claim",
        "method": protocol::method::SESSION_CLAIM_OWNERSHIP,
        "params": {"stream_id": stream_id},
    })
    .to_string()
}

/// One raw attach prelude for `stream_id`.
fn attach_prelude(stream_id: &str) -> String {
    serde_json::json!({"attach": stream_id}).to_string()
}

/// Sends one request line from the test process, which the daemon sees as the
/// owner, and returns the parsed reply.
fn owner_request(scenario: &Scenario, line: &str) -> Value {
    use std::io::BufRead as _;
    let mut stream = UnixStream::connect(daemon_socket(scenario)).expect("connect to the daemon");
    writeln!(stream, "{line}").expect("send the control line");
    let mut reply = String::new();
    std::io::BufReader::new(stream)
        .read_line(&mut reply)
        .expect("read the control reply");
    serde_json::from_str(&reply).unwrap_or_else(|err| panic!("reply is not JSON ({err}): {reply}"))
}

/// Mints one attach token for `session_id` from the owner (the test process).
fn mint_token(scenario: &Scenario, session_id: &str) -> String {
    let reply = owner_request(scenario, &attach_request(session_id));
    reply["ok"]["stream_id"]
        .as_str()
        .unwrap_or_else(|| panic!("mint reply for {session_id} carries no stream id: {reply}"))
        .to_owned()
}

/// Redeems `stream_id` from the test process (the owner) and holds the raw
/// stream open: dropping the returned stream ends the attach.
fn owner_redeem(scenario: &Scenario, stream_id: &str) -> UnixStream {
    let mut stream = UnixStream::connect(daemon_socket(scenario)).expect("connect to the daemon");
    writeln!(stream, "{}", attach_prelude(stream_id)).expect("send the attach prelude");
    stream
}

/// Sends `line` over a real socket from inside `session` and returns what the
/// driver read: the reply line, or the first screen bytes of an accepted
/// attach.
///
/// The driver is not the `pohunek` CLI, so `inside` (which prefixes the CLI)
/// cannot run it; the line goes through `send` with a `run:` prefix instead,
/// which the agent executes in a child shell inside the session PTY tree.
fn session_exchange(scenario: &Scenario, session: &str, line: &str) -> String {
    let driver = scenario.results.join("socket-driver.py");
    fs::write(&driver, SOCKET_DRIVER).expect("write the socket driver");
    let number = scenario.next_result.get();
    scenario.next_result.set(number + 1);
    let line_file = scenario.results.join(format!("{number}.line"));
    fs::write(&line_file, format!("{line}\n")).expect("write the driver request line");
    let result = scenario.results.join(format!("{number}.txt"));
    let command = format!(
        "python3 {} {} {} >{} 2>&1; echo rc=$? >>{}",
        driver.display(),
        daemon_socket(scenario).display(),
        line_file.display(),
        result.display(),
        result.display()
    );
    scenario.send(session, &format!("run:{command}"));
    let (code, output) = read_result(&result);
    assert_eq!(code, 0, "the socket driver failed: {output}");
    output
}

fn assert_stream_listed(scenario: &Scenario, session: &str, stream_id: &str) {
    poll_until("the stream to be listed", || {
        scenario.state(session)["attach_ownership"]["clients"]
            .as_array()
            .is_some_and(|clients| clients.iter().any(|c| c["stream_id"] == stream_id))
            .then_some(())
    });
}

/// Rows 1, 2, 3, 4, 5, 6, 7 and 17 of #2809: `session.detach` is
/// rights-checked against the stream's session, a refused detach is
/// indistinguishable from an unknown stream and leaves the stream live, and a
/// caller inside the tree (or the owner) still detaches.
#[test]
fn a_session_cannot_detach_a_stream_outside_its_tree() {
    let scenario = Scenario::start();
    let manager = scenario.spawn(AGENT_PROFILE, "manager", None);
    let w1 = scenario.spawn(AGENT_PROFILE, "worker-one", Some(&manager));
    let w2 = scenario.spawn(AGENT_PROFILE, "worker-two", Some(&manager));

    // Row 17: the stream a session sees in inspect carries the real id.
    let sibling = mint_token(&scenario, &w2);
    let held_sibling = owner_redeem(&scenario, &sibling);
    assert_stream_listed(&scenario, &w2, &sibling);

    // Row 1: a sibling's stream is refused, and it must stay live.
    let refused = session_exchange(&scenario, &w1, &detach_request(&sibling));
    assert!(refused.contains("\"detached\":false"), "{refused}");
    assert_stream_listed(&scenario, &w2, &sibling);
    // Row 2: an unknown id answers exactly the same line, so the refusal
    // reveals nothing about which ids exist.
    let unknown = session_exchange(
        &scenario,
        &w1,
        &detach_request("a-00000000000000000000000000000000"),
    );
    assert_eq!(refused, unknown);
    assert_stream_listed(&scenario, &w2, &sibling);

    // Row 3: a descendant's stream detaches from its ancestor.
    let w1a = scenario.spawn(AGENT_PROFILE, "worker-one-child", Some(&w1));
    let child = mint_token(&scenario, &w1a);
    let held_child = owner_redeem(&scenario, &child);
    assert_stream_listed(&scenario, &w1a, &child);
    let child_detached = session_exchange(&scenario, &w1, &detach_request(&child));
    assert!(
        child_detached.contains("\"detached\":true"),
        "{child_detached}"
    );
    drop(held_child);

    // Row 4: a session detaches its own stream (the detach self exception).
    let own = mint_token(&scenario, &w1);
    let held_own = owner_redeem(&scenario, &own);
    assert_stream_listed(&scenario, &w1, &own);
    let own_detached = session_exchange(&scenario, &w1, &detach_request(&own));
    assert!(own_detached.contains("\"detached\":true"), "{own_detached}");
    drop(held_own);

    // Row 5: an ancestor detaches a descendant's stream.
    let descendant = mint_token(&scenario, &w1);
    let held_descendant = owner_redeem(&scenario, &descendant);
    assert_stream_listed(&scenario, &w1, &descendant);
    let manager_detached = session_exchange(&scenario, &manager, &detach_request(&descendant));
    assert!(
        manager_detached.contains("\"detached\":true"),
        "{manager_detached}"
    );
    drop(held_descendant);

    // Row 6: the owner detaches any stream it can name.
    let owner_stream = mint_token(&scenario, &w2);
    let held_owner = owner_redeem(&scenario, &owner_stream);
    assert_stream_listed(&scenario, &w2, &owner_stream);
    let owner_detached = owner_request(&scenario, &detach_request(&owner_stream));
    assert_eq!(owner_detached["ok"]["detached"], Value::Bool(true));
    drop(held_owner);

    // Row 7: a session cannot detach its parent's stream either; a parent is
    // input-only, so the stream survives the attempt.
    let parent = mint_token(&scenario, &manager);
    let held_parent = owner_redeem(&scenario, &parent);
    assert_stream_listed(&scenario, &manager, &parent);
    let parent_refused = session_exchange(&scenario, &w1, &detach_request(&parent));
    assert!(
        parent_refused.contains("\"detached\":false"),
        "{parent_refused}"
    );
    assert_stream_listed(&scenario, &manager, &parent);
    drop(held_parent);

    // Both refusals are audited under their own kind, and no audit line
    // carries a stream id.
    poll_until("the audit lines of the refused detaches", || {
        (scenario
            .refusals()
            .iter()
            .filter(|line| line.contains("session.detach"))
            .count()
            >= 2)
            .then_some(())
    });
    let lines = scenario.refusals();
    assert!(
        lines
            .iter()
            .all(|line| line.contains("not_descendant") && !line.contains(&sibling)),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .all(|line| !line.contains(&parent) && !line.contains(&child)),
        "{lines:?}"
    );
    drop(held_sibling);
    scenario.finish();
}

/// The self-target exception covers `session.claim_ownership` the way it covers
/// `session.detach`: a session that runs its own attach client can make that
/// stream the owner, while a sibling claiming the same stream is refused and
/// the refusal is shaped exactly like the unknown-id answer. (#2911, review
/// finding `claim-rights-not-own-detach-mirror`)
#[test]
fn a_session_claims_ownership_of_its_own_stream() {
    let scenario = Scenario::start();
    let manager = scenario.spawn(AGENT_PROFILE, "manager", None);
    let w1 = scenario.spawn(AGENT_PROFILE, "worker-one", Some(&manager));
    let w2 = scenario.spawn(AGENT_PROFILE, "worker-two", Some(&manager));

    let stream = mint_token(&scenario, &w1);
    let held = owner_redeem(&scenario, &stream);
    assert_stream_listed(&scenario, &w1, &stream);

    // A sibling cannot claim the stream, and the refusal reveals nothing about
    // which stream ids exist.
    let refused = session_exchange(&scenario, &w2, &claim_request(&stream));
    assert!(refused.contains("\"is_owner\":false"), "{refused}");
    let unknown = session_exchange(
        &scenario,
        &w2,
        &claim_request("a-00000000000000000000000000000000"),
    );
    assert_eq!(refused, unknown);
    assert_stream_listed(&scenario, &w1, &stream);

    // The session drives its own attach stream, so it may claim it.
    let own = session_exchange(&scenario, &w1, &claim_request(&stream));
    assert!(own.contains("\"is_owner\":true"), "{own}");
    assert_stream_listed(&scenario, &w1, &stream);

    drop(held);
    scenario.finish();
}

/// Rows 9, 10, 11, 12, 13 and 14 of #2809: the attach prelude is
/// rights-checked against the token's session, a refused redeem answers
/// `session_right_denied` without consuming the token, and a redeemer inside
/// the tree (or the owner) still opens the stream.
#[test]
fn a_session_cannot_redeem_an_attach_token_outside_its_tree() {
    let scenario = Scenario::start();
    let manager = scenario.spawn(AGENT_PROFILE, "manager", None);
    let w1 = scenario.spawn(AGENT_PROFILE, "worker-one", Some(&manager));
    let w2 = scenario.spawn(AGENT_PROFILE, "worker-two", Some(&manager));

    // Row 9: a sibling's token is refused, typed, with the denial reason.
    let sibling = mint_token(&scenario, &w2);
    let refused = session_exchange(&scenario, &w1, &attach_prelude(&sibling));
    assert!(refused.contains("session_right_denied"), "{refused}");
    assert!(refused.contains("reason=not_descendant"), "{refused}");
    // Row 10: the token survived the refusal, so the owner can redeem it.
    let held = owner_redeem(&scenario, &sibling);
    assert_stream_listed(&scenario, &w2, &sibling);
    drop(held);
    // The owner's redeem consumed the one-shot token.
    let spent = owner_request(&scenario, &attach_prelude(&sibling));
    assert_eq!(spent["err"]["code"], "attach_not_found");

    // Row 11: a descendant's token opens from its ancestor.
    let w1a = scenario.spawn(AGENT_PROFILE, "worker-one-child", Some(&w1));
    let child = mint_token(&scenario, &w1a);
    let child_opened = session_exchange(&scenario, &w1, &attach_prelude(&child));
    assert!(!child_opened.contains("\"err\""), "{child_opened}");

    // Row 12: a session's own token opens from inside itself (the attach self
    // exemption).
    let own = mint_token(&scenario, &w1);
    let own_opened = session_exchange(&scenario, &w1, &attach_prelude(&own));
    assert!(!own_opened.contains("\"err\""), "{own_opened}");

    // Row 13: an unknown token keeps the existing typed refusal.
    let not_found = session_exchange(
        &scenario,
        &w1,
        &attach_prelude("a-00000000000000000000000000000000"),
    );
    assert!(not_found.contains("attach_not_found"), "{not_found}");

    // Row 14: a parent's token is refused like a sibling's, and survives.
    let parent = mint_token(&scenario, &manager);
    let parent_refused = session_exchange(&scenario, &w1, &attach_prelude(&parent));
    assert!(
        parent_refused.contains("session_right_denied"),
        "{parent_refused}"
    );
    let held_parent = owner_redeem(&scenario, &parent);
    assert_stream_listed(&scenario, &manager, &parent);
    drop(held_parent);

    // Both refusals are audited as refused attach streams, and no audit line
    // carries a stream id.
    poll_until("the audit lines of the refused redeems", || {
        (scenario
            .refusals()
            .iter()
            .filter(|line| line.contains("attach.stream"))
            .count()
            >= 2)
            .then_some(())
    });
    let lines = scenario.refusals();
    assert!(
        lines
            .iter()
            .all(|line| line.contains("not_descendant") && !line.contains(&sibling)),
        "{lines:?}"
    );
    assert!(
        lines.iter().all(|line| !line.contains(&parent)),
        "{lines:?}"
    );
    scenario.finish();
}

/// Row 18 of #2809, the expired half of row 13: an expired token is not a
/// pending stream, so an out-of-tree caller gets the typed token error and
/// never a rights refusal that would treat the dead id as a live one.
#[test]
fn an_expired_attach_token_is_not_a_rights_refusal() {
    let scenario = Scenario::start();
    let manager = scenario.spawn(AGENT_PROFILE, "manager", None);
    let w1 = scenario.spawn(AGENT_PROFILE, "worker-one", Some(&manager));
    let w2 = scenario.spawn(AGENT_PROFILE, "worker-two", Some(&manager));

    // The daemon's default attach token TTL is 10 s, so waiting past it leaves
    // the token expired but still in the pending map when the prelude arrives.
    // The TTL is wall-clock inside the spawned daemon, which a paused clock
    // cannot move, and no seam shortens it for this scenario, so the wait for
    // the behaviour under test cannot be avoided or made virtual here.
    let expired = mint_token(&scenario, &w2);
    // timing-allowed: #2809 waits out the spawned daemon's 10 s attach token ttl
    std::thread::sleep(std::time::Duration::from_secs(12));

    let reply = session_exchange(&scenario, &w1, &attach_prelude(&expired));
    assert!(
        reply.contains("attach_not_found") || reply.contains("attach_expired"),
        "{reply}"
    );
    assert!(!reply.contains("session_right_denied"), "{reply}");
    let lines = scenario.refusals();
    assert!(lines.is_empty(), "{lines:?}");
    scenario.finish();
}

/// Row 15 of #2809: minted stream ids carry OS entropy, not a counter, so a
/// caller that saw one id cannot predict or enumerate the next.
#[test]
fn minted_attach_stream_ids_are_unguessable() {
    let scenario = Scenario::start();
    let session = scenario.spawn(AGENT_PROFILE, "worker", None);

    let ids: Vec<String> = (0..4).map(|_| mint_token(&scenario, &session)).collect();
    for id in &ids {
        let hex = id
            .strip_prefix("a-")
            .unwrap_or_else(|| panic!("{id} carries no a- prefix"));
        assert_eq!(hex.len(), 32, "{id}");
        assert!(
            hex.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "{id}"
        );
    }
    let unique: std::collections::BTreeSet<&String> = ids.iter().collect();
    assert_eq!(unique.len(), ids.len(), "{ids:?}");
    scenario.finish();
}

/// Methods that change host state beyond one session: a session whose profile
/// limits its rights is refused.
const HOST_MUTATING_METHODS: &[&str] = &[
    "package.install",
    "package.link",
    "package.set_enabled",
    "package.select",
    "package.uninstall",
    "plugin.index.apply",
    "integration.install",
    "integration.uninstall",
    "command.run",
    "project.add",
    "project.rename",
    "project.remove",
    "assistant.materialize",
];

/// Methods only the owner calls, from a terminal outside every session.
const OWNER_TERMINAL_METHODS: &[&str] = &["project.answer_hooks", "sandbox.login.add"];
/// Methods a session calls for itself alone, limited or not: a request that
/// names no session, or another one, is refused.
const OWN_SESSION_METHODS: &[&str] = &["session.move", "session.move_cancel"];
/// Methods every session is refused, limited or not.
const OWNER_ONLY_METHODS: &[&str] = &[
    "session.adopt",
    "package.bind_profile",
    "package.create_profile",
    "package.create_preset",
    "package.remove_profile",
    "package.setup_resolve",
    "session.take_back",
    "session.keep",
    "session.take_over",
    "move.allow_target",
    "move.allow_source",
    "project.hook_scripts",
    "project.set_sandbox",
    "sandbox.setup",
    "sandbox.take",
    "sandbox.login.list",
    "sandbox.login.remove",
    "session.remove_discarding_work",
];

/// Methods the caller's profile limits do not refuse: reads, methods bound to
/// a target session or to the caller's own tree, `session.new` with its spawn
/// list, the reports of session hooks and the calls of a peer daemon.
const OTHER_METHODS: &[&str] = &[
    "move.peers",
    "session.prepared",
    "handover.check",
    "handover.open",
    "handover.prepare",
    "handover.prepare_complete",
    "handover.prepare_drop",
    "handover.stage",
    "handover.commit",
    "handover.resolve",
    "handover.supersede",
    "daemon.health",
    "daemon.doctor",
    "subscribe",
    "session.new",
    "session.list",
    "session.inspect",
    "session.stop",
    "session.resume",
    "session.remove",
    "session.remove_accepting_unconfirmed",
    "session.remove_tree",
    "session.loss_groups",
    "session.attach",
    "session.claim_ownership",
    "session.detach",
    "session.resize",
    "session.input",
    "session.screen",
    "session.detection",
    "session.output",
    "session.search",
    "session.read",
    "session.wait",
    "session.wait_turn",
    "session.report_native_id",
    "session.report_agent",
    "session.release_agent",
    "session.set_metadata",
    "session.rename",
    "session.diff",
    "session.retention.sweep",
    "sandbox.status",
    "integration.status",
    "integration.doctor",
    "host.inspect",
    "host.governance.inspect",
    "host.discover",
    "host.resolve",
    "notification.create",
    "notification.list",
    "project.list",
    "project.show",
    "project.prompt",
    "project.action",
    "project.actions",
    "project.candidates",
    "worktree.remove",
    "package.list",
    "package.inspect",
    "package.doctor",
];

/// Reads `<socket> <lines file>` and prints one reply line per request line,
/// each over its own connection.
const BATCH_DRIVER: &str = r#"
import socket, sys

socket_path, lines_path = sys.argv[1], sys.argv[2]
with open(lines_path) as handle:
    lines = handle.readlines()
for line in lines:
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.settimeout(60)
    sock.connect(socket_path)
    sock.sendall(line.encode())
    buf = b""
    while b"\n" not in buf:
        chunk = sock.recv(65536)
        if not chunk:
            break
        buf += chunk
    sock.close()
    sys.stdout.buffer.write(buf.split(b"\n")[0] + b"\n")
"#;

/// Sends one request per method from inside `session` and returns each error
/// code and message, empty for a success.
///
/// The params are a bare number, which no method that changes anything
/// accepts: a request the rights layer lets through ends in its params error.
fn call_from_inside(
    scenario: &Scenario,
    session: &str,
    methods: &[&str],
) -> Vec<(String, String, String)> {
    let calls: Vec<(&str, Value)> = methods
        .iter()
        .map(|method| (*method, Value::from(5)))
        .collect();
    send_from_inside(scenario, session, &calls)
}

/// Sends every call from inside `session`, in order, and returns each method
/// with the error code and message of its reply, empty when it succeeded.
fn send_from_inside(
    scenario: &Scenario,
    session: &str,
    calls: &[(&str, Value)],
) -> Vec<(String, String, String)> {
    let driver = scenario.results.join("batch-driver.py");
    fs::write(&driver, BATCH_DRIVER).expect("write the batch driver");
    let number = scenario.next_result.get();
    scenario.next_result.set(number + 1);
    let requests: Vec<String> = calls
        .iter()
        .map(|(method, params)| {
            serde_json::json!({
                "v": version_range(),
                "id": "rights-batch",
                "method": method,
                "params": params,
            })
            .to_string()
        })
        .collect();
    let lines_file = scenario.results.join(format!("{number}.lines"));
    fs::write(&lines_file, requests.join("\n") + "\n").expect("write the requests");
    let result = scenario.results.join(format!("{number}.txt"));
    let command = format!(
        "python3 {} {} {} >{} 2>&1; echo rc=$? >>{}",
        driver.display(),
        daemon_socket(scenario).display(),
        lines_file.display(),
        result.display(),
        result.display()
    );
    scenario.send(session, &format!("run:{command}"));
    let (code, output) = read_result(&result);
    assert_eq!(code, 0, "the batch driver failed: {output}");
    let replies: Vec<&str> = output.lines().collect();
    assert_eq!(replies.len(), calls.len(), "{output}");
    calls
        .iter()
        .zip(replies)
        .map(|((method, _), reply)| {
            let reply: Value = serde_json::from_str(reply)
                .unwrap_or_else(|err| panic!("{method}: not JSON ({err}): {reply}"));
            let text = |key: &str| reply["err"][key].as_str().unwrap_or_default().to_owned();
            ((*method).to_owned(), text("code"), text("msg"))
        })
        .collect()
}

/// Every method of the protocol has a caller rule, and a session whose profile
/// limits its rights is refused exactly the host-mutating and owner-only ones.
#[test]
fn a_limited_session_is_refused_every_host_mutating_method() {
    let scenario = Scenario::start();
    scenario.add_profile(
        "rights-limited",
        &format!("spawn_profiles = [\"{AGENT_PROFILE}\"]"),
    );
    let limited = scenario.spawn("rights-limited", "limited", None);
    let methods: Vec<&str> = protocol::method::METHOD_SPECS
        .iter()
        .map(|spec| spec.name)
        .collect();
    for method in &methods {
        let listed = [
            HOST_MUTATING_METHODS,
            OWNER_TERMINAL_METHODS,
            OWNER_ONLY_METHODS,
            OWN_SESSION_METHODS,
            OTHER_METHODS,
        ]
        .iter()
        .filter(|list| list.contains(method))
        .count();
        assert_eq!(listed, 1, "{method} needs one expected caller rule here");
    }

    for (method, code, message) in call_from_inside(&scenario, &limited, &methods) {
        // A method the daemon holds no caller rule for is not served.
        assert_ne!(code, "method_not_found", "{method} has no caller rule");
        let expected = if HOST_MUTATING_METHODS.contains(&method.as_str()) {
            Some("reason=profile_limited")
        } else if OWNER_TERMINAL_METHODS.contains(&method.as_str()) {
            Some("reason=owner_terminal_only")
        } else if OWNER_ONLY_METHODS.contains(&method.as_str())
            || OWN_SESSION_METHODS.contains(&method.as_str())
        {
            Some("reason=owner_only")
        } else {
            None
        };
        if let Some(reason) = expected {
            assert_eq!(code, "session_right_denied", "{method}: {message}");
            assert!(message.contains(reason), "{method}: {message}");
        } else {
            assert!(!message.contains("profile_limited"), "{method}: {message}");
            assert!(!message.contains("owner_only"), "{method}: {message}");
        }
    }
    let audit = scenario.refusals();
    for method in HOST_MUTATING_METHODS {
        assert!(
            audit
                .iter()
                .any(|line| line.contains(method) && line.contains("profile_limited")),
            "{method} has no audit line: {audit:?}"
        );
    }

    // The CLI reports the same refusal and nothing changes on the host.
    let repo = repository(&scenario);
    let refused = scenario.inside(&limited, &format!("project add {repo} --json"));
    assert_denied(&refused, "profile_limited");
    let projects = scenario.host.ok(&["project", "list"]);
    assert_eq!(projects.as_array().map(Vec::len), Some(0), "{projects}");
    scenario.finish();
}

/// No session, limited or not and owner's shell included, gives or clears the
/// repository hook permission; the record stays and every refusal is audited. A
/// create by a session and one by the owner both say which scripts are off.
#[test]
fn only_the_owner_outside_every_session_changes_the_hook_permission() {
    let scenario = Scenario::start();
    scenario.add_profile(
        "rights-manager",
        &format!("owner_equivalent = true\nspawn_profiles = [\"{AGENT_PROFILE}\"]"),
    );
    let plain = scenario.spawn(AGENT_PROFILE, "plain", None);
    let manager = scenario.spawn("rights-manager", "manager", None);
    let shell = scenario.spawn(SHELL_PROFILE, "shell", None);

    let repo = repository(&scenario);
    let hooks = Path::new(&repo).join(".pohunek/hooks");
    fs::create_dir_all(&hooks).expect("create the hook directory");
    fs::write(hooks.join("session-start"), "#!/bin/sh\ntrue\n").expect("write the hook");
    let project = scenario.host.ok(&["project", "add", &repo])["id"]
        .as_str()
        .expect("project id")
        .to_owned();

    let by_session = scenario.inside(
        &plain,
        &format!("session new --agent {AGENT_PROFILE} --cwd {repo} --json"),
    );
    let line = "Repository scripts are off until you allow them: session-start.";
    assert_eq!(by_session.0, 0, "{}", by_session.1);
    assert!(by_session.1.contains(line), "{}", by_session.1);
    let by_owner = scenario
        .host
        .ok(&["session", "new", "--agent", AGENT_PROFILE, "--cwd", &repo]);
    assert!(by_owner.to_string().contains(line), "{by_owner}");

    // Sessions, an owner-equivalent one among them, and an owner's shell that
    // ask for the question by hand are not refused for an answer, and nothing
    // is recorded for them.
    let asking = serde_json::json!({
        "agent": AGENT_PROFILE,
        "cwd": repo,
        "cols": 80,
        "rows": 24,
        "ask_repo_hooks": true,
    });
    let shown = || scenario.host.ok(&["project", "hooks", &project])["scripts"].clone();
    let unanswered = shown();
    assert_eq!(unanswered[0]["state"], "new", "{unanswered}");
    for session in [&plain, &manager, &shell] {
        let replies = send_from_inside(&scenario, session, &[("session.new", asking.clone())]);
        assert_eq!(replies[0].1, "", "{replies:?}");
    }
    assert_eq!(shown(), unanswered);

    // A folder outside every project logs why its script stays off.
    let folder = scenario.host.env.root().join("plain-folder");
    fs::create_dir_all(folder.join(".pohunek/hooks")).expect("create the folder");
    fs::write(folder.join(".pohunek/hooks/session-start"), "true\n").expect("write the hook");
    scenario.host.ok(&[
        "session",
        "new",
        "--agent",
        AGENT_PROFILE,
        "--cwd",
        &folder.display().to_string(),
    ]);
    poll_until("the daemon logs the script that is off", || {
        let mut lines = Vec::new();
        collect_lines(
            scenario.host.env.root(),
            "repository hook is off",
            &mut lines,
        );
        lines
            .iter()
            .any(|line| line.contains("plain-folder"))
            .then_some(())
    });

    scenario.host.ok(&["project", "hooks", &project, "--yes"]);
    let before = shown();
    assert_eq!(before[0]["state"], "allowed", "{before}");
    // An owner's shell and an owner-equivalent session read the scripts and may
    // not answer; another session is refused the read already.
    for (session, reason) in [
        (&plain, "owner_only"),
        (&manager, "owner_terminal_only"),
        (&shell, "owner_terminal_only"),
    ] {
        let refused = scenario.inside(session, &format!("project hooks {project} --yes --json"));
        assert_denied(&refused, reason);
        assert_eq!(shown(), before);
    }
    for (method, code, message) in call_from_inside(&scenario, &shell, OWNER_TERMINAL_METHODS) {
        assert_eq!(code, "session_right_denied", "{method}: {message}");
        assert!(
            message.contains("reason=owner_terminal_only"),
            "{method}: {message}"
        );
    }
    let audit = scenario.refusals();
    for method in OWNER_TERMINAL_METHODS {
        assert!(
            audit
                .iter()
                .any(|line| line.contains(method) && line.contains("owner_terminal_only")),
            "{method} has no audit line: {audit:?}"
        );
    }
    scenario.finish();
}

/// A session whose profile sets no limit, an owner-equivalent session and the
/// owner keep the host-mutating methods.
#[test]
fn an_unlimited_session_keeps_the_host_mutating_methods() {
    let scenario = Scenario::start();
    scenario.add_profile(
        "rights-manager",
        &format!("owner_equivalent = true\nspawn_profiles = [\"{AGENT_PROFILE}\"]"),
    );
    let plain = scenario.spawn(AGENT_PROFILE, "plain", None);
    let manager = scenario.spawn("rights-manager", "manager", None);
    for session in [&plain, &manager] {
        for (method, code, message) in call_from_inside(&scenario, session, HOST_MUTATING_METHODS) {
            assert_ne!(code, "session_right_denied", "{method}: {message}");
        }
    }
    let owner = owner_request(
        &scenario,
        &serde_json::json!({
            "v": version_range(), "id": "rights-owner",
            "method": "package.select", "params": 5,
        })
        .to_string(),
    );
    assert_ne!(owner["err"]["code"], "session_right_denied", "{owner}");

    // The two changes onboarding applies from inside its session.
    let repo = repository(&scenario);
    let added = scenario.inside(
        &plain,
        &format!("project add {repo} --name onboarded --json"),
    );
    assert_eq!(added.0, 0, "{}", added.1);
    let hooks = scenario.inside(
        &plain,
        &format!("integration install --agent claude --profile {AGENT_PROFILE} --json"),
    );
    assert_eq!(hooks.0, 0, "{}", hooks.1);
    assert!(scenario.refusals().is_empty());
    scenario.finish();
}

/// A repository in the scenario environment with one commit.
fn repository(scenario: &Scenario) -> String {
    let repo = scenario.host.env.root().join("tree-repo");
    fs::create_dir_all(&repo).expect("create the repository directory");
    for args in [
        &["init", "--initial-branch=main"][..],
        &["commit", "--allow-empty", "-m", "initial"][..],
    ] {
        let output = pohunek_test_support::git::command()
            .args(args)
            .current_dir(&repo)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    repo.display().to_string()
}

/// Creates a session on its own worktree of `repo` and returns its id and the
/// worktree path.
fn spawn_on_branch(
    scenario: &Scenario,
    repo: &str,
    branch: &str,
    parent: Option<&str>,
) -> (String, String) {
    let id = scenario.spawn_at(
        AGENT_PROFILE,
        branch,
        parent,
        &["--repo", repo, "--branch", branch],
    );
    let state = scenario.state(&id);
    let path = state["worktree_path"]
        .as_str()
        .unwrap_or_else(|| panic!("{branch} has a worktree: {state}"))
        .to_owned();
    (id, path)
}

/// One `worktree.remove` request for `path`.
fn worktree_remove_request(path: &str) -> String {
    serde_json::json!({
        "v": version_range(), "id": "rights-worktree",
        "method": protocol::method::WORKTREE_REMOVE,
        "params": {"path": path},
    })
    .to_string()
}

/// Asserts that an audit line of `method` names `owner`.
fn assert_refusal_of(scenario: &Scenario, method: &str, owner: &str) {
    let audit = scenario.refusals();
    assert!(
        audit
            .iter()
            .any(|line| line.contains(method) && line.contains(owner)),
        "{method} names the owning session {owner}: {audit:?}"
    );
}

/// `worktree.remove` from inside a session reaches only the worktrees of that
/// session's descendants.
#[test]
fn a_session_removes_only_the_worktrees_of_its_own_tree() {
    let scenario = Scenario::start();
    let repo = repository(&scenario);
    let lead = scenario.spawn(AGENT_PROFILE, "lead", None);
    let (child, child_tree) = spawn_on_branch(&scenario, &repo, "child", Some(&lead));
    let (other, other_tree) = spawn_on_branch(&scenario, &repo, "other", None);

    // The caller's own worktree is in use while its session runs.
    let reply = session_exchange(&scenario, &child, &worktree_remove_request(&child_tree));
    assert!(reply.contains("worktree_in_use"), "{reply}");
    assert!(Path::new(&child_tree).exists(), "the worktree is kept");
    for id in [&child, &other] {
        scenario.host.stop_session(id);
    }

    let reply = session_exchange(&scenario, &lead, &worktree_remove_request(&other_tree));
    assert!(reply.contains("session_right_denied"), "{reply}");
    assert!(reply.contains("reason=not_descendant"), "{reply}");
    assert!(Path::new(&other_tree).exists(), "the worktree is kept");
    assert_refusal_of(&scenario, "worktree.remove", &other);

    let reply = session_exchange(&scenario, &lead, &worktree_remove_request(&child_tree));
    assert!(reply.contains("\"removed\":true"), "{reply}");
    assert!(!Path::new(&child_tree).exists());

    let owner = owner_request(&scenario, &worktree_remove_request(&other_tree));
    assert_eq!(owner["ok"]["removed"], true, "{owner}");
    scenario.finish();
}

/// A pruning `project.remove` from inside a session removes nothing while one
/// worktree of the project is owned or used by a session outside its tree.
#[test]
fn a_session_prunes_a_project_only_within_its_own_tree() {
    let scenario = Scenario::start();
    let repo = repository(&scenario);
    let lead = scenario.spawn(AGENT_PROFILE, "lead", None);
    let (child, child_tree) = spawn_on_branch(&scenario, &repo, "child", Some(&lead));
    let projects = scenario.host.ok(&["project", "list"]);
    let project = projects[0]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("the repository is a project: {projects}"))
        .to_owned();
    let prune = format!("project rm {project} --prune-worktrees --json");

    // A prune skips the caller's own worktree while its session runs, and
    // keeps the project for it.
    let skipped = scenario.inside(&child, &prune);
    assert_eq!(skipped.0, 0, "{}", skipped.1);
    let document: Value = serde_json::from_str(&skipped.1).expect("project rm JSON");
    assert_eq!(document["ok"]["removed"], false, "{document}");
    assert_eq!(document["ok"]["pruned_worktrees"], 0, "{document}");
    assert_eq!(
        document["ok"]["skipped_worktrees"],
        serde_json::json!([child]),
        "{document}"
    );
    assert!(Path::new(&child_tree).exists(), "the worktree is kept");

    let (other, other_tree) = spawn_on_branch(&scenario, &repo, "other", None);
    for id in [&child, &other] {
        scenario.host.stop_session(id);
    }
    let kept = |trees: &[&String]| {
        for tree in trees {
            assert!(Path::new(tree).exists(), "{tree} is kept");
        }
        let listed = scenario.host.ok(&["project", "list"]);
        assert_eq!(listed[0]["id"].as_str(), Some(project.as_str()), "{listed}");
    };

    // A worktree owned outside the tree.
    let refused = scenario.inside(&lead, &prune);
    assert_denied(&refused, "not_descendant");
    kept(&[&child_tree, &other_tree]);
    assert_refusal_of(&scenario, "project.remove", &other);

    // A worktree of the tree that a session outside it uses.
    let owner = owner_request(&scenario, &worktree_remove_request(&other_tree));
    assert_eq!(owner["ok"]["removed"], true, "{owner}");
    // A stopped session outside the tree whose agent moved into the child's
    // worktree. The process itself moves, so every process watcher scan reads
    // the same directory.
    let visitor = scenario.spawn(AGENT_PROFILE, "visitor", None);
    scenario.send(&visitor, &format!("cd:{child_tree}"));
    poll_until("the visitor to be associated with the worktree", || {
        (scenario.state(&visitor)["worktree_path"].as_str() == Some(child_tree.as_str()))
            .then_some(())
    });
    scenario.host.stop_session(&visitor);
    let refused = scenario.inside(&lead, &prune);
    assert_denied(&refused, "not_descendant");
    kept(&[&child_tree]);
    assert_refusal_of(&scenario, "project.remove", &visitor);
    let reply = session_exchange(&scenario, &lead, &worktree_remove_request(&child_tree));
    assert!(reply.contains("reason=not_descendant"), "{reply}");

    // Only the lead's own tree is left.
    scenario.host.ok(&["session", "rm", &visitor]);
    let pruned = scenario.inside(&lead, &prune);
    assert_eq!(pruned.0, 0, "{}", pruned.1);
    assert!(!Path::new(&child_tree).exists());
    scenario.finish();
}
