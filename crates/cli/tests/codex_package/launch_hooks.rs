//! The hooks the Codex package injects per launch, driven through a real Codex
//! (issue #2553, rows X2 and X3). The real-Codex tests need a `codex` on `PATH`
//! and the opt-in `POHUNEK_CODEX_E2E=1`, like the other tests of the file.

use std::fmt::Write as _;

use super::*;

/// The trust hash Codex derives for the command hook `command` of the event
/// `trust_event`: the SHA-256 of the canonical JSON of its normalized identity.
fn user_hook_trusted_hash(trust_event: &str, command: &str) -> String {
    use sha2::{Digest as _, Sha256};

    let identity = serde_json::json!({
        "event_name": trust_event,
        "hooks": [{
            "type": "command",
            "command": command,
            "timeout": 10,
            "async": false,
        }],
    });
    let digest = Sha256::digest(serde_json::to_vec(&identity).expect("serialize the identity"));
    format!("sha256:{digest:x}")
}

/// The arguments of the process `pid`, from its command line.
fn process_arguments(pid: u64) -> Vec<String> {
    fs::read(format!("/proc/{pid}/cmdline"))
        .expect("read the process command line")
        .split(|byte| *byte == 0)
        .filter(|argument| !argument.is_empty())
        .map(|argument| String::from_utf8_lossy(argument).into_owned())
        .collect()
}

/// The user's own hooks of a seeded Codex home.
struct UserHooks {
    /// The file both hooks append to.
    log: PathBuf,
    hooks_path: PathBuf,
    config_path: PathBuf,
}

/// Registers a `SessionStart` and a `Stop` hook in the fixture's `hooks.json`,
/// each appending its name to the returned log, and trusts both in `config.toml`.
fn seed_user_hooks(fixture: &Fixture) -> UserHooks {
    let log = fixture.harness.env.root().join("user-hooks.log");
    let start_command = format!("echo start >> '{}'", path_str(&log));
    let stop_command = format!("echo stop >> '{}'", path_str(&log));
    let hooks_path = fixture.codex_home.join("hooks.json");
    fs::write(
        &hooks_path,
        serde_json::json!({
            "hooks": {
                "SessionStart": [{ "hooks": [{
                    "type": "command", "command": start_command, "timeout": 10
                }] }],
                "Stop": [{ "hooks": [{
                    "type": "command", "command": stop_command, "timeout": 10
                }] }],
            }
        })
        .to_string(),
    )
    .expect("write the user's hooks.json");
    let config_path = fixture.codex_home.join("config.toml");
    let mut config = fs::read_to_string(&config_path).expect("config.toml");
    for (trust_event, command) in [("session_start", &start_command), ("stop", &stop_command)] {
        writeln!(
            config,
            "\n[hooks.state.\"{}:{trust_event}:0:0\"]\ntrusted_hash = \"{}\"",
            path_str(&hooks_path),
            user_hook_trusted_hash(trust_event, command)
        )
        .expect("append a trust record");
    }
    fs::write(&config_path, &config).expect("write the user's trust records");
    UserHooks {
        log,
        hooks_path,
        config_path,
    }
}

/// Binds the test profile to the fixture's Codex home with a recorder in front
/// of `PATH`, and returns the log the recorder appends to.
///
/// The injected hooks run `python3` with the hook action in
/// `POHUNEK_HOOK_ACTION`; a recording `python3` logs each action of an injected
/// hook that ran and then runs the real interpreter. The user's hooks do not
/// run it. With `corrupt_injected_stop_trust` a `codex` shim also flips the
/// first digit of the trusted hash of the injected `Stop` hook in the
/// `-c hooks=...` argument and fails to start when that argument has no such
/// hash, so the corrupted record is the only thing that differs from a normal
/// launch.
fn bind_recording_profile(fixture: &Fixture, corrupt_injected_stop_trust: bool) -> PathBuf {
    let actions = fixture.harness.env.root().join("hook-actions.log");
    let recorder_dir = fixture.harness.env.root().join("recorder");
    fs::create_dir_all(&recorder_dir).expect("create the recorder directory");
    let python = find_on_path("python3").expect("a python3 on PATH");
    write_executable(
        recorder_dir.join("python3"),
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$POHUNEK_HOOK_ACTION\" >> '{}'\nexec '{}' \"$@\"\n",
            path_str(&actions),
            path_str(&python)
        ),
    )
    .expect("write the recording interpreter");
    let mut program = String::new();
    if corrupt_injected_stop_trust {
        let real_codex = find_on_path("codex").expect("a codex on PATH");
        let shim = recorder_dir.join("corrupt-stop-trust.py");
        fs::write(
            &shim,
            r#"import os, re, sys

real, *args = sys.argv[1:]
pattern = re.compile(r'(:stop:0:0["\x27][^}]*?trusted_hash\s*=\s*["\x27]sha256:)([0-9a-f])', re.S)
flip = lambda match: match.group(1) + ("0" if match.group(2) != "0" else "1")
corrupted = 0
for index, argument in enumerate(args):
    if argument.startswith("hooks="):
        args[index], count = pattern.subn(flip, argument)
        corrupted += count
if any(argument.startswith("hooks=") for argument in args):
    if corrupted != 1:
        sys.exit(97)
    open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "shim-ran"), "w").close()
os.execv(real, [real] + args)
"#,
        )
        .expect("write the corrupting shim");
        write_executable(
            recorder_dir.join("codex"),
            format!(
                "#!/bin/sh\nexec '{}' -I '{}' '{}' \"$@\"\n",
                path_str(&python),
                path_str(&shim),
                path_str(&real_codex)
            ),
        )
        .expect("write the codex shim");
        program = format!("program = \"{}\"\n", path_str(&recorder_dir.join("codex")));
    }
    let path = std::env::var("PATH").expect("PATH");
    fixture.harness.profile(
        PROFILE,
        &format!(
            "base = \"codex\"\n{program}package = \"{PACKAGE_ID}\"\ndigest = \"{digest}\"\n\n[env]\nCODEX_HOME = \"{home}\"\nPATH = \"{recorder}:{path}\"\n",
            digest = fixture.digest.as_str(),
            home = path_str(&fixture.codex_home),
            recorder = path_str(&recorder_dir),
        ),
    );
    actions
}

/// The hooks the launch injects through `-c hooks=...` run, trusted, beside
/// the user's own hooks in the Codex home (issue #2553, rows X2 and X3, the
/// gate of the Codex slice).
///
/// The user's `hooks.json` registers a `SessionStart` and a `Stop` hook and
/// the user's `config.toml` holds their trust records. In an interactive
/// session the user's hooks and the injected ones each run, the injected ones
/// without a trust review, and neither the user's `hooks.json` nor the user's
/// trust records change by a byte: the injected hooks carry their own trust in
/// the override, and no hook, script or trust record lands in the config home.
/// A user hook that was not trusted would stay unrun, which this test would
/// report as a missing log line.
#[tokio::test]
#[ignore = "needs a real `codex` on PATH; run with POHUNEK_CODEX_E2E=1 and --ignored"]
#[expect(
    clippy::too_many_lines,
    reason = "one real-agent lifecycle proves the user's and the injected hooks across a turn and a resume"
)]
async fn a_real_codex_runs_the_users_trusted_hooks_beside_the_injected_ones() {
    require_real_codex();
    let fixture = Fixture::start().await;
    let UserHooks {
        log,
        hooks_path,
        config_path,
    } = seed_user_hooks(&fixture);
    let hooks_before = fs::read(&hooks_path).expect("read hooks.json");
    let config_before = fs::read(&config_path).expect("read config.toml");
    let actions = bind_recording_profile(&fixture, false);

    let launched = fixture.new_session("merge").await;
    let id = launched["id"].as_str().expect("session id").to_owned();
    fixture.wait_activity(&id, "idle").await;
    let pid = fixture.harness.json(&["session", "inspect", &id]).await.1["ok"]["pid"]
        .as_u64()
        .expect("the session process id");
    let argv = process_arguments(pid);
    let flag = argv
        .iter()
        .position(|argument| argument == "-c")
        .unwrap_or_else(|| panic!("the launch injects -c: {argv:?}"));
    assert!(argv[flag + 1].starts_with("hooks="), "{argv:?}");
    assert!(
        argv.iter().any(|argument| argument == NO_DAEMON),
        "{argv:?}"
    );
    assert!(
        !argv.iter().any(|argument| argument.contains("bypass")),
        "the trust of a cloned repository's hooks is never bypassed: {argv:?}"
    );

    fixture.input(&id, PROMPT).await;
    fixture
        .wait_screen_line(
            &id,
            &format!(
                "{}{}",
                responses_stub::FIRST_CHUNK,
                responses_stub::SECOND_CHUNK
            ),
        )
        .await;
    wait_until("the injected Stop hook ran", || async {
        fs::read_to_string(&actions)
            .unwrap_or_default()
            .lines()
            .any(|action| action == "stop")
            .then_some(())
    })
    .await;
    wait_until("the user's trusted hooks ran", || async {
        fs::read_to_string(&log)
            .unwrap_or_default()
            .contains("stop")
            .then_some(())
    })
    .await;
    let reported = wait_until("the injected SessionStart hook's reference", || async {
        let (code, inspected) = fixture.harness.json(&["session", "inspect", &id]).await;
        assert_eq!(code, 0, "{inspected}");
        inspected["ok"]["native_session_id"]
            .is_string()
            .then(|| inspected["ok"].clone())
    })
    .await;
    assert!(
        fixture
            .rollout_file(reported["native_session_id"].as_str().expect("reference"))
            .is_some(),
        "the reported conversation is the one Codex wrote: {reported}"
    );
    fixture.wait_activity(&id, "idle").await;
    let (_title, rows) = fixture.screen(&id).await;
    assert!(
        rows.iter()
            .all(|row| !row.to_lowercase().contains("untrusted")
                && !row.to_lowercase().contains("review hooks")),
        "no hook is held for a trust review: {rows:?}"
    );

    assert_eq!(
        fs::read_to_string(&log).expect("the user hook log"),
        "start\nstop\n",
        "each user hook ran once"
    );
    let ran = fs::read_to_string(&actions).expect("the injected hook actions");
    let count = |action: &str| ran.lines().filter(|line| *line == action).count();
    assert_eq!(
        count("session"),
        1,
        "the injected SessionStart ran once: {ran}"
    );
    assert_eq!(count("stop"), 1, "the injected Stop ran once: {ran}");
    assert!(
        count("model-request-pre") >= 1 && count("model-request-post") >= 1,
        "the asynchronous injected model-request hooks ran: {ran}"
    );
    assert_eq!(
        fs::read(&hooks_path).expect("read hooks.json"),
        hooks_before,
        "the launch leaves the user's hooks.json byte-identical"
    );
    // Codex appends its own `[tui]` bookkeeping to `config.toml`; everything
    // the user wrote, trust records included, stays byte-identical, and the
    // launch adds no record of its own.
    let config_after = fs::read(&config_path).expect("read config.toml");
    assert!(
        config_after.starts_with(&config_before),
        "the launch leaves the user's config.toml and trust records untouched: {}",
        String::from_utf8_lossy(&config_after)
    );
    assert!(
        !String::from_utf8_lossy(&config_after).contains("session-flags"),
        "no injected trust record lands in config.toml"
    );
    assert!(!fixture.codex_home.join("pohunek-agent-state.sh").exists());
    assert!(!fixture.codex_home.join("pohunek-agent-notify.sh").exists());

    // A resume carries the same override ahead of `resume <id>`: the rebuilt
    // private scripts and trust records run again, beside the user's hooks.
    let reference = reported["native_session_id"].clone();
    fixture.stop(&id).await;
    let (code, resumed) = fixture.harness.json(&["session", "resume", &id]).await;
    assert_eq!(code, 0, "{resumed}");
    fixture.wait_activity(&id, "idle").await;
    let resumed_pid = fixture.harness.json(&["session", "inspect", &id]).await.1["ok"]["pid"]
        .as_u64()
        .expect("the resumed process id");
    let resumed_argv = process_arguments(resumed_pid);
    let resume_at = resumed_argv
        .iter()
        .position(|argument| argument == "resume")
        .unwrap_or_else(|| panic!("the relaunch resumes the conversation: {resumed_argv:?}"));
    let override_at = resumed_argv
        .iter()
        .position(|argument| argument == "-c")
        .unwrap_or_else(|| panic!("the relaunch injects -c: {resumed_argv:?}"));
    assert!(override_at < resume_at, "{resumed_argv:?}");
    // Codex starts the session, and its SessionStart hooks run, with the first
    // prompt.
    fixture.input(&id, PROMPT).await;
    wait_until(
        "the injected and user SessionStart hooks ran again",
        || async {
            let ran = fs::read_to_string(&actions).unwrap_or_default();
            let user = fs::read_to_string(&log).unwrap_or_default();
            (ran.lines().filter(|line| *line == "session").count() == 2
                && user.lines().filter(|line| *line == "start").count() == 2)
                .then_some(())
        },
    )
    .await;
    let (code, inspected) = fixture.harness.json(&["session", "inspect", &id]).await;
    assert_eq!(code, 0, "{inspected}");
    assert_eq!(
        inspected["ok"]["native_session_id"], reference,
        "the resumed session keeps its conversation: {inspected}"
    );

    fixture.stop(&id).await;
    fixture.finish().await;
}

/// An injected hook whose trust record does not match its command is held
/// back and does not run (issue #2553, row X3 negative control).
///
/// The injected `Stop` hook's trusted hash is corrupted in the launch
/// arguments. Codex stops at its hook trust review for that one record, so the
/// hooks of the session-flags layer are judged by their trust records and not
/// run on the strength of the layer. A Codex release that started to trust that
/// layer by itself would show no review and run the corrupted `Stop` hook, and
/// fail this test.
#[tokio::test]
#[ignore = "needs a real `codex` on PATH; run with POHUNEK_CODEX_E2E=1 and --ignored"]
async fn a_real_codex_holds_back_an_injected_hook_with_a_corrupted_trust_record() {
    require_real_codex();
    let fixture = Fixture::start().await;
    seed_user_hooks(&fixture);
    let actions = bind_recording_profile(&fixture, true);

    let launched = fixture.new_session("merge").await;
    let id = launched["id"].as_str().expect("session id").to_owned();
    // Codex holds the session at a trust review for the one record that does
    // not match.
    let review = fixture.wait_screen_line(&id, "Hooks need review").await;
    assert!(
        review
            .iter()
            .any(|row| row.contains("1 hook is new or changed")),
        "exactly the corrupted record is held for review: {review:?}"
    );
    assert!(
        fixture
            .harness
            .env
            .root()
            .join("recorder/shim-ran")
            .exists(),
        "the launch went through the codex shim that corrupts the record"
    );
    let ran = fs::read_to_string(&actions).unwrap_or_default();
    assert!(
        ran.lines().all(|line| line != "stop"),
        "the injected Stop hook with a corrupted trust record must not run: {ran}"
    );

    fixture.stop(&id).await;
    fixture.finish().await;
}
