//! `pohunek session lost` and `pohunek session recover` against a scripted
//! daemon that answers `session.loss_groups` and `session.resume`.
//!
//! The scripted payloads carry only what a daemon sends; the report, the
//! selection, the exit status and the refusal before a request are the CLI's.

// Rust guideline compliant 2026-06-26

#![cfg(unix)]

use std::process::Output;
use std::sync::{Arc, Mutex};

use crate::newer_daemon::run_against_scripted_daemon;
use protocol::{ErrorClass, ProtocolError, Request, Response, PROTOCOL_VERSION};
use serde_json::{json, Value};

const GROUP: &str = "lg-01JFIXTUREGROUPAAAAAAAAAAA";
const OLDER_GROUP: &str = "lg-01JFIXTUREGROUPBBBBBBBBBBB";

/// One request the scripted daemon saw.
type Seen = Arc<Mutex<Vec<(String, Value)>>>;

fn capabilities(loss_groups: bool) -> Value {
    json!({
        "daemon_version": "fixture",
        "protocol_version": PROTOCOL_VERSION.get(),
        "supported_agents": ["claude"],
        "runtimes": [],
        "git_available": false,
        "worktree_supported": false,
        "terminal_read_supported": false,
        "output_read_supported": true,
        "session_wait_supported": true,
        "session_loss_groups_supported": loss_groups,
        "runtime_features": []
    })
}

fn group(id: &str, first: &str, members: &[&str], recoverable: u32) -> Value {
    json!({
        "id": id,
        "first_detected_at": first,
        "last_detected_at": first,
        "causes": {"oom_kill": members.len() - 1, "user_manager_lost": 1},
        "members": members,
        "recoverable": recoverable,
    })
}

fn candidate(id: &str, outcome: &str, reason: Option<&str>) -> Value {
    let mut member = json!({
        "session_id": id,
        "name": format!("{id}-name"),
        "agent": "claude",
        "cwd": "/workspace/project",
        "loss_group": GROUP,
        "loss_detected_at": "2026-12-10T11:16:00Z",
        "loss_message": "Killed by the kernel out-of-memory killer",
        "outcome": outcome,
    });
    if let Some(reason) = reason {
        member["reason"] = json!(reason);
    }
    if outcome == "not_recoverable" {
        member["relaunch"] = json!({"agent": "claude", "cwd": "/workspace/project"});
    }
    member
}

fn session(id: &str) -> Value {
    json!({
        "id": id,
        "agent": "claude",
        "agent_base": "claude",
        "cwd": "/workspace/project",
        "pid": 4242,
        "cols": 120,
        "rows": 40,
        "state": "running",
        "state_source": "process",
        "created_at": "2026-12-10T10:00:00Z",
        "updated_at": "2026-12-10T11:20:00Z",
        "runtime": {"state": "live", "runtime_generation": "2"},
    })
}

fn refusal(request: &Request, code: &str) -> String {
    let error = ProtocolError::new(ErrorClass::Runtime, code, format!("{code} fixture"), None);
    serde_json::to_string(&Response::err(PROTOCOL_VERSION, request.id(), error).expect("response"))
        .expect("response line")
}

/// The session a `session.resume` request names, whether it sends a bare id
/// or the object form.
fn resumed(request: &Request) -> (String, bool) {
    let params = request.params();
    match params.as_str() {
        Some(id) => (id.to_owned(), false),
        None => (
            params["session_id"]
                .as_str()
                .expect("session id")
                .to_owned(),
            params["accept_profile_change"].as_bool().unwrap_or(false),
        ),
    }
}

/// A daemon with a loss group of five sessions whose preflight is `members`,
/// answering a resume with `resume`.
fn daemon(
    capable: bool,
    groups: Vec<Value>,
    members: Vec<Value>,
    resume: impl Fn(&Request, &str) -> Result<Value, String> + Send + Sync + 'static,
) -> (
    impl Fn(&Request) -> Option<Result<Value, String>> + Send + Sync + 'static,
    Seen,
) {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    let answer = move |request: &Request| {
        log.lock()
            .expect("the log is never poisoned")
            .push((request.method().to_owned(), request.params().clone()));
        match request.method() {
            protocol::method::HOST_INSPECT => Some(Ok(capabilities(capable))),
            protocol::method::SESSION_LOSS_GROUPS => {
                let preflight = request.params()["preflight"].as_bool().unwrap_or(false);
                let mut result = json!({"groups": groups, "ungrouped": []});
                if preflight {
                    result["members"] = json!(members);
                }
                Some(Ok(result))
            }
            protocol::method::SESSION_RESUME => {
                let (id, _) = resumed(request);
                Some(resume(request, &id))
            }
            _ => None,
        }
    };
    (answer, seen)
}

fn resumes(seen: &Seen) -> Vec<(String, bool)> {
    seen.lock()
        .expect("the log is never poisoned")
        .iter()
        .filter(|(method, _)| method == protocol::method::SESSION_RESUME)
        .map(|(_, params)| match params.as_str() {
            Some(id) => (id.to_owned(), false),
            None => (
                params["session_id"].as_str().expect("id").to_owned(),
                params["accept_profile_change"].as_bool().unwrap_or(false),
            ),
        })
        .collect()
}

fn methods(seen: &Seen) -> Vec<String> {
    seen.lock()
        .expect("the log is never poisoned")
        .iter()
        .map(|(method, _)| method.clone())
        .collect()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn mixed_group() -> (Vec<Value>, Vec<Value>) {
    (
        vec![group(
            GROUP,
            "2026-12-10T11:16:03Z",
            &["s-ok", "s-late", "s-gone"],
            2,
        )],
        vec![
            candidate("s-ok", "would_recover", None),
            candidate("s-late", "would_recover", None),
            candidate(
                "s-gone",
                "not_recoverable",
                Some("agent_native_reference_missing"),
            ),
        ],
    )
}

/// `session lost` summarizes each group the way an operator reads it.
#[test]
fn session_lost_summarizes_a_group_with_its_causes_and_recoverable_count() {
    let (groups, members) = mixed_group();
    let (answer, _) = daemon(true, groups, members, |_, _| Err(String::new()));

    let output = run_against_scripted_daemon(&["session", "lost"], answer);

    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let text = stdout(&output);
    assert!(
        text.contains(&format!(
            "3 sessions lost at 11:16 UTC (out of memory: 2, user manager lost: 1) group {GROUP}, 2 recoverable"
        )),
        "{text}"
    );
}

/// A daemon that does not advertise `session.loss_groups` is refused before
/// the method is sent.
#[test]
fn a_daemon_without_loss_groups_is_refused_before_any_request_is_sent() {
    let (answer, seen) = daemon(false, Vec::new(), Vec::new(), |_, _| Err(String::new()));

    let output = run_against_scripted_daemon(&["session", "lost"], answer);

    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("session_loss_groups_unsupported"),
        "{stderr}"
    );
    assert!(
        !methods(&seen).contains(&protocol::method::SESSION_LOSS_GROUPS.to_owned()),
        "nothing was sent: {:?}",
        methods(&seen)
    );
}

/// `--dry-run` prints the preflight, resumes nothing and exits zero.
#[test]
fn a_dry_run_reports_the_preflight_and_resumes_nothing() {
    let (groups, members) = mixed_group();
    let (answer, seen) = daemon(true, groups, members, |_, _| Err(String::new()));

    let output = run_against_scripted_daemon(
        &["session", "recover", "--group", GROUP, "--dry-run"],
        answer,
    );

    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let text = stdout(&output);
    assert!(text.contains("would recover s-ok"), "{text}");
    assert!(
        text.contains("not_recoverable s-gone") && text.contains("agent_native_reference_missing"),
        "{text}"
    );
    assert!(
        text.contains("pohunek session new --agent claude"),
        "{text}"
    );
    assert!(resumes(&seen).is_empty(), "{:?}", methods(&seen));
}

/// A recovery resumes the recoverable members in order, reports a member that
/// is no longer lost as skipped, lists the others with their reasons, and
/// exits non-zero for a refused member.
#[test]
fn a_recovery_resumes_in_order_reports_every_member_and_fails_on_a_refusal() {
    let (groups, mut members) = mixed_group();
    members.insert(1, candidate("s-refused", "would_recover", None));
    let (answer, seen) = daemon(true, groups, members, |request, id| match id {
        "s-ok" => Ok(json!({"session": session("s-ok")})),
        "s-late" => Err(refusal(request, "session_runtime_not_recoverable")),
        _ => Err(refusal(request, "agent_profile_changed")),
    });

    let output =
        run_against_scripted_daemon(&["session", "recover", "--group", GROUP, "--json"], answer);

    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        resumes(&seen),
        [
            ("s-ok".to_owned(), false),
            ("s-refused".to_owned(), false),
            ("s-late".to_owned(), false),
        ],
        "the not recoverable member is never resumed"
    );
    let document: Value = serde_json::from_slice(&output.stdout).expect("one JSON document");
    let report = &document["ok"];
    let outcomes: Vec<(&str, &str)> = report["members"]
        .as_array()
        .expect("members")
        .iter()
        .map(|member| {
            (
                member["session_id"].as_str().expect("id"),
                member["outcome"].as_str().expect("outcome"),
            )
        })
        .collect();
    assert_eq!(
        outcomes,
        [
            ("s-ok", "recovered"),
            ("s-refused", "refused"),
            ("s-late", "skipped"),
            ("s-gone", "not_recoverable"),
        ]
    );
    assert_eq!(report["members"][0]["session"]["id"], "s-ok");
    assert_eq!(report["members"][1]["reason"], "agent_profile_changed");
    assert_eq!(
        report["members"][3]["reason"],
        "agent_native_reference_missing"
    );
    assert_eq!(report["groups"][0]["id"], GROUP);
}

/// A member refused only because its profile changed is attempted with the
/// owner's consent and left alone without it.
#[test]
fn accept_profile_change_attempts_a_member_refused_for_its_profile() {
    let members = vec![
        candidate("s-ok", "would_recover", None),
        candidate(
            "s-profile",
            "not_recoverable",
            Some("agent_profile_changed"),
        ),
    ];
    let groups = vec![group(
        GROUP,
        "2026-12-10T11:16:03Z",
        &["s-ok", "s-profile"],
        1,
    )];
    let resume = |_: &Request, id: &str| Ok(json!({"session": session(id)}));

    let (answer, seen) = daemon(true, groups.clone(), members.clone(), resume);
    let without = run_against_scripted_daemon(&["session", "recover", "--group", GROUP], answer);
    assert_eq!(without.status.code(), Some(0), "{without:?}");
    assert_eq!(resumes(&seen), [("s-ok".to_owned(), false)]);

    let (answer, seen) = daemon(true, groups, members, resume);
    let with = run_against_scripted_daemon(
        &[
            "session",
            "recover",
            "--group",
            GROUP,
            "--accept-profile-change",
        ],
        answer,
    );
    assert_eq!(with.status.code(), Some(0), "{with:?}");
    assert_eq!(
        resumes(&seen),
        [("s-ok".to_owned(), true), ("s-profile".to_owned(), true)]
    );
}

/// `--latest` recovers the group whose latest loss was detected last.
#[test]
fn latest_selects_the_group_detected_last() {
    let mut older = group(OLDER_GROUP, "2026-12-09T08:00:00Z", &["s-old"], 1);
    older["last_detected_at"] = json!("2026-12-09T08:00:30Z");
    let newer = group(GROUP, "2026-12-10T11:16:03Z", &["s-ok"], 1);
    let (answer, seen) = daemon(
        true,
        vec![older, newer],
        vec![candidate("s-ok", "would_recover", None)],
        |_, id| Ok(json!({"session": session(id)})),
    );

    let output = run_against_scripted_daemon(&["session", "recover", "--latest"], answer);

    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let selected = seen
        .lock()
        .expect("the log is never poisoned")
        .iter()
        .filter(|(method, _)| method == protocol::method::SESSION_LOSS_GROUPS)
        .map(|(_, params)| params["group"].as_str().map(str::to_owned))
        .next_back()
        .flatten();
    assert_eq!(selected.as_deref(), Some(GROUP));
    assert_eq!(resumes(&seen), [("s-ok".to_owned(), false)]);
}

/// Targets on different hosts are refused with a usage error before any
/// request, so a target of another host never resolves on the first one.
#[test]
fn targets_on_different_hosts_are_refused_before_any_request() {
    let (answer, seen) = daemon(true, Vec::new(), Vec::new(), |_, _| Err(String::new()));

    let output = run_against_scripted_daemon(
        &["session", "recover", "local/s-1", "elsewhere/reviewer"],
        answer,
    );

    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("must all be on one host"), "{stderr}");
    assert!(methods(&seen).is_empty(), "{:?}", methods(&seen));
}

/// Every recovered session says what it starts without, each under its own
/// line.
#[test]
fn a_recovery_prints_the_line_of_each_recovered_session() {
    const LINE: &str = "Repository scripts are off until you allow them: session-start.";
    const COMMAND: &str = "In a terminal: pohunek project hooks p --checkout '/workspace/project'";
    let (groups, members) = mixed_group();
    let (answer, _) = daemon(true, groups, members, |_, id| {
        let mut resumed = session(id);
        resumed["warnings"] = json!([{ "kind": "hook", "message": LINE, "detail": COMMAND }]);
        Ok(json!({ "session": resumed }))
    });

    let output = run_against_scripted_daemon(&["session", "recover", "--group", GROUP], answer);

    let text = stdout(&output);
    assert_eq!(text.matches(LINE).count(), 2, "{text}");
    assert_eq!(text.matches(COMMAND).count(), 2, "{text}");
}
