//! Scenarios of the Codex model-request hooks (`PreModelRequest` and
//! `PostModelRequest`, #1807): the real Codex state hook against a real
//! worker, in the helpers of the subagent sequence scenarios.

// Rust guideline compliant 2026-12-05

use super::*;

/// The id of the parent the scenarios of the model-request hooks give their child.
const CODEX_PARENT: &str = "agent-parent-1";

/// The one Codex child `id` cancelled.
fn codex_cancelled(id: &str) -> Rows {
    Rows::from([((CODEX.to_owned(), id.to_owned()), SubagentPhase::Cancelled)])
}

/// The child's `SubagentStart`, naming [`CODEX_PARENT`].
fn codex_start_with_parent(id: &str) -> Step {
    let Step::Hook {
        asset,
        action,
        mut payload,
    } = codex_hook("SubagentStart", id)
    else {
        unreachable!("codex_hook builds a hook step");
    };
    payload["parent_agent_id"] = json!(CODEX_PARENT);
    Step::Hook {
        asset,
        action,
        payload,
    }
}

/// A `PreModelRequest` (`status` is `None`) or a `PostModelRequest` of how
/// the request ended, delivered through the real Codex state hook. The input
/// carries `agent_id` and `agent_type` for a subagent's request and neither
/// for the root's, as the recorded Codex inputs do.
fn codex_model_request(agent_id: Option<&str>, status: Option<&str>) -> Step {
    let mut payload = json!({
        "session_id": "session-parent-1",
        "turn_id": "turn-child-1",
        "transcript_path": "/sanitized/child.jsonl",
        "cwd": "/sanitized/project",
        "model": "sanitized-model",
    });
    if let Some(id) = agent_id {
        payload["agent_id"] = json!(id);
        payload["agent_type"] = json!("reviewer");
    }
    let action = match status {
        None => {
            payload["hook_event_name"] = json!("PreModelRequest");
            "model-request-pre"
        }
        Some(status) => {
            payload["hook_event_name"] = json!("PostModelRequest");
            payload["status"] = json!(status);
            payload["error"] = Value::Null;
            payload["token_usage"] = Value::Null;
            "model-request-post"
        }
    };
    Step::Hook {
        asset: state_asset(CODEX),
        action,
        payload,
    }
}

/// How many hook inputs of `event` the recording of Codex flow `name`
/// holds for its child (`child_model_requests`).
fn recorded_child_model_requests(name: &str, event: &str) -> u64 {
    let recording: Value = serde_json::from_str(CODEX_RECORDED).expect("the Codex sequences parse");
    recording["sequences"][name]["child_model_requests"][event]
        .as_u64()
        .unwrap_or(0)
}

/// A Codex child that finished a turn and is given another one (a follow-up
/// task, or a resume after `close_agent`) fires no `SubagentStart`, but the
/// turn's model request fires a `PreModelRequest` with the child's
/// `agent_id`. That reopens the row as running, keeping its start time, its
/// parent and its type, and the turn's `SubagentStop` completes it again
/// (#1807).
#[tokio::test(flavor = "multi_thread")]
async fn a_codex_followup_or_resumed_turn_runs_from_its_model_request() {
    for name in ["followup_v1", "followup_v2", "resume_after_close"] {
        assert_eq!(
            recorded_child_model_requests(name, "PreModelRequest"),
            2,
            "{name}: the recording holds one model request per turn"
        );
        let root = crate::test_support::scoped_dir("ph-subagent-codex-reopen-");
        let steps = vec![
            codex_start_with_parent(CODEX_CHILD),
            codex_model_request(Some(CODEX_CHILD), None),
            codex_model_request(Some(CODEX_CHILD), Some("completed")),
            codex_hook("SubagentStop", CODEX_CHILD),
            Step::Checkpoint(codex_completed(CODEX_CHILD)),
            codex_model_request(Some(CODEX_CHILD), None),
            Step::Checkpoint(codex_running(CODEX_CHILD)),
            codex_model_request(Some(CODEX_CHILD), Some("completed")),
            codex_hook("SubagentStop", CODEX_CHILD),
        ];
        let run = replay(&root, steps, &codex_completed(CODEX_CHILD)).await;
        let [first_turn, second_turn_running, second_turn] = run.snapshots.as_slice() else {
            panic!(
                "{name}: two checkpoints and the final rows: {:?}",
                run.snapshots
            );
        };
        let (first_turn, second_turn_running, second_turn) = (
            row(first_turn, CODEX_CHILD),
            row(second_turn_running, CODEX_CHILD),
            row(second_turn, CODEX_CHILD),
        );
        assert!(
            second_turn_running.revision > first_turn.revision,
            "{name}: the reopen is a new revision: {first_turn:?} {second_turn_running:?}"
        );
        assert_eq!(second_turn_running.finished_at_ms, None, "{name}");
        assert_eq!(
            second_turn_running.started_at_ms, first_turn.started_at_ms,
            "{name}: the reopened row keeps its first start"
        );
        assert_eq!(
            second_turn_running.parent_id.as_deref(),
            Some(CODEX_PARENT),
            "{name}: the reopen keeps the parent: {second_turn_running:?}"
        );
        assert_eq!(
            second_turn_running.agent_type.as_deref(),
            Some("reviewer"),
            "{name}: {second_turn_running:?}"
        );
        assert!(
            second_turn.revision > second_turn_running.revision,
            "{name}: the stop completes the reopened turn: {second_turn_running:?} {second_turn:?}"
        );
        assert_eq!(
            second_turn.finished_at_ms,
            Some(second_turn.updated_at_ms),
            "{name}: {second_turn:?}"
        );
        run.finish().await;
    }
}

/// An interrupted Codex turn fires no `SubagentStop`; when the interrupt
/// lands while a request streams, that request ends with a cancelled
/// `PostModelRequest` carrying the child's `agent_id`. The
/// row that the turn's `PreModelRequest` reopened as running is cancelled
/// at once and stays so when its runtime ends, and the turn that follows an
/// interrupt runs and completes it again (#1807).
#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_codex_turn_does_not_leave_its_row_running() {
    assert_eq!(
        recorded_child_model_requests("interrupted_v2", "PostModelRequest:cancelled"),
        1,
        "interrupted_v2: the recording holds a cancelled request"
    );
    let root = crate::test_support::scoped_dir("ph-subagent-codex-cancelled-");
    let steps = vec![
        codex_hook("SubagentStart", CODEX_CHILD),
        codex_model_request(Some(CODEX_CHILD), None),
        Step::Checkpoint(codex_running(CODEX_CHILD)),
        codex_model_request(Some(CODEX_CHILD), Some("cancelled")),
    ];
    let run = replay(&root, steps, &codex_cancelled(CODEX_CHILD)).await;
    run.stop_runtime().await;
    let worker = &run.worker;
    let snapshot = Box::pin(wait_until(
        "the runtime end settles the rows",
        || async move {
            let snapshot = worker.inspect().await.expect("inspect");
            snapshot
                .subagents
                .iter()
                .all(|row| row.phase != SubagentPhase::Running)
                .then_some(snapshot)
        },
    ))
    .await;
    assert_eq!(
        journaled_rows(&snapshot),
        codex_cancelled(CODEX_CHILD),
        "{:?}",
        snapshot.subagents
    );
    run.close();

    // `interrupted_v1`: the interrupt is followed by a turn of the same
    // child, whose request reopens the cancelled row.
    assert_eq!(
        recorded_child_model_requests("interrupted_v1", "PreModelRequest"),
        2
    );
    assert_eq!(
        recorded_child_model_requests("interrupted_v1", "PostModelRequest:cancelled"),
        1
    );
    let root = crate::test_support::scoped_dir("ph-subagent-codex-interrupted-");
    let steps = vec![
        codex_hook("SubagentStart", CODEX_CHILD),
        codex_model_request(Some(CODEX_CHILD), None),
        codex_model_request(Some(CODEX_CHILD), Some("cancelled")),
        Step::Checkpoint(codex_cancelled(CODEX_CHILD)),
        codex_model_request(Some(CODEX_CHILD), None),
        Step::Checkpoint(codex_running(CODEX_CHILD)),
        codex_model_request(Some(CODEX_CHILD), Some("completed")),
        codex_hook("SubagentStop", CODEX_CHILD),
    ];
    replay(&root, steps, &codex_completed(CODEX_CHILD))
        .await
        .finish()
        .await;
}

/// A turn whose model request failed fires a `PostModelRequest` of status
/// `failed` and, when the turn gives up, no `SubagentStop`. The row ends as
/// `failed` and is not left running; a retry of the same turn fires its own
/// `PreModelRequest`, which reopens it, and the turn's stop completes it
/// (#1807).
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_codex_request_does_not_leave_its_row_running() {
    let root = crate::test_support::scoped_dir("ph-subagent-codex-failed-");
    let steps = vec![
        codex_hook("SubagentStart", CODEX_CHILD),
        codex_model_request(Some(CODEX_CHILD), None),
        codex_model_request(Some(CODEX_CHILD), Some("failed")),
        Step::Checkpoint(Rows::from([(
            (CODEX.to_owned(), CODEX_CHILD.to_owned()),
            SubagentPhase::Failed,
        )])),
        codex_model_request(Some(CODEX_CHILD), None),
        Step::Checkpoint(codex_running(CODEX_CHILD)),
        codex_model_request(Some(CODEX_CHILD), Some("completed")),
        codex_hook("SubagentStop", CODEX_CHILD),
    ];
    replay(&root, steps, &codex_completed(CODEX_CHILD))
        .await
        .finish()
        .await;
}

/// The root's model requests carry no `agent_id`: they open no row, a
/// `completed` request of a child closes nothing, and none of them leaves a
/// trace line (#1807).
#[tokio::test(flavor = "multi_thread")]
async fn a_codex_root_request_and_a_completed_request_claim_nothing() {
    let root = crate::test_support::scoped_dir("ph-subagent-codex-root-request-");
    let steps = vec![
        codex_model_request(None, None),
        codex_model_request(None, Some("cancelled")),
        codex_hook("SubagentStart", CODEX_CHILD),
        Step::Checkpoint(codex_running(CODEX_CHILD)),
        codex_model_request(Some(CODEX_CHILD), Some("completed")),
        // A control that must trace, so the absence of a line for the
        // requests above is not the trace being off.
        Step::Hook {
            asset: state_asset(CODEX),
            action: "model-request-pre",
            payload: json!("not an object"),
        },
    ];
    let run = replay(&root, steps, &codex_running(CODEX_CHILD)).await;
    let trace = std::fs::read_to_string(super::super::hook_trace_path(&root)).unwrap_or_default();
    let reasons: Vec<Value> = trace
        .lines()
        .map(|line| {
            serde_json::from_str::<Value>(line).expect("a JSON trace line")["reason"].clone()
        })
        .collect();
    assert_eq!(
        reasons,
        [json!("input_invalid")],
        "only the control left a trace line: {trace}"
    );
    run.finish().await;
}

/// An interrupted first turn leaves its child running; the stop of the
/// turn that follows completes it (#916 D2).
#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_codex_child_completes_at_its_later_stop() {
    let events = codex_lifecycle("interrupted_v1");
    assert_eq!(events, ["SubagentStart", "SubagentStop"]);
    let root = crate::test_support::scoped_dir("ph-subagent-codex-interrupted-");
    let steps = vec![
        codex_hook(&events[0], CODEX_CHILD),
        Step::Checkpoint(codex_running(CODEX_CHILD)),
        codex_hook(&events[1], CODEX_CHILD),
    ];
    replay(&root, steps, &codex_completed(CODEX_CHILD))
        .await
        .finish()
        .await;
}
