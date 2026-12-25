//! Guard against persisted-record shape changes that skip a schema bump.
//!
//! The recursive key set of a fully populated instance of every persisted
//! record kind (including the nested protocol and launch types they embed) is
//! compared with the checked-in snapshot `fixtures/shape/schema-<N>.txt` for the
//! current [`STORE_SCHEMA_VERSION`]. Optional fields are populated in the
//! samples because `skip_serializing_if` hides an unset field from the output.
//!
//! When a record's shape changes the test fails. To resolve it:
//!
//! 1. bump `STORE_SCHEMA_VERSION`,
//! 2. add a `MIGRATIONS` step for the previous schema,
//! 3. add `fixtures/shape/schema-<new>.txt` with the key set the failure prints
//!    and register it in `SHAPE_SNAPSHOTS`.
//!
//! The snapshot also carries the serialized value set of every persisted enum, as
//! `<kind>.<path>=<value>` lines. Each enum is listed once through `unit_values!`
//! or `data_values!` (variants with data; each entry pairs one variant with its
//! sample) of the `pohunek-shape-guard` crate, which generate the sample list and
//! a `match` without a wildcard arm from the same variant list, so a new variant
//! fails to compile until it is listed. Every listed value must round-trip
//! through strict serde; a skipped `Unknown` variant contributes no value and
//! must not. Every string-valued leaf of the samples must be a registered enum
//! path or a free-text path ([`free_text`]); an unclassified leaf fails the
//! guard, which is how a new enum-valued field is caught. A new enum value is a
//! bump of [`STORE_SCHEMA_VERSION`], because an older daemon rejects the line or
//! degrades it to a fallback variant.
//!
//! Every sample is destructured field by field (no `..`), so adding a field to a
//! persisted struct fails to compile here until the sample and snapshot are
//! revisited. Each enum-valued field is also pinned to its enum type in that
//! function, so retyping an enum field fails to compile. A free-text string field
//! turned into an enum compiles and is not caught while its path stays in
//! [`free_text`]; moving the path to the enum registry is a manual step. Types
//! with private fields ([`NativeSessionLaunch`] and its components) cannot be
//! destructured; their samples are populated through the full JSON form instead.

use std::collections::BTreeSet;

use crate::ProjectSandbox;
use persisted_shape::{
    check_snapshot, classify_leaves, collect_paths, collect_string_leaves, data_values,
    string_values, unit_values, EnumEntry, Leaves, SnapshotGuard,
};
use protocol::{
    AgentActivity, BackgroundKind, BackgroundStatus, BindingProvenance, CustodyState, CwdSource,
    HostRef, MoveStep, ProjectSource, RepoHookKind, RepoHookScript, RuntimeState,
    SandboxAttestation, SandboxKind, SandboxNetwork, SandboxProvider, SandboxResult,
    SandboxSnapshotState, SessionInfo, SessionSandbox, SessionState, SessionWarningKind,
    StateSource, SubagentLifecycle,
};
use serde::Serialize;
use serde_json::{json, Value};

use super::schema::{MIGRATIONS, STORE_SCHEMA_VERSION};
use super::{
    ActiveAgentOrigin, BackgroundPolicy, CheckpointRecord, CheckpointSlot, CreateRequest, Custody,
    DesiredState, LaunchRights, MoveOutcome, MoveRecord, MoveRequest, MoveRequester, MoveRole,
    MoveWhen, NativeIdentityOrdering, PostCreate, ProjectRecord, Record, ResumeBinding,
    RuntimeRecord, SentCheckpoint, SentContent, SessionRecord, SessionTransaction,
    StoredInputRules, TransactionKind, WorkerProcess, WorktreeBinding, WorktreeStatus,
};
use pohunek_native_session::{
    ExistenceCheckKind, NameMatch, NativeArg, NativeReferenceProvenance, SessionRefKind,
    SettingsBase,
};

/// Key-set snapshots by schema version. A new schema adds its entry here.
const SHAPE_SNAPSHOTS: &[(u32, &str)] = &[
    (2, include_str!("fixtures/shape/schema-2.txt")),
    (3, include_str!("fixtures/shape/schema-3.txt")),
    (4, include_str!("fixtures/shape/schema-4.txt")),
    (5, include_str!("fixtures/shape/schema-5.txt")),
    (6, include_str!("fixtures/shape/schema-6.txt")),
    (7, include_str!("fixtures/shape/schema-7.txt")),
    (8, include_str!("fixtures/shape/schema-8.txt")),
    (9, include_str!("fixtures/shape/schema-9.txt")),
    (10, include_str!("fixtures/shape/schema-10.txt")),
    (11, include_str!("fixtures/shape/schema-11.txt")),
    (12, include_str!("fixtures/shape/schema-12.txt")),
    (13, include_str!("fixtures/shape/schema-13.txt")),
    (14, include_str!("fixtures/shape/schema-14.txt")),
    (15, include_str!("fixtures/shape/schema-15.txt")),
    (16, include_str!("fixtures/shape/schema-16.txt")),
    (17, include_str!("fixtures/shape/schema-17.txt")),
    (18, include_str!("fixtures/shape/schema-18.txt")),
    (19, include_str!("fixtures/shape/schema-19.txt")),
    (20, include_str!("fixtures/shape/schema-20.txt")),
    (21, include_str!("fixtures/shape/schema-21.txt")),
    (22, include_str!("fixtures/shape/schema-22.txt")),
    (23, include_str!("fixtures/shape/schema-23.txt")),
    (24, include_str!("fixtures/shape/schema-24.txt")),
    (25, include_str!("fixtures/shape/schema-25.txt")),
    (26, include_str!("fixtures/shape/schema-26.txt")),
    (27, include_str!("fixtures/shape/schema-27.txt")),
];

/// A profile revision: 64 lowercase hex digits.
const REVISION: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

const DIGEST: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000000";

/// Resume binding whose launch pin is a built-in runtime and whose reference was
/// assigned with an unchecked existence declaration.
fn resume_builtin_json() -> Value {
    json!({
        "session_id": "s-1",
        "name": "named",
        "agent": "claude",
        "agent_base": "claude",
        "cwd": "/work",
        "cols": 120,
        "rows": 40,
        "native_session_id": "native-1",
        "native_session_path": "/work/native.jsonl",
        "project_id": "p-1",
        "is_linked_worktree": true,
        "metadata": {"key": "value"},
        "spawned_by": {"session_id": "s-0", "daemon_id": "d-0"},
        "skip_repo_hooks": true,
        "program": "claude",
        "args": ["--flag"],
        "input_rules": {"bracketed_paste": true, "submit_delay_ms": 5, "restricted": true, "refuse_while_blocked": true},
        "native_launch_unresolved": true,
        "native_launch": {
            "reference_kind": "id",
            "resume_args": [{"literal": "--resume"}, "reference"],
            "assigned": {
                "launch_args": [{"literal": "--session-id"}, "reference"],
                "existence": {"check": "none"}
            }
        },
        "launch_binding": {
            "runtime_id": "claude",
            "provenance": {
                "kind": "builtin",
                "package": {"id": "acme.runtime", "version": "1.0.0"},
                "descriptor_digest": DIGEST
            }
        },
        "native_reference_provenance": "assigned",
        "profile_revision": REVISION,
        "agent_options": {"model": "sonnet"},
        "launch_checkout": {"cwd": "/work", "project_id": "p-1"},
        "context_pin": DIGEST
    })
}

/// Resume binding whose launch pin is an installed package and whose assigned
/// reference declares a file existence check.
fn resume_package_json() -> Value {
    let mut value = resume_builtin_json();
    value["native_launch"]["assigned"]["existence"] = json!({
        "check": "file",
        "root_env": "AGENT_CONFIG_DIR",
        "root_home": ".agent",
        "dir": "sessions",
        "file_name": "_{reference}.jsonl",
        "name_match": "ends_with",
        "max_depth": 1,
        "store_env": "AGENT_STORE_DIR",
        "store_max_depth": 0,
        "relocating_args": ["--store-dir"],
        "relocating_settings": [{"base": "root", "path": "settings.json", "key": "storeDir"}]
    });
    value["launch_binding"]["provenance"] = json!({
        "kind": "package",
        "package": {"id": "acme.runtime", "version": "1.0.0"},
        "package_digest": DIGEST
    });
    value
}

fn worktree_json() -> Value {
    json!({
        "session_id": "s-1",
        "repository": "/repo",
        "branch": "feat/x",
        "base_branch": "main",
        "branch_slug": "x",
        "path": "/data/worktrees/s-1",
        "agent": "claude",
        "status": "active",
        "project_id": "p-1",
        "skip_repo_hooks": true,
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-01T00:00:01Z"
    })
}

fn project_json() -> Value {
    json!({
        "git_common_dir": "/repo/.git",
        "repo_root": "/repo",
        "custom_name": "repo",
        "origin_url": "https://example.com/repo.git",
        "default_base_branch": "main",
        "is_bare": true,
        "source": "manual",
        "added_at": "2026-01-01T00:00:00Z",
        "last_used_at": "2026-01-01T00:00:01Z",
        "allowed_hooks": [{"event": "post-create", "sha256": "ab12"}],
        "declined_hooks": [{"event": "pre-remove", "sha256": "cd34"}],
        "hooks_takeover": true,
        "sandbox": "required"
    })
}

/// Background snapshot with one item of each kind shape: subagent, shell and an
/// `other` kind carrying its provider string.
fn background_json() -> Value {
    json!({
        "revision": "1",
        "observed_at_ms": 1000,
        "items": [
            {"id": "sub-1", "kind": "subagent", "status": "running", "agent_type": "explore", "label": "scan", "first_seen_ms": 1, "last_seen_ms": 2},
            {"id": "bash-1", "kind": "shell", "status": "pending", "label": "watch", "program": "cargo", "first_seen_ms": 1, "last_seen_ms": 2},
            {"id": "x-1", "kind": "other", "provider_kind": "future", "status": "other", "first_seen_ms": 1, "last_seen_ms": 2}
        ]
    })
}

/// Session whose recovery binding is the package-pinned resume sample.
fn session_json() -> Value {
    session_json_with(&resume_package_json())
}

/// Session whose recovery binding is the built-in resume sample.
fn session_builtin_json() -> Value {
    session_json_with(&resume_builtin_json())
}

#[expect(
    clippy::too_many_lines,
    reason = "one fully populated sample of every persisted record field"
)]
fn session_json_with(recovery: &Value) -> Value {
    let mut record = json!({
        "schema_version": STORE_SCHEMA_VERSION,
        "session_id": "s-1",
        "desired_state": "running",
        "transaction": {
            "id": "tx-1",
            "kind": "recover",
            "phase": "launching",
            "previous_worker_id": "w-0",
            "previous_runtime_id": "r-0",
            "daemon_instance_id": "d-1"
        },
        "info": {
            "id": "s-1",
            "external": false,
            "capabilities": {"resume": true, "fork": true},
            "name": "named",
            "agent": "claude",
            "agent_base": "claude",
            "cwd": "/work",
            "cwd_source": "osc7",
            "pid": 4242,
            "runtime": {
                "state": "live",
                "runtime_generation": "1",
                "worker_id": "w-1",
                "worker_instance_id": "wi-1",
                "started_at": "2026-01-01T00:00:00Z",
                "last_connected_at": "2026-01-01T00:00:01Z",
                "loss_reason": "none",
                "loss_cause": "user_manager_lost",
                "loss_detected_at": "2026-01-01T00:00:03Z",
                "loss_group": "lg-01J0000000000000000000000A",
                "exit": {
                    "cause": "oom_kill",
                    "signal": 15,
                    "code": 1,
                    "oom_killer": "kernel",
                    "memory_peak_bytes": 1024,
                    "ended_at": "2026-01-01T00:00:02Z"
                }
            },
            "cols": 120,
            "rows": 40,
            "state": "running",
            "state_source": "process",
            "activity": "working",
            "subagents": [{
                "id": "sub-1",
                "parent_id": "sub-0",
                "provider": "claude",
                "agent_type": "explore",
                "lifecycle": "running",
                "activity": "idle",
                "revision": "1",
                "started_at_ms": 1,
                "updated_at_ms": 2,
                "finished_at_ms": 3
            }],
            "active_agent": "claude",
            "active_agent_base": "claude",
            "active_agent_pid": 4243,
            "active_agent_session_id": "native-1",
            "active_agent_session_path": "/work/native.jsonl",
            "native_session_id": "native-1",
            "native_session_path": "/work/native.jsonl",
            "native_last_activity_at": "2026-01-01T00:00:01Z",
            "project_id": "p-1",
            "project_label": "repo",
            "is_linked_worktree": true,
            "repo": "/repo",
            "branch": "feat/x",
            "worktree_path": "/data/worktrees/s-1",
            "warnings": [{"kind": "fetch", "message": "fetch failed", "detail": "offline"}],
            "metadata": {"key": "value"},
            "spawned_by": {"session_id": "s-0", "daemon_id": "d-0"},
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:01Z",
            "exit_code": 0
        },
        "recovery": recovery,
        "native_identity_ordering": {
            "runtime_id": "r-1",
            "pid": 4242,
            "pid_start_identity": 7,
            "sequence": 9,
            "worker_sequence": 11
        },
        "runtime": {
            "state": "live",
            "worker_id": "w-1",
            "runtime_id": "r-1",
            "service_id": "s-1.g1",
            "generation": "g1",
            "executable": "/opt/pohunek/pohunek-sessiond",
            "reason": "none"
        },
        "active_agent_origin": "reported",
        "create_request": {"id": "req-1", "fingerprint": "v1:0123456789abcdef"},
        "launch_rights": {"owner_equivalent": true, "spawn_profiles": ["worker"]},
        "worker_process": {"pid": 4242, "start_identity": 987_654_321, "boot_identity": "boot-a"},
        "custody": {
            "epoch": 3, "state": "releasing", "move_id": "m-1",
            "peer": host_json(), "since": "2026-01-01T00:00:01Z"
        }
    });
    record["info"]["background"] = background_json();
    record["info"]["output_force_closed"] = json!(true);
    record["info"]["ended_at"] = json!("2026-01-01T00:00:01Z");
    record["info"]["agent_options"] = json!({"model": "sonnet"});
    record["info"]["skip_repo_hooks"] = json!(true);
    record["info"]["sandbox"] = sandbox_json();
    record
}

fn host_json() -> Value {
    json!({"host_id": "h-1", "overlay": "netbird", "peer_id": "peer-1", "label": "desk"})
}

fn move_json() -> Value {
    json!({
        "move_id": "m-1",
        "session_id": "s-1",
        "role": "source",
        "epoch_from": 2,
        "epoch_to": 3,
        "peer": host_json(),
        "step": "releasing",
        "manifest_digest": DIGEST,
        "reason": "peer unreachable",
        "requested_by": "owner",
        "outcome": "committed",
        "restart_on_rollback": true,
        "interrupted": true,
        "request": {
            "when": "wait_turn",
            "on_background": "end",
            "deadline_at": "2026-01-01T00:00:20Z"
        },
        "sent": {
            "tree_digest": DIGEST,
            "conversation": "/home/u/.agent/projects/p/r.jsonl",
            "companions": "/home/u/.agent/projects/p/r"
        },
        "notice_epoch": 4,
        "notice_owner": {
            "host_id": "host-a",
            "overlay": "netbird",
            "peer_id": "peer-a",
            "label": "laptop"
        },
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-01T00:00:01Z",
        "peer_acknowledged": true,
        "archived": true,
        "forgotten": true,
        "checkpoint_id": "c-1",
        "post_create": "pending",
        "schema_version": STORE_SCHEMA_VERSION
    })
}

/// A checkpoint record with every field set.
fn checkpoint_json() -> Value {
    let slot = |id: &str| {
        json!({
            "checkpoint_id": id,
            "epoch": 2,
            "captured_at": "2026-12-23T00:00:00Z",
            "manifest_digest": "digest",
            "prepared_commit": "commit",
            "repository": "github.com/acme/app",
            "kept_in": "/srv/app",
            "kept": [id],
            "bytes": 10,
            "chain_bytes": 20,
            "full_bytes": 10,
            "credential_files": [".env"],
        })
    };
    json!({
        "schema_version": STORE_SCHEMA_VERSION,
        "session_id": "s-1",
        "role": "source",
        "peer": {"host_id": "h-1", "overlay": "netbird", "peer_id": "p-1", "label": "desk"},
        "complete": slot("c-1"),
        "pending": slot("c-2"),
        "paused": "disk",
        "sent": [{"checkpoint_id": "c-2", "tree_digest": "tree", "conversation_bytes": 30}],
        "updated_at": "2026-12-23T00:00:00Z",
    })
}

#[expect(
    clippy::unneeded_field_pattern,
    reason = "naming every field with `_` is what makes a field change a compile error"
)]
fn assert_every_checkpoint_field_is_reviewed(record: &CheckpointRecord) {
    let CheckpointRecord {
        schema_version: _,
        session_id: _,
        role,
        peer,
        complete,
        pending: _,
        paused: _,
        sent,
        updated_at: _,
    } = record;
    for SentCheckpoint {
        checkpoint_id: _,
        tree_digest: _,
        conversation_bytes: _,
    } in sent
    {}
    let _: &MoveRole = role;
    let _: &HostRef = peer;
    if let Some(CheckpointSlot {
        checkpoint_id: _,
        epoch: _,
        captured_at: _,
        manifest_digest: _,
        prepared_commit: _,
        repository: _,
        kept_in: _,
        kept: _,
        bytes: _,
        chain_bytes: _,
        full_bytes: _,
        credential_files: _,
    }) = complete
    {}
}

#[expect(
    clippy::unneeded_field_pattern,
    reason = "naming every field with `_` is what makes a field change a compile error"
)]
fn assert_every_move_field_is_reviewed(record: &MoveRecord) {
    let MoveRecord {
        schema_version: _,
        move_id: _,
        session_id: _,
        role,
        epoch_from: _,
        epoch_to: _,
        peer,
        step,
        manifest_digest: _,
        reason: _,
        requested_by,
        outcome,
        restart_on_rollback: _,
        interrupted: _,
        request,
        sent,
        notice_epoch: _,
        notice_owner: _,
        created_at: _,
        updated_at: _,
        peer_acknowledged: _,
        archived: _,
        forgotten: _,
        checkpoint_id: _,
        post_create,
        peer_newer_work: _,
    } = record;
    let _: &MoveRole = role;
    let _: &MoveStep = step;
    let _: &MoveRequester = requested_by;
    let _: &Option<MoveOutcome> = outcome;
    let _: &Option<PostCreate> = post_create;
    if let Some(MoveRequest {
        when,
        on_background,
        deadline_at: _,
    }) = request
    {
        let _: (&MoveWhen, &BackgroundPolicy) = (when, on_background);
    }
    if let Some(SentContent {
        tree_digest: _,
        conversation: _,
        companions: _,
    }) = sent
    {}
    let HostRef {
        host_id: _,
        overlay: _,
        peer_id: _,
        label: _,
    } = peer;
}

/// A sandbox with every field set.
fn sandbox_json() -> Value {
    json!({
        "provider": "firecracker",
        "kind": "vm",
        "network": "public",
        "attestation": "channel",
        "login": "openai",
        "image": "ab12",
        "base_commit": "cd34",
        "branch": "sandbox/one",
        "result": {
            "commit": "ef56",
            "snapshot_state": "failed",
            "snapshot": "0a1b",
            "snapshot_failure": "disk full",
            "exported_at": "2026-01-01T00:00:00Z",
            "left_out": ["dep/x"],
            "left_out_omitted": 2
        },
        "fully_exported": true,
        "only_memory_left": true,
        "taken": {"commit": "ef56", "snapshot": "0a1b"}
    })
}

/// Fails to compile when a persisted struct gains, loses or renames a field.
#[expect(
    clippy::unneeded_field_pattern,
    clippy::too_many_lines,
    reason = "naming every field with `_` is what makes a field change a compile error"
)]
fn assert_every_field_is_reviewed(
    resume: &[ResumeBinding],
    worktree: &WorktreeBinding,
    project: &ProjectRecord,
    session: &SessionRecord,
) {
    for binding in resume {
        let ResumeBinding {
            session_id: _,
            name: _,
            agent: _,
            agent_base: _,
            cwd: _,
            cols: _,
            rows: _,
            native_session_id: _,
            native_session_path: _,
            project_id: _,
            is_linked_worktree: _,
            metadata: _,
            spawned_by: _,
            skip_repo_hooks: _,
            program: _,
            args: _,
            input_rules,
            native_launch: _,
            native_launch_unresolved: _,
            launch_binding: _,
            native_reference_provenance,
            profile_revision: _,
            agent_options: _,
            launch_checkout: _,
            context_pin: _,
        } = binding;
        let _: &NativeReferenceProvenance = native_reference_provenance;
        let StoredInputRules {
            bracketed_paste: _,
            submit_delay_ms: _,
            restricted: _,
            refuse_while_blocked: _,
        } = input_rules;
    }
    let WorktreeBinding {
        session_id: _,
        repository: _,
        branch: _,
        base_branch: _,
        branch_slug: _,
        path: _,
        agent: _,
        status,
        project_id: _,
        skip_repo_hooks: _,
        created_at: _,
        updated_at: _,
    } = worktree;
    let _: &WorktreeStatus = status;
    let ProjectRecord {
        git_common_dir: _,
        repo_root: _,
        custom_name: _,
        origin_url: _,
        default_base_branch: _,
        is_bare: _,
        source,
        added_at: _,
        last_used_at: _,
        allowed_hooks,
        declined_hooks,
        hooks_takeover: _,
        sandbox: _,
    } = project;
    let _: &ProjectSource = source;
    for RepoHookScript { event, sha256: _ } in allowed_hooks.iter().chain(declined_hooks) {
        let _: &RepoHookKind = event;
    }
    if let Some(SessionSandbox {
        provider,
        kind,
        network,
        attestation,
        login: _,
        login_use: _,
        image: _,
        base_commit: _,
        branch: _,
        result,
        fully_exported: _,
        only_memory_left: _,
        taken: _,
        refused: _,
    }) = session.info.sandbox.as_deref()
    {
        let _: (
            &SandboxProvider,
            &SandboxKind,
            &SandboxNetwork,
            &SandboxAttestation,
        ) = (provider, kind, network, attestation);
        if let Some(SandboxResult {
            commit: _,
            commits_failure: _,
            snapshot_state,
            snapshot: _,
            snapshot_failure: _,
            exported_at: _,
            left_out: _,
            left_out_omitted: _,
        }) = result
        {
            let _: &SandboxSnapshotState = snapshot_state;
        }
    }
    let SessionRecord {
        schema_version: _,
        session_id: _,
        desired_state,
        transaction,
        info,
        recovery: _,
        native_identity_ordering,
        runtime,
        active_agent_origin,
        create_request,
        launch_rights,
        worker_process,
        custody,
    } = session;
    if let Some(custody) = custody {
        let Custody {
            epoch: _,
            state,
            move_id: _,
            peer: _,
            since: _,
            may_hold_newer_work: _,
        } = &**custody;
        let _: &CustodyState = state;
    }
    let _: &DesiredState = desired_state;
    let _: &Option<ActiveAgentOrigin> = active_agent_origin;
    if let Some(LaunchRights {
        owner_equivalent: _,
        spawn_profiles: _,
    }) = launch_rights
    {}
    if let Some(WorkerProcess {
        pid: _,
        start_identity: _,
        boot_identity: _,
    }) = worker_process
    {}
    if let Some(request) = create_request {
        let CreateRequest {
            id: _,
            fingerprint: _,
        } = &**request;
    }
    if let Some(SessionTransaction {
        id: _,
        kind,
        phase,
        previous_worker_id: _,
        previous_worker_instance_id: _,
        daemon_instance_id: _,
    }) = transaction
    {
        let _: &TransactionKind = kind;
        let _: &String = phase;
    }
    if let Some(NativeIdentityOrdering {
        worker_instance_id: _,
        pid: _,
        pid_start_identity: _,
        sequence: _,
        worker_sequence: _,
    }) = native_identity_ordering
    {}
    let RuntimeRecord {
        state: record_state,
        worker_id: _,
        worker_instance_id: _,
        service_id: _,
        generation: _,
        executable: _,
        reason,
    } = runtime;
    let _: &Option<String> = reason;
    let _: &RuntimeState = record_state;
    let SessionInfo {
        id: _,
        external: _,
        capabilities,
        name: _,
        agent: _,
        agent_base: _,
        agent_display_name: _,
        agent_options: _,
        cwd: _,
        cwd_source,
        pid: _,
        runtime: session_runtime,
        cols: _,
        rows: _,
        state,
        state_source,
        activity,
        blocked_kind: _,
        agent_error: _,
        activity_epoch: _,
        activity_revision: _,
        initial_input: _,
        recovery_note: _,
        subagents,
        background,
        active_agent: _,
        active_agent_base: _,
        active_agent_pid: _,
        active_agent_session_id: _,
        active_agent_session_path: _,
        native_session_id: _,
        native_session_path: _,
        native_last_activity_at: _,
        project_id: _,
        project_label: _,
        is_linked_worktree: _,
        repo: _,
        branch: _,
        worktree_path: _,
        warnings,
        capability_refusals: _,
        children: _,
        placement: _,
        output_force_closed: _,
        // Never stored: the daemon publishes both from other records.
        custody: _,
        preparation: _,
        metadata: _,
        spawned_by: _,
        skip_repo_hooks: _,
        sandbox: _,
        attention_isolated_by: _,
        created_at: _,
        updated_at: _,
        ended_at: _,
        exit_code: _,
        attach_ownership: _,
    } = info;
    let _: &Option<CwdSource> = cwd_source;
    let _: &SessionState = state;
    let _: &StateSource = state_source;
    let _: &Option<AgentActivity> = activity;
    // `unknown_fields` serializes no key while it is empty, so the shape is the
    // two flags.
    let protocol::SessionCapabilities {
        resume: _,
        fork: _,
        unknown_fields: _,
    } = capabilities;
    if let Some(protocol::SessionRuntime {
        state: runtime_state,
        runtime_generation: _,
        worker_id: _,
        worker_instance_id: _,
        started_at: _,
        last_connected_at: _,
        loss_reason,
        exit,
        loss_cause,
        loss_detected_at,
        loss_group,
        generation_recorded: _,
    }) = session_runtime
    {
        let _: &RuntimeState = runtime_state;
        let _: &Option<String> = loss_reason;
        let _: &Option<String> = loss_cause;
        let _: &Option<String> = loss_detected_at;
        let _: &Option<String> = loss_group;
        if let Some(protocol::RuntimeExit {
            cause,
            signal: _,
            code: _,
            oom_killer,
            memory_peak_bytes: _,
            ended_at,
        }) = exit
        {
            let _: &String = cause;
            let _: &Option<String> = oom_killer;
            let _: &Option<String> = ended_at;
        }
    }
    for protocol::SubagentInfo {
        id: _,
        parent_id: _,
        provider: _,
        agent_type: _,
        lifecycle,
        activity,
        revision: _,
        started_at_ms: _,
        updated_at_ms: _,
        finished_at_ms: _,
    } in subagents
    {
        let _: &SubagentLifecycle = lifecycle;
        let _: &Option<AgentActivity> = activity;
    }
    if let Some(protocol::SessionBackground {
        revision: _,
        observed_at_ms: _,
        items,
    }) = background
    {
        for protocol::BackgroundItem {
            id: _,
            kind,
            provider_kind: _,
            status,
            agent_type: _,
            label: _,
            program: _,
            first_seen_ms: _,
            last_seen_ms: _,
        } in items
        {
            let _: &BackgroundKind = kind;
            let _: &BackgroundStatus = status;
        }
    }
    for protocol::SessionWarning {
        kind,
        message: _,
        detail: _,
    } in warnings
    {
        let _: &SessionWarningKind = kind;
    }
}

/// Serializes `record` the way the store writes it and returns the line as JSON.
fn stored_line(record: &Record) -> Value {
    let mut body = String::new();
    super::append_line(&mut body, record).expect("serialize record");
    serde_json::from_str(body.trim_end()).expect("stored line is json")
}

/// Deserializes `sample` into `T`, requires the serialized form to carry exactly
/// the sample's keys (so a populated field is never dropped) and returns it with
/// its key paths and string leaves.
fn typed<T>(sample: &Value, wrap: impl Fn(T) -> Record) -> (T, BTreeSet<String>, Leaves)
where
    T: serde::de::DeserializeOwned + Clone,
{
    let value: T = serde_json::from_value(sample.clone()).expect("sample deserializes");
    let line = stored_line(&wrap(value.clone()));
    let mut sample_paths = BTreeSet::new();
    let mut with_kind = sample.clone();
    with_kind["schema_version"] = json!(STORE_SCHEMA_VERSION);
    collect_paths("", &with_kind, &mut sample_paths);
    let mut actual = BTreeSet::new();
    collect_paths("", &line, &mut actual);
    actual.remove("kind");
    assert_eq!(
        actual, sample_paths,
        "the serialized record must carry exactly the keys of its populated sample"
    );
    let mut leaves = Leaves::new();
    let mut body = line;
    body.as_object_mut()
        .expect("stored line is an object")
        .remove("kind");
    collect_string_leaves("", &body, &mut leaves);
    (value, actual, leaves)
}

fn native_arg_values() -> Vec<String> {
    data_values!(
        NativeArg, None;
        NativeArg::Literal(..) => NativeArg::Literal("--flag".to_owned()),
        NativeArg::Reference => NativeArg::Reference,
    )
}

/// The `kind` tags of the store's line enum, one per record kind.
fn record_kind_values() -> Vec<String> {
    let resume = || serde_json::from_value::<ResumeBinding>(resume_builtin_json()).expect("resume");
    let worktree = || serde_json::from_value::<WorktreeBinding>(worktree_json()).expect("worktree");
    let project = || serde_json::from_value::<ProjectRecord>(project_json()).expect("project");
    let session =
        || Box::new(serde_json::from_value::<SessionRecord>(session_json()).expect("session"));
    data_values!(
        Record, Some("kind");
        Record::Session(..) => Record::Session(session()),
        Record::Resume(..) => Record::Resume(Box::new(resume())),
        Record::Worktree(..) => Record::Worktree(worktree()),
        Record::Project(..) => Record::Project(project()),
        Record::Move(..) => Record::Move(Box::new(
            serde_json::from_value::<MoveRecord>(move_json()).expect("move")
        )),
        Record::Checkpoint(..) => Record::Checkpoint(Box::new(
            serde_json::from_value::<CheckpointRecord>(checkpoint_json()).expect("checkpoint")
        )),
    )
}

fn binding_provenance_values() -> Vec<String> {
    let provenance = |sample: Value| {
        serde_json::from_value::<BindingProvenance>(sample["launch_binding"]["provenance"].clone())
            .expect("provenance sample deserializes")
    };
    data_values!(
        BindingProvenance, Some("kind");
        BindingProvenance::Builtin { .. } => provenance(resume_builtin_json()),
        BindingProvenance::Package { .. } => provenance(resume_package_json()),
    )
}

/// Records that embed a [`ResumeBinding`]: the resume record and a session's
/// `recovery`.
const RESUME_ROOTS: &[&str] = &["resume", "session.recovery"];

fn under(roots: &[&str], relative: &str) -> Vec<String> {
    roots
        .iter()
        .map(|root| format!("{root}.{relative}"))
        .collect()
}

#[expect(
    clippy::too_many_lines,
    reason = "one registration per persisted enum path"
)]
fn persisted_enums() -> Vec<EnumEntry> {
    let mut registry = Vec::new();
    let mut add = |paths: Vec<String>, values: Vec<String>| {
        registry.push(EnumEntry { paths, values });
    };
    let own = |path: &str| vec![path.to_owned()];

    add(
        own("session.desired_state"),
        unit_values!(DesiredState: Running, Stopped, Removed),
    );
    add(
        own("session.transaction.kind"),
        unit_values!(TransactionKind: Create, Stop, Recover, Remove),
    );
    add(
        vec!["project.sandbox".to_owned()],
        unit_values!(ProjectSandbox: Required, Off),
    );
    let runtime_state = || {
        unit_values!(
            RuntimeState: Starting, Live, Reconnecting, Terminal, Lost, Conflict, Incompatible; skip Unknown
        )
    };
    add(
        vec![
            "session.runtime.state".to_owned(),
            "session.info.runtime.state".to_owned(),
        ],
        runtime_state(),
    );
    add(
        own("session.active_agent_origin"),
        unit_values!(ActiveAgentOrigin: Reported, Observed),
    );
    add(
        own("session.info.state"),
        unit_values!(SessionState: Starting, Running, Stopped, Done, Failed),
    );
    add(
        own("session.info.state_source"),
        unit_values!(StateSource: OscTitle, OscProgress, Screen, Process, Report; skip Unknown),
    );
    add(
        vec![
            "session.info.activity".to_owned(),
            "session.info.subagents[].activity".to_owned(),
        ],
        unit_values!(AgentActivity: Working, Blocked, Idle; skip Unknown),
    );
    add(
        own("session.info.cwd_source"),
        unit_values!(CwdSource: Launch, Procwatch, Osc7; skip Unknown),
    );
    add(
        own("session.info.subagents[].lifecycle"),
        unit_values!(SubagentLifecycle: Running, Completed, Failed, Cancelled, Lost; skip Unknown),
    );
    add(
        own("session.info.background.items[].kind"),
        unit_values!(
            BackgroundKind: Subagent, Workflow, Shell, Monitor, McpTask, Teammate, Dream,
            AutoModeScan, MemoryImport, CloudSession, Other
        ),
    );
    add(
        own("session.info.background.items[].status"),
        unit_values!(BackgroundStatus: Running, Pending, Other),
    );
    add(
        own("session.info.warnings[].kind"),
        unit_values!(
            SessionWarningKind: Fetch, BaseBranchFallback, SetupScript, Hook, NativeRecovery,
            BranchAheadOfRemote, RuntimeVersionUntested, UncommittedOutside,
            SandboxToolLeftOut, SandboxStartsAtRoot; skip Unknown
        ),
    );
    add(
        own("session.info.sandbox.provider"),
        unit_values!(SandboxProvider: Firecracker; skip Unknown),
    );
    add(
        own("session.info.sandbox.kind"),
        unit_values!(SandboxKind: Vm; skip Unknown),
    );
    add(
        own("session.info.sandbox.network"),
        unit_values!(SandboxNetwork: Public, List; skip Unknown),
    );
    add(
        own("session.info.sandbox.result.snapshot_state"),
        unit_values!(SandboxSnapshotState: Clean, Taken, Failed; skip Unknown),
    );
    add(
        own("session.info.sandbox.attestation"),
        unit_values!(SandboxAttestation: Channel; skip Unknown),
    );
    add(
        own("worktree.status"),
        unit_values!(WorktreeStatus: Active, Merged, Deleted),
    );
    add(
        own("project.source"),
        unit_values!(ProjectSource: Auto, Manual; skip Unknown),
    );
    add(
        own("project.allowed_hooks[].event"),
        unit_values!(
            RepoHookKind: PreCreate, PostCreate, PreRemove, PostRemove, SessionStart,
            SessionStop, AgentState; skip Unknown
        ),
    );
    add(
        own("project.declined_hooks[].event"),
        unit_values!(
            RepoHookKind: PreCreate, PostCreate, PreRemove, PostRemove, SessionStart,
            SessionStop, AgentState; skip Unknown
        ),
    );

    add(
        under(RESUME_ROOTS, "native_launch.reference_kind"),
        unit_values!(SessionRefKind: Id, Path),
    );
    for relative in [
        "native_launch.resume_args[]",
        "native_launch.assigned.launch_args[]",
    ] {
        add(under(RESUME_ROOTS, relative), native_arg_values());
    }
    add(
        under(RESUME_ROOTS, "native_launch.assigned.existence.check"),
        unit_values!(ExistenceCheckKind: None, File),
    );
    add(
        under(RESUME_ROOTS, "native_launch.assigned.existence.name_match"),
        unit_values!(NameMatch: Exact, EndsWith),
    );
    add(
        under(
            RESUME_ROOTS,
            "native_launch.assigned.existence.relocating_settings[].base",
        ),
        unit_values!(SettingsBase: Root, Cwd),
    );
    add(
        under(RESUME_ROOTS, "launch_binding.provenance.kind"),
        binding_provenance_values(),
    );
    add(
        under(RESUME_ROOTS, "native_reference_provenance"),
        unit_values!(NativeReferenceProvenance: Reported, Assigned),
    );
    let custody_state = unit_values!(
        CustodyState: Owner, Fenced, Releasing, Away, Superseded, Conflict; skip Unknown
    );
    add(own("session.custody.state"), custody_state);
    add(own("move.role"), unit_values!(MoveRole: Source, Target));
    add(
        own("checkpoint.role"),
        unit_values!(MoveRole: Source, Target),
    );
    add(
        own("move.step"),
        unit_values!(
            MoveStep: Requested, Waiting, Fenced, Stopping, Captured, Staged, Releasing, Away,
            RolledBack, TakenBack, Staging, Committed, Starting, Running, NeedsAttention,
            StartFailed, Revoked; skip Unknown
        ),
    );
    add(
        own("move.request.when"),
        unit_values!(MoveWhen: Idle, WaitTurn, Now),
    );
    add(
        own("move.request.on_background"),
        unit_values!(BackgroundPolicy: Refuse, End),
    );
    add(
        own("move.requested_by"),
        unit_values!(MoveRequester: Owner, Session, Lid),
    );
    add(
        own("move.outcome"),
        unit_values!(MoveOutcome: Committed, Revoked),
    );
    add(
        own("move.post_create"),
        unit_values!(PostCreate: Pending, Started, Failed, Done),
    );
    registry
}

/// Free-text leaves of a resume binding, relative to each of [`RESUME_ROOTS`].
const RESUME_FREE: &[&str] = &[
    "session_id",
    "name",
    "agent",
    "agent_base",
    "cwd",
    "native_session_id",
    "native_session_path",
    "project_id",
    "launch_checkout.cwd",
    "launch_checkout.project_id",
    "metadata.*",
    "spawned_by.session_id",
    "spawned_by.daemon_id",
    "program",
    "args[]",
    "native_launch.resume_args[].literal",
    "native_launch.assigned.launch_args[].literal",
    "native_launch.assigned.existence.root_env",
    "native_launch.assigned.existence.root_home",
    "native_launch.assigned.existence.dir",
    "native_launch.assigned.existence.file_name",
    "native_launch.assigned.existence.store_env",
    "native_launch.assigned.existence.relocating_args[]",
    "native_launch.assigned.existence.relocating_settings[].path",
    "native_launch.assigned.existence.relocating_settings[].key",
    "launch_binding.runtime_id",
    "launch_binding.provenance.package.id",
    "launch_binding.provenance.package.version",
    "launch_binding.provenance.descriptor_digest",
    "launch_binding.provenance.package_digest",
    "context_pin",
    "profile_revision",
    // Option and choice ids are names the owner's profile declares. The leaf
    // normalizer folds only `metadata` maps, so the entry names the sample's
    // option id.
    "agent_options.model",
];
/// Free-text leaves of the other record kinds, by full path.
const ABSOLUTE_FREE: &[&str] = &[
    "worktree.session_id",
    "worktree.repository",
    "worktree.branch",
    "worktree.base_branch",
    "worktree.branch_slug",
    "worktree.path",
    "worktree.agent",
    "worktree.project_id",
    "worktree.created_at",
    "worktree.updated_at",
    "project.git_common_dir",
    "project.repo_root",
    "project.custom_name",
    "project.origin_url",
    "project.default_base_branch",
    "project.added_at",
    "project.last_used_at",
    "project.allowed_hooks[].sha256",
    "project.declined_hooks[].sha256",
    "session.session_id",
    "session.transaction.id",
    "session.transaction.phase",
    "session.transaction.previous_worker_id",
    "session.transaction.previous_runtime_id",
    "session.transaction.daemon_instance_id",
    "session.info.id",
    "session.info.name",
    "session.info.agent",
    "session.info.agent_base",
    "session.info.cwd",
    "session.info.sandbox.login",
    "session.info.sandbox.image",
    "session.info.sandbox.base_commit",
    "session.info.sandbox.branch",
    "session.info.sandbox.result.commit",
    "session.info.sandbox.result.snapshot",
    "session.info.sandbox.result.snapshot_failure",
    "session.info.sandbox.result.exported_at",
    "session.info.sandbox.result.left_out[]",
    "session.info.sandbox.taken.commit",
    "session.info.sandbox.taken.snapshot",
    "session.info.runtime.runtime_generation",
    "session.info.runtime.worker_id",
    "session.info.runtime.worker_instance_id",
    "session.info.runtime.started_at",
    "session.info.runtime.last_connected_at",
    "session.info.runtime.loss_reason",
    "session.info.runtime.exit.cause",
    "session.info.runtime.exit.oom_killer",
    "session.info.runtime.exit.ended_at",
    "session.info.runtime.loss_cause",
    "session.info.runtime.loss_detected_at",
    "session.info.runtime.loss_group",
    "session.info.subagents[].id",
    "session.info.subagents[].parent_id",
    "session.info.subagents[].provider",
    "session.info.subagents[].agent_type",
    "session.info.subagents[].revision",
    "session.info.active_agent",
    "session.info.active_agent_base",
    "session.info.active_agent_session_id",
    "session.info.active_agent_session_path",
    "session.info.native_session_id",
    "session.info.native_session_path",
    "session.info.native_last_activity_at",
    "session.info.project_id",
    "session.info.project_label",
    "session.info.repo",
    "session.info.branch",
    "session.info.worktree_path",
    "session.info.warnings[].message",
    "session.info.warnings[].detail",
    "session.info.metadata.*",
    "session.info.agent_options.model",
    "session.info.spawned_by.session_id",
    "session.info.spawned_by.daemon_id",
    "session.info.created_at",
    "session.info.updated_at",
    "session.info.ended_at",
    "session.info.background.revision",
    "session.info.background.items[].id",
    "session.info.background.items[].provider_kind",
    "session.info.background.items[].agent_type",
    "session.info.background.items[].label",
    "session.info.background.items[].program",
    "session.native_identity_ordering.runtime_id",
    "session.create_request.id",
    "session.worker_process.boot_identity",
    "session.create_request.fingerprint",
    "session.launch_rights.spawn_profiles[]",
    "session.runtime.worker_id",
    "session.runtime.runtime_id",
    "session.runtime.service_id",
    "session.runtime.generation",
    "session.runtime.executable",
    "session.runtime.reason",
    "session.custody.move_id",
    "session.custody.since",
    "session.custody.peer.host_id",
    "session.custody.peer.overlay",
    "session.custody.peer.peer_id",
    "session.custody.peer.label",
    "checkpoint.session_id",
    "checkpoint.peer.host_id",
    "checkpoint.peer.overlay",
    "checkpoint.peer.peer_id",
    "checkpoint.peer.label",
    "checkpoint.complete.checkpoint_id",
    "checkpoint.complete.captured_at",
    "checkpoint.complete.manifest_digest",
    "checkpoint.complete.prepared_commit",
    "checkpoint.complete.repository",
    "checkpoint.complete.kept_in",
    "checkpoint.complete.kept[]",
    "checkpoint.complete.credential_files[]",
    "checkpoint.pending.checkpoint_id",
    "checkpoint.pending.captured_at",
    "checkpoint.pending.manifest_digest",
    "checkpoint.pending.prepared_commit",
    "checkpoint.pending.repository",
    "checkpoint.pending.kept_in",
    "checkpoint.pending.kept[]",
    "checkpoint.pending.credential_files[]",
    "checkpoint.paused",
    "move.checkpoint_id",
    "checkpoint.sent[].checkpoint_id",
    "checkpoint.sent[].tree_digest",
    "checkpoint.updated_at",
    "move.move_id",
    "move.session_id",
    "move.peer.host_id",
    "move.peer.overlay",
    "move.peer.peer_id",
    "move.peer.label",
    "move.notice_owner.host_id",
    "move.notice_owner.overlay",
    "move.notice_owner.peer_id",
    "move.notice_owner.label",
    "move.manifest_digest",
    "move.request.deadline_at",
    "move.sent.tree_digest",
    "move.sent.conversation",
    "move.sent.companions",
    "move.reason",
    "move.created_at",
    "move.updated_at",
];

/// String-valued leaves that are not a closed enum: ids, paths, timestamps,
/// digests, provider strings, argument literals, user metadata (`metadata.*`),
/// and the open-string fields an older reader cannot reject
/// (`transaction.phase`, `runtime.reason`, `info.runtime.loss_reason`,
/// `info.runtime.loss_cause`, `info.runtime.loss_detected_at`,
/// `info.runtime.loss_group`, `info.runtime.exit.cause`, `exit.oom_killer`,
/// `exit.ended_at`). Each entry lists the leaf paths it covers; an
/// entry that matches no sample leaf fails the guard.
fn free_text() -> Vec<Vec<String>> {
    let mut entries: Vec<Vec<String>> = RESUME_FREE
        .iter()
        .map(|relative| under(RESUME_ROOTS, relative))
        .collect();
    entries.extend(ABSOLUTE_FREE.iter().map(|path| vec![(*path).to_owned()]));
    entries
}

/// The recursive key set and enum value set of every persisted record kind, one
/// `kind.path` or `kind.path=value` per line.
fn current_shape() -> BTreeSet<String> {
    let (mut shape, leaves) = sampled_shape();
    let values = classify_leaves(&leaves, &persisted_enums(), &free_text())
        .unwrap_or_else(|message| panic!("{message}"));
    shape.extend(values);

    let labels: BTreeSet<String> = shape
        .iter()
        .filter(|line| !line.contains('.'))
        .cloned()
        .collect();
    let tags = record_kind_values();
    assert_eq!(
        tags.iter().cloned().collect::<BTreeSet<_>>(),
        labels,
        "the sampled record kinds must be exactly the serialized `kind` tags of `Record`"
    );
    shape.extend(tags.into_iter().map(|tag| format!("record.kind={tag}")));
    shape
}

/// Key lines and string leaves (prefixed with the record kind) of every sample.
fn sampled_shape() -> (BTreeSet<String>, Leaves) {
    let mut shape = BTreeSet::new();
    let mut leaves = Leaves::new();
    let mut label = |kind: &str, paths: BTreeSet<String>, found: Leaves| {
        shape.insert(kind.to_owned());
        shape.extend(paths.into_iter().map(|path| format!("{kind}.{path}")));
        for (path, values) in found {
            leaves
                .entry(format!("{kind}.{path}"))
                .or_default()
                .extend(values);
        }
    };

    let (resume_a, paths_a, leaves_a) = typed::<ResumeBinding>(&resume_builtin_json(), |binding| {
        Record::Resume(Box::new(binding))
    });
    let (resume_b, paths_b, leaves_b) = typed::<ResumeBinding>(&resume_package_json(), |binding| {
        Record::Resume(Box::new(binding))
    });
    let mut resume_leaves = leaves_a;
    for (path, values) in leaves_b {
        resume_leaves.entry(path).or_default().extend(values);
    }
    label(
        "resume",
        paths_a.union(&paths_b).cloned().collect(),
        resume_leaves,
    );
    let (worktree, paths, found) = typed::<WorktreeBinding>(&worktree_json(), Record::Worktree);
    label("worktree", paths, found);
    let (project, paths, found) = typed::<ProjectRecord>(&project_json(), Record::Project);
    label("project", paths, found);
    let (moved, paths, found) =
        typed::<MoveRecord>(&move_json(), |record| Record::Move(Box::new(record)));
    label("move", paths, found);
    assert_every_move_field_is_reviewed(&moved);
    let (checkpoint, paths, found) = typed::<CheckpointRecord>(&checkpoint_json(), |record| {
        Record::Checkpoint(Box::new(record))
    });
    label("checkpoint", paths, found);
    assert_every_checkpoint_field_is_reviewed(&checkpoint);
    let wrap = |record| Record::Session(Box::new(record));
    let (session, session_paths, mut session_leaves) =
        typed::<SessionRecord>(&session_json(), wrap);
    let (_, builtin_paths, builtin_leaves) = typed::<SessionRecord>(&session_builtin_json(), wrap);
    for (path, values) in builtin_leaves {
        session_leaves.entry(path).or_default().extend(values);
    }
    label(
        "session",
        session_paths.union(&builtin_paths).cloned().collect(),
        session_leaves,
    );

    assert_every_field_is_reviewed(&[resume_a, resume_b], &worktree, &project, &session);
    (shape, leaves)
}

/// Compares `actual` with the snapshot kept for `version`.
fn check_shape(
    version: u32,
    actual: &BTreeSet<String>,
    snapshots: &[(u32, &str)],
) -> Result<(), String> {
    let follow_up = format!("add a MIGRATIONS step from schema {version}");
    check_snapshot(
        &SnapshotGuard {
            record: "store record",
            bump: "schema",
            constant: "STORE_SCHEMA_VERSION",
            fixture: "crates/daemon-store/src/fixtures/shape/schema-<N>.txt",
            follow_up: &follow_up,
        },
        version,
        actual,
        snapshots,
    )
}

#[test]
fn the_persisted_record_shape_matches_the_snapshot_of_the_current_schema() {
    if let Err(message) = check_shape(STORE_SCHEMA_VERSION, &current_shape(), SHAPE_SNAPSHOTS) {
        panic!("{message}");
    }
}

#[test]
fn a_changed_shape_without_a_new_snapshot_is_reported_as_an_unbumped_change() {
    let mut shape = current_shape();
    shape.insert("resume.a_new_field".to_owned());
    let message = check_shape(STORE_SCHEMA_VERSION, &shape, SHAPE_SNAPSHOTS)
        .expect_err("an added field must fail the guard");
    assert!(message.contains("without a schema bump"), "{message}");
    assert!(message.contains("resume.a_new_field"), "{message}");

    let mut shape = current_shape();
    assert!(shape.remove("resume.native_launch"));
    let message = check_shape(STORE_SCHEMA_VERSION, &shape, SHAPE_SNAPSHOTS)
        .expect_err("a removed field must fail the guard");
    assert!(message.contains("resume.native_launch"), "{message}");
}

#[test]
fn a_bumped_schema_without_a_snapshot_is_reported() {
    let message = check_shape(STORE_SCHEMA_VERSION + 1, &current_shape(), SHAPE_SNAPSHOTS)
        .expect_err("a new schema needs its own snapshot");
    assert!(message.contains("has no snapshot"), "{message}");
    assert!(
        message.contains(&format!(
            "crates/daemon-store/src/fixtures/shape/schema-{}.txt",
            STORE_SCHEMA_VERSION + 1
        )),
        "{message}"
    );
}

#[test]
fn every_older_schema_has_a_migration_step() {
    for version in 1..STORE_SCHEMA_VERSION {
        assert!(
            MIGRATIONS.iter().any(|migration| migration.from == version),
            "schema {version} has no migration step to schema {}",
            version + 1
        );
    }
    assert!(
        MIGRATIONS
            .iter()
            .all(|migration| migration.from < STORE_SCHEMA_VERSION),
        "a migration step starts at or above the current schema"
    );
}

#[test]
fn every_snapshot_belongs_to_a_schema_up_to_the_current_one() {
    assert!(
        SHAPE_SNAPSHOTS
            .iter()
            .any(|(version, _)| *version == STORE_SCHEMA_VERSION),
        "the current schema has no snapshot"
    );
    assert!(SHAPE_SNAPSHOTS
        .iter()
        .all(|(version, _)| *version <= STORE_SCHEMA_VERSION));
}

#[test]
fn a_changed_enum_value_set_is_reported_as_an_unbumped_change() {
    let mut shape = current_shape();
    shape.insert("session.info.activity=future".to_owned());
    let message = check_shape(STORE_SCHEMA_VERSION, &shape, SHAPE_SNAPSHOTS)
        .expect_err("an added enum value must fail the guard");
    assert!(message.contains("without a schema bump"), "{message}");
    assert!(
        message.contains("session.info.activity=future"),
        "{message}"
    );

    let mut shape = current_shape();
    assert!(shape.remove("project.source=manual"));
    let message = check_shape(STORE_SCHEMA_VERSION, &shape, SHAPE_SNAPSHOTS)
        .expect_err("a removed enum value must fail the guard");
    assert!(message.contains("project.source=manual"), "{message}");
}

#[test]
fn an_unknown_variant_contributes_no_value() {
    let shape = current_shape();
    assert!(
        shape.iter().all(|line| !line.ends_with("=unknown")),
        "an `Unknown` variant must never be a snapshot value"
    );
    // The fallback variants that are real persisted values stay in the snapshot.
    assert!(shape.contains("session.info.background.items[].kind=other"));
    assert!(shape.contains("session.info.background.items[].status=other"));
}

#[test]
fn an_unclassified_string_leaf_fails_the_guard() {
    let (_, mut leaves) = sampled_shape();
    leaves
        .entry("session.info.new_enum_field".to_owned())
        .or_default()
        .insert("a".to_owned());
    let message = classify_leaves(&leaves, &persisted_enums(), &free_text())
        .expect_err("an unclassified leaf must fail");
    assert!(message.contains("session.info.new_enum_field"), "{message}");
}

#[test]
fn a_sample_value_outside_its_enum_fails_the_guard() {
    let (_, mut leaves) = sampled_shape();
    leaves
        .get_mut("session.info.activity")
        .expect("activity leaf")
        .insert("future".to_owned());
    let message = classify_leaves(&leaves, &persisted_enums(), &free_text())
        .expect_err("a value outside the enum must fail");
    assert!(
        message.contains("session.info.activity=future"),
        "{message}"
    );
}

#[test]
fn a_registry_entry_without_a_leaf_fails_the_guard() {
    let (_, mut leaves) = sampled_shape();
    leaves.remove("project.source");
    let message = classify_leaves(&leaves, &persisted_enums(), &free_text())
        .expect_err("an enum path without a leaf must fail");
    assert!(message.contains("project.source"), "{message}");

    let (_, leaves) = sampled_shape();
    let mut free = free_text();
    free.push(vec!["session.info.removed_field".to_owned()]);
    let message = classify_leaves(&leaves, &persisted_enums(), &free)
        .expect_err("a free-text entry without a leaf must fail");
    assert!(message.contains("session.info.removed_field"), "{message}");
}

/// Externally tagged enum standing in for a persisted one that gained a variant.
#[derive(Debug, PartialEq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum ArgWithNewVariant {
    Literal(String),
    Reference,
    Env(String),
}

#[test]
fn a_data_variant_contributes_its_variant_name_as_a_value() {
    let current = string_values(
        &[NativeArg::Literal("x".to_owned()), NativeArg::Reference],
        None,
    );
    assert_eq!(current, ["literal", "reference"]);
    let shape = current_shape();
    assert!(shape.contains("session.recovery.native_launch.resume_args[]=literal"));
    assert!(shape.contains("resume.native_launch.resume_args[]=reference"));

    let extended = string_values(
        &[
            ArgWithNewVariant::Literal("x".to_owned()),
            ArgWithNewVariant::Reference,
            ArgWithNewVariant::Env("HOME".to_owned()),
        ],
        None,
    );
    assert_eq!(extended, ["env", "literal", "reference"]);

    let mut shape = current_shape();
    shape.insert("resume.native_launch.resume_args[]=env".to_owned());
    let message = check_shape(STORE_SCHEMA_VERSION, &shape, SHAPE_SNAPSHOTS)
        .expect_err("a new data variant must fail the guard");
    assert!(message.contains("resume_args[]=env"), "{message}");
}
