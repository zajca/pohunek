//! Printed commands that work as pasted, and waits that end.

// Rust guideline compliant 2026-06-26

use super::*;

/// Runs `command` to its end, and fails when it does not come.
fn ends(command: &mut std::process::Command) -> (String, Option<i32>) {
    let child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run the CLI");
    let pid = Pid::from_raw(i32::try_from(child.id()).expect("a pid"));
    let (ended, end) = channel();
    std::thread::spawn(move || ended.send(child.wait_with_output().expect("the CLI's output")));
    let Ok(output) = end.recv_timeout(HANG) else {
        kill(pid, Signal::SIGKILL).expect("stop the hanging CLI");
        panic!("the command did not end");
    };
    screen(&output)
}

/// A moved session whose other host its records name `peer`.
fn moved_to(state: &str, reason: Option<&str>, newer: bool, peer: &str) -> Value {
    let mut info = moved(state, reason, newer, "stopped");
    info["custody"]["peer"]["label"] = json!(peer);
    info
}

#[test]
fn an_inspect_of_another_host_names_that_host_in_every_command() {
    let listed = vec![moved_to(
        "superseded",
        Some("newer_work_here"),
        false,
        "desktop",
    )];
    let machines = Machines::new(
        Script::default(),
        Script {
            listed,
            ..Script::default()
        },
    );

    let (text, code) = ran(
        &machines,
        &["--host", TARGET, "session", "inspect", SESSION],
    );

    assert_eq!(code, Some(0), "{text}");
    assert!(
        text.contains(
            "fix-login runs on desktop, which does not have all of its work. The rest is \
             on mac-mini, stopped and kept.\n\
             \x20 keep this one: on mac-mini, run: pohunek session take-back fix-login   (the \
             copy on desktop is stopped and kept)\n"
        ),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "\x20 drop this one: pohunek --host mac-mini session rm {SESSION}   "
        )),
        "{text}"
    );
}

#[test]
fn a_take_back_for_another_host_is_a_command_to_run_there() {
    let listed = vec![moved("away", None, false, "stopped")];
    let machines = Machines::new(
        Script::default(),
        Script {
            listed,
            refused_take_back: Some(refusal_of("session_take_back_local_only")),
            ..Script::default()
        },
    );
    let arguments = ["--host", TARGET, "session", "take-back", "fix-login"];

    let (unasked, code) = ran(&machines, &arguments);

    assert_eq!(code, Some(1), "{unasked}");
    assert!(
        unasked.ends_with(
            "To accept that, on mac-mini, run: pohunek session take-back fix-login --yes\n"
        ),
        "{unasked}"
    );

    let (refused, code) = ran(&machines, &[&arguments[..], &["--yes"]].concat());

    assert_eq!(code, Some(1), "{refused}");
    assert_eq!(
        refused,
        "Not taken back, nothing changed: only mac-mini itself does this.\n\
         \x20 on mac-mini, run: pohunek session take-back fix-login --yes\n"
    );
}

#[test]
fn a_move_that_waits_already_is_withdrawn_with_its_host_and_session() {
    let mut waiting = custody("owner", "waiting", None);
    waiting["peer"]["label"] = json!("desktop");
    let machines = Machines::new(
        Script {
            plan: Some(refused("move_request_open")),
            before: waiting.clone(),
            after: waiting,
            ..Script::default()
        },
        Script::default(),
    );

    let (text, code) = screen(&machines.run());

    assert_eq!(code, Some(1), "{text}");
    assert_eq!(
        text,
        "Not moved: a move of the session to desktop waits already.\n\
         \x20 withdraw it first: pohunek session move desktop fix-login --cancel\n"
    );
}

/// The commands of a `--json` result: effect, command and host.
fn printed_commands(output: &Output) -> Vec<(String, String, Value)> {
    let printed: Value = serde_json::from_slice(&output.stdout).expect("one JSON result");
    printed["ok"]["commands"]
        .as_array()
        .expect("commands")
        .iter()
        .map(|step| {
            (
                step["effect"].as_str().expect("effect").to_owned(),
                step["command"].as_str().expect("command").to_owned(),
                step["host"].clone(),
            )
        })
        .collect()
}

#[test]
fn the_first_pairing_without_a_terminal_gives_the_exact_commands() {
    let machines = Machines::new(
        Script {
            plan: Some(Ok(planned(
                &[
                    finding("target_not_allowed", "not a move target yet"),
                    finding("source_not_allowed", "not accepted there yet"),
                ],
                &[],
            ))),
            ..Script::default()
        },
        Script::default(),
    );
    netbird(&machines);
    let mut command = machines.command();
    command.args(["--json", SESSION]);

    let output = command.output().expect("run the CLI");

    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(!text.contains('<'), "{text}");
    assert_eq!(
        printed_commands(&output),
        [
            (
                "allow_target",
                "pohunek move allow-to mac-mini --project github.com/acme/app".to_owned(),
                Value::Null
            ),
            (
                "allow_source",
                "pohunek move allow-from nb-self".to_owned(),
                json!(TARGET)
            ),
            (
                "move",
                format!("pohunek session move mac-mini {SESSION}"),
                Value::Null
            ),
        ]
        .map(|(effect, command, host)| (effect.to_owned(), command, host)),
        "{text}"
    );
}

#[test]
fn the_target_is_told_to_accept_the_host_that_runs_the_session() {
    let machines = Machines::of_three(
        Script::default(),
        Script::default(),
        Script {
            plan: Some(Ok(planned(
                &[finding("source_not_allowed", "not accepted there yet")],
                &[],
            ))),
            before: custody("owner", "running", None),
            ..Script::default()
        },
    );
    let bin = machines.here.root().join("bin");
    FakeNetbird::new(machines.here.root(), &bin).install(&NbStatus::new(
        "127.0.0.1",
        vec![
            NbPeer::new(TARGET, "key-mac", "127.0.0.2"),
            NbPeer::new("desktop", "key-desk", "127.0.0.3"),
        ],
    ));

    let (text, code) = ran(
        &machines,
        &["--host", "desktop", "session", "move", TARGET, SESSION],
    );

    assert_eq!(code, Some(1), "{text}");
    assert!(
        text.contains("on mac-mini, run: pohunek move allow-from desktop\n"),
        "{text}"
    );
}

#[test]
fn a_target_that_cannot_tell_who_calls_is_named_with_the_reason() {
    for (reason, sentence) in [
        (
            "address_not_one_peer",
            "mac-mini cannot tell which host is calling (address_not_one_peer).",
        ),
        ("ambiguous", "several move targets are named mac-mini."),
    ] {
        let machines = Machines::new(
            Script {
                plan: Some(Err(ProtocolError::move_peer_not_allowed(reason))),
                before: custody("owner", "running", None),
                ..Script::default()
            },
            Script::default(),
        );

        let (text, code) = screen(&machines.run());

        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains(sentence), "{text}");
        assert!(!text.contains("is not a move target yet"), "{text}");
    }
}

#[test]
fn pairing_a_host_again_says_what_the_old_entry_allowed() {
    let machines = Machines::new(
        Script {
            held_entry: json!({
                "peer": {"host_id": "host_before", "overlay": "netbird", "peer_id": "key-mac"},
                "projects": ["github.com/acme/old"],
                "session_may_move": "allow",
                "on_lid_close": false,
            }),
            ..Script::default()
        },
        Script::default(),
    );
    netbird(&machines);

    let (text, code) = ran(
        &machines,
        &[
            "move",
            "allow-to",
            TARGET,
            "--project",
            "github.com/acme/app",
        ],
    );

    assert_eq!(code, Some(0), "{text}");
    assert!(
        text.starts_with(
            "The earlier entry of mac-mini is replaced: it was recorded under another identity.\n\
             \x20 not allowed there any more: github.com/acme/old; add each again with --project\n"
        ),
        "{text}"
    );
}

#[test]
fn a_ctrl_c_while_the_target_is_asked_starts_nothing() {
    let written = Written::default();
    let (asked, waiting) = channel();
    let machines = Machines::new(
        Script {
            plan: Some(Ok(planned(&[], &[]))),
            slow_plan: Some((1, asked)),
            after: custody("away", "away", None),
            events: steps(),
            written: Arc::clone(&written),
            ..Script::default()
        },
        Script {
            before: custody("owner", "running", None),
            ..Script::default()
        },
    );
    let child = machines
        .command()
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run the CLI");
    waiting
        .recv_timeout(HANG)
        .expect("the plan before the start");

    kill(
        Pid::from_raw(i32::try_from(child.id()).expect("a pid")),
        Signal::SIGINT,
    )
    .expect("interrupt the CLI");
    let (text, code) = screen(&child.wait_with_output().expect("the CLI ends"));

    assert_eq!(code, Some(130), "{text}");
    assert!(
        text.ends_with("Stopped waiting; nothing was stopped. fix-login stays here.\n"),
        "{text}"
    );
    assert!(written.lock().expect("written").is_empty(), "{text}");
}

#[test]
fn a_watched_move_ends_at_every_state_that_is_not_the_running_move() {
    for (custody, sentence) in [
        (
            custody("conflict", "away", None),
            "The move is over: two hosts claim the session now.",
        ),
        (
            custody("owner", "taken_back", None),
            "The move is over: the session was taken back here.",
        ),
        (
            custody("superseded", "away", None),
            "The move is over: another host took the session over.",
        ),
        (
            Value::Null,
            "Not moved: the move ended. The session stays here.",
        ),
    ] {
        let machines = Machines::new(
            Script {
                plan: Some(Ok(planned(&[], &[]))),
                after: custody.clone(),
                events: vec![custody],
                held: true,
                ..Script::default()
            },
            Script::default(),
        );

        let (text, code) = ends(&mut machines.command());

        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains(sentence), "{text}");
    }
}

#[test]
fn an_attach_goes_on_when_the_session_on_its_host_was_moved_again_and_kept() {
    let machines = Machines::new(
        Script {
            attach: Some(refusal_of("session_moved")),
            before: custody("away", "away", None),
            after: custody("away", "away", None),
            ..Script::default()
        },
        Script {
            attach: Some(refusal_of("target_reached")),
            before: custody("owner", "rolled_back", None),
            after: custody("owner", "rolled_back", None),
            held: true,
            ..Script::default()
        },
    );
    let mut command = machines
        .here
        .command(pohunek_test_support::bin_exe("pohunek"));
    command
        .args(["attach", SESSION])
        .env("PATH", machines.here.root().join("bin"))
        .stdin(Stdio::null());

    let (text, _code) = ends(&mut command);

    assert!(text.contains("target_reached"), "{text}");
}

#[test]
fn a_request_that_waits_for_the_owner_is_listed_with_its_two_commands() {
    let mut asked = session(&custody("owner", "requested", None));
    asked["custody"]["situation"] = json!("awaiting_approval");

    assert_eq!(
        notes(vec![asked], &[]),
        "fix-login asked to move to mac-mini; it waits for your approval.\n\
         \x20 approve: pohunek session move mac-mini fix-login\n\
         \x20 keep it here: pohunek session move mac-mini fix-login --cancel\n"
    );
}

/// A request of the session that waits for the owner while its agent works.
fn requested_while_working(written: &Written) -> Machines {
    let ends_work = json!({"code": "background_work_ends",
        "detail": "the move ends shell command `npm run dev`; it is not started again"});
    Machines::new(
        Script {
            plan: Some(Ok(planned_with(
                &[],
                &json!({"awaits": "approval", "warnings": [ends_work]}),
            ))),
            awaits: Some("turn_end"),
            before: custody("owner", "requested", None),
            after: custody("owner", "waiting", None),
            activities: vec!["working"],
            held: true,
            written: Arc::clone(written),
            ..Script::default()
        },
        Script::default(),
    )
}

#[test]
fn an_approval_that_must_not_wait_approves_nothing_while_the_agent_works() {
    let written = Written::default();
    let machines = requested_while_working(&written);

    let (text, code) = ends(machines.command().arg("--no-wait"));

    assert_eq!(code, Some(1), "{text}");
    assert!(
        text.starts_with("Not moved, nothing changed: the agent of fix-login is working.\n"),
        "{text}"
    );
    assert!(written.lock().expect("written").is_empty(), "{text}");
}

#[test]
fn an_approval_waits_no_longer_than_asked_and_says_what_the_move_ends() {
    let written = Written::default();
    let machines = requested_while_working(&written);

    let (text, code) = ends(machines.command().args(["--wait-limit", "200ms"]));

    assert_eq!(code, Some(1), "{text}");
    assert!(
        text.contains(
            "  note: the move ends shell command `npm run dev`; it is not started again\n"
        ),
        "{text}"
    );
    assert!(
        text.ends_with(
            "Approved, not moved yet: the agent of fix-login did not finish in time. It moves to \
             mac-mini when its turn ends.\n\
             \x20 to stay: pohunek session move mac-mini fix-login --cancel\n"
        ),
        "{text}"
    );
    assert_eq!(written.lock().expect("written").len(), 1, "{text}");
}

#[test]
fn a_repeated_command_quotes_a_name_with_spaces() {
    let mut named = moved("owner", None, false, "running");
    named["custody"] = Value::Null;
    named["name"] = json!("fix login");
    let machines = Machines::new(
        Script {
            listed: vec![named],
            plan: Some(Ok(planned(
                &[finding("background_work", "a shell command runs")],
                &[],
            ))),
            ..Script::default()
        },
        Script::default(),
    );

    let (text, code) = ran(&machines, &["session", "move", TARGET, "fix login"]);

    assert_eq!(code, Some(1), "{text}");
    assert!(
        text.ends_with("pohunek session move mac-mini 'fix login' --end-background\n"),
        "{text}"
    );
}

#[test]
fn a_wait_for_an_agent_of_another_host_names_the_host_in_its_hint() {
    let machines = Machines::of_three(
        Script::default(),
        Script::default(),
        Script {
            plan: Some(Ok(planned(&[finding("session_not_idle", WORKING)], &[]))),
            before: custody("owner", "running", None),
            after: custody("owner", "running", None),
            activities: vec!["blocked"],
            held: true,
            ..Script::default()
        },
    );

    let mut command = machines
        .here
        .command(pohunek_test_support::bin_exe("pohunek"));
    command
        .args(["--host", "desktop", "session", "move", TARGET, SESSION])
        .args(["--wait-limit", "200ms"])
        .env("PATH", machines.here.root().join("bin"))
        .stdin(Stdio::null());
    let (text, code) = ends(&mut command);

    assert_eq!(code, Some(1), "{text}");
    assert!(
        text.contains("give it with `pohunek attach desktop/fix-login`"),
        "{text}"
    );
}

#[test]
fn a_take_back_of_an_expired_conversation_quotes_the_directory() {
    let mut info = moved("away", Some("conversation_expired"), false, "stopped");
    info["cwd"] = json!("/work space/app");
    let machines = Machines::new(
        Script {
            listed: vec![info],
            ..Script::default()
        },
        Script::default(),
    );

    let (text, code) = ran(&machines, &["session", "take-back", "fix-login", "--yes"]);

    assert_eq!(code, Some(0), "{text}");
    assert!(
        text.ends_with("pohunek session new --agent claude --cwd '/work space/app'\n"),
        "{text}"
    );
}

#[test]
fn a_take_over_that_cannot_be_chosen_says_why_to_a_program() {
    let machines = holding(Script::default(), Script::default());

    let output = take_over(&machines, &["--json", "other"])
        .output()
        .expect("run the CLI");

    let printed: Value = serde_json::from_slice(&output.stdout).expect("one JSON result");
    assert_eq!(printed["ok"]["reason"], "not_prepared", "{printed}");

    let twice = Machines::new(
        Script {
            prepared: vec![held(SESSION, "fix-login"), held("s-other", "fix-login")],
            ..Script::default()
        },
        Script::default(),
    );
    netbird(&twice);
    let output = take_over(&twice, &["--json", "fix-login"])
        .output()
        .expect("run the CLI");

    let printed: Value = serde_json::from_slice(&output.stdout).expect("one JSON result");
    assert_eq!(printed["ok"]["reason"], "ambiguous_name", "{printed}");
}

#[test]
fn a_cascade_refused_for_a_moved_copy_names_the_host_that_was_asked() {
    let machines = Machines::new(
        Script::default(),
        Script {
            listed: vec![moved_to("away", None, false, "desktop")],
            ..Script::default()
        },
    );

    let (text, code) = ran(
        &machines,
        &[
            "--host",
            TARGET,
            "session",
            "rm",
            "fix-login",
            "--with-children",
        ],
    );

    assert_ne!(code, Some(0), "{text}");
    assert!(
        text.contains(&format!("pohunek --host mac-mini session rm {SESSION}`")),
        "{text}"
    );
    assert!(!text.contains("--host desktop"), "{text}");
}

#[test]
fn a_refusal_the_command_line_has_no_steps_for_shows_its_reason() {
    let machines = Machines::new(
        Script {
            plan: Some(Err(ProtocolError::move_peer_not_allowed(
                "not_the_move_source",
            ))),
            before: custody("owner", "running", None),
            ..Script::default()
        },
        Script::default(),
    );

    let (text, code) = screen(&machines.run());

    assert_eq!(code, Some(1), "{text}");
    assert_eq!(
        text,
        "Not moved, nothing changed: mac-mini refused this host (not_the_move_source).\n\
         \x20 then: pohunek session move mac-mini\n"
    );
}

#[test]
fn not_waiting_for_an_approved_move_says_that_it_still_stands() {
    let written = Written::default();
    let machines = Machines::new(
        Script {
            plan: Some(Ok(planned_with(&[], &json!({"awaits": "turn_end"})))),
            before: custody("owner", "waiting", None),
            activities: vec!["working"],
            written: Arc::clone(&written),
            ..Script::default()
        },
        Script::default(),
    );

    let (text, code) = ends(machines.command().arg("--no-wait"));

    assert_eq!(code, Some(1), "{text}");
    assert_eq!(
        text,
        "Not moved yet: the agent of fix-login is working. The move is approved and goes when its \
         turn ends.\n\
         \x20 to stay: pohunek session move mac-mini fix-login --cancel\n"
    );
}

#[test]
fn a_session_of_its_own_is_told_that_the_owner_answers_the_folder_question() {
    let machines = asking(
        planned_with(
            &[finding("folder_trust_missing", "nobody can answer")],
            &json!({"own_session": true}),
        ),
        "turn_end",
    );

    let (text, code) = inside(&machines);

    assert_eq!(code, Some(1), "{text}");
    assert!(
        text.ends_with(
            "  the owner runs it in a terminal outside this session: pohunek session move mac-mini\n"
        ),
        "{text}"
    );
}

#[test]
fn a_reason_found_on_another_host_says_which_host_its_commands_are_for() {
    let child = "a session it created still runs; stop it first: pohunek session stop s-child";
    let machines = Machines::of_three(
        Script::default(),
        Script::default(),
        Script {
            plan: Some(Ok(planned(&[finding("live_child", child)], &[]))),
            before: custody("owner", "running", None),
            ..Script::default()
        },
    );

    let (text, code) = ran(
        &machines,
        &["--host", "desktop", "session", "move", TARGET, SESSION],
    );

    assert_eq!(code, Some(1), "{text}");
    assert!(
        text.contains(&format!("  - on desktop: {child}\n")),
        "{text}"
    );
}
