//! Loss groups and the recovery preflight through the public control socket,
//! real workers and the Rust client.
//!
//! A host-wide loss is produced the way an out-of-memory kill produces it: the
//! daemon is stopped, every live worker is killed, and the daemon starts
//! again over the worker journals the workers left, so one startup reconcile
//! pass classifies every runtime as lost.

// Rust guideline compliant 2026-06-26

use super::*;

use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use pohunek_client::MemberOutcome;
use protocol::{RecoveryOutcome, SessionLossGroupsResult};

const REFERENCE_A: &str = "fixture-loss-a";
const REFERENCE_B: &str = "fixture-loss-b";
const REFERENCE_C: &str = "fixture-loss-c";
const REFERENCE_D: &str = "fixture-loss-d";
const NOT_RESUMABLE_PROFILE: &str = "claude-not-resumable";
const NOT_RESUMABLE_CODE: &str = "agent_not_resumable";
const MISSING_REFERENCE_CODE: &str = "agent_native_reference_missing";
const NOT_RECOVERABLE_CODE: &str = "session_runtime_not_recoverable";
/// Directory below the daemon's socket directory that holds the worker state
/// copied across a restart.
const KEPT_WORKER_STATE: &str = "kept-worker-state";
/// Copies of the worker state a restart takes before giving up; a worker may
/// rewrite a journal while the copy runs.
const COPY_ATTEMPTS: u32 = 5;
/// How long the daemon keeps reconnecting before it classifies a killed
/// worker, short so a live loss shows within a moment.
const LIVE_LOSS_CONNECT_DEADLINE: Duration = Duration::from_millis(500);
/// The smallest configurable loss group window, so two losses detected one
/// after the other never share a group.
const SHORTEST_LOSS_GROUP_WINDOW: Duration = Duration::from_millis(1);
/// Mode of the state directories the restarted daemon's supervisor accepts.
const PRIVATE_DIRECTORY_MODE: u32 = 0o700;

/// The sessions of one host-wide loss.
struct Incident {
    /// Resumes: its transcript exists.
    resumable: SessionId,
    /// A second one that resumes.
    resumable_two: SessionId,
    /// Its profile switches native recovery off.
    not_resumable: SessionId,
    /// Its transcript is gone.
    missing_transcript: SessionId,
    /// Never reported a conversation.
    no_reference: SessionId,
}

impl Incident {
    fn all(&self) -> [SessionId; 5] {
        [
            self.resumable.clone(),
            self.resumable_two.clone(),
            self.not_resumable.clone(),
            self.missing_transcript.clone(),
            self.no_reference.clone(),
        ]
    }
}

fn by_id(left: &SessionId, right: &SessionId) -> std::cmp::Ordering {
    left.0.cmp(&right.0)
}

fn sorted(mut ids: Vec<SessionId>) -> Vec<SessionId> {
    ids.sort_by(by_id);
    ids
}

/// Copies `from` to `to`, which must not exist, retrying while a worker
/// rewrites a journal.
fn copy_worker_state(from: &Path, to: &Path) {
    // The supervisor refuses a state directory that is not owner-private.
    std::os::unix::fs::DirBuilderExt::mode(
        std::fs::DirBuilder::new().recursive(true),
        PRIVATE_DIRECTORY_MODE,
    )
    .create(to.parent().expect("a parent"))
    .expect("create the parent");
    for _ in 0..COPY_ATTEMPTS {
        let _ = std::fs::remove_dir_all(to);
        let copied = std::process::Command::new("cp")
            .arg("-a")
            .arg(from)
            .arg(to)
            .status()
            .expect("run cp");
        if copied.success() {
            return;
        }
    }
    panic!("copy the worker state {}", from.display());
}

/// A worker process the journal names, with the start identity it recorded.
type WorkerTarget = (u32, String);

/// Kills the worker only while the process at `pid` still has the start
/// identity its journal recorded, so a pid another test reused is never hit.
fn kill_worker(target: &WorkerTarget) {
    let (pid, start_identity) = target;
    let Ok(Some(identity)) = HostInspector::new().identity(*pid) else {
        return;
    };
    if identity.start_identity.get().to_string() == *start_identity {
        let _ = kill(
            Pid::from_raw(i32::try_from(*pid).expect("pid fits")),
            Signal::SIGKILL,
        );
    }
}

impl ClaudeRig {
    /// Starts a session of `agent` whose fixture hook reported `reference`.
    async fn start_agent_with_reference(&mut self, agent: &str, reference: &str) -> SessionId {
        let mut params = session_params_in(self.cwd.to_path_buf());
        agent.clone_into(&mut params.agent);
        let session: SessionInfo = serde_json::from_value(ok_payload(
            create_session_with_params(&mut self.control, params).await,
        ))
        .expect("create a Claude session");
        let id = session.id;
        self.additional_sessions.push(id.clone());
        // A profile without native recovery records no conversation, so
        // nothing of the hook report would show on the session.
        if agent != NOT_RESUMABLE_PROFILE {
            self.report_for(&id, "startup", reference).await;
        }
        id
    }

    /// How many version probes the fixture program has answered so far.
    fn version_probes(&self) -> usize {
        std::fs::read_to_string(&self.version_probe_log).map_or(0, |log| log.lines().count())
    }

    /// Adds a profile of the fixture agent that switches native recovery off.
    fn write_not_resumable_profile(&self) {
        let profile = std::fs::read_to_string(self.agents.join("claude-fixture.toml"))
            .expect("read the fixture profile");
        std::fs::write(
            self.agents.join(format!("{NOT_RESUMABLE_PROFILE}.toml")),
            format!("{profile}\n[resume]\nresumable = false\n"),
        )
        .expect("write the not resumable profile");
    }

    /// The worker processes of every generation `id` has journaled.
    fn worker_targets_of(&self, id: &SessionId) -> Vec<WorkerTarget> {
        let Ok(entries) = std::fs::read_dir(self.worker_state_root.join(id.0.as_str())) else {
            return Vec::new();
        };
        entries
            .filter_map(std::result::Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|name| name == "json"))
            .filter_map(|path| std::fs::read(path).ok())
            .filter_map(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .filter_map(|journal| {
                let pid = u32::try_from(journal["worker_pid"].as_u64()?).ok()?;
                Some((pid, journal["worker_start_identity"].as_str()?.to_owned()))
            })
            .collect()
    }

    /// The workers of every session whose runtime is live now.
    async fn live_workers(&mut self) -> Vec<WorkerTarget> {
        let mut targets = Vec::new();
        for session in listed_sessions(&mut self.control).await {
            let live = session
                .runtime
                .as_ref()
                .is_some_and(|runtime| runtime.state == protocol::RuntimeState::Live);
            if live {
                targets.extend(self.worker_targets_of(&session.id));
            }
        }
        targets
    }

    /// Stops the daemon, kills every live worker, and starts the daemon
    /// again over the worker journals they left.
    ///
    /// Boxed: the rig holds the session registry, whose future grew past the
    /// `large_futures` limit.
    pub(super) async fn lose_and_restart(self) -> Self {
        self.lose_and_restart_editing(|_| {}).await
    }

    /// [`Self::lose_and_restart`] with `edit` applied to the durable store
    /// while no daemon runs.
    async fn lose_and_restart_editing(mut self, edit: impl FnOnce(&Path)) -> Self {
        let doomed = self.live_workers().await;
        let kept = self.socket.dir.join(KEPT_WORKER_STATE);
        copy_worker_state(&self.worker_state_root, &kept);
        Box::pin(async move {
            let Self {
                socket,
                control,
                shutdown,
                server,
                ..
            } = self;
            drop(control);
            let _ = shutdown.send(());
            server.await.expect("control server stops");
            for target in &doomed {
                kill_worker(target);
            }
            edit(&self.store_path);
            let home = pohunek_test_support::tempdir_with_prefix("pw-h-")
                .expect("create the restarted worker home");
            let home_path = home.path().to_path_buf();
            let state_root = home_path.join("state/pohunek/workers");
            copy_worker_state(&kept, &state_root);
            let served = serve_official_runtimes_at(
                &socket,
                "0.0.0",
                self.registry_config.clone(),
                support::hermetic_environment_source(),
                false,
                &home_path,
                Some(home),
            )
            .await;
            let control = connect(&socket).await;
            Self {
                socket,
                control,
                shutdown: served.shutdown,
                server: served.handle,
                worker_state_root: state_root,
                ..self
            }
        })
        .await
    }

    /// Kills whatever still runs and stops the daemon.
    pub(super) async fn abandon(mut self) {
        for target in self.live_workers().await {
            kill_worker(&target);
        }
        self.stop_daemon().await;
    }

    async fn loss_groups(&mut self, params: Value) -> SessionLossGroupsResult {
        let request = Request::make("loss-groups", method::SESSION_LOSS_GROUPS, params);
        serde_json::from_value(ok_payload(exchange(&mut self.control, &request).await))
            .expect("session.loss_groups result")
    }

    /// Kills the worker of `id` while the daemon runs, and
    /// waits until the daemon classifies the runtime as lost.
    pub(super) async fn kill_live_and_wait_lost(&mut self, id: &SessionId) {
        for target in self.worker_targets_of(id) {
            kill_worker(&target);
        }
        let control = tokio::sync::Mutex::new(&mut self.control);
        wait_until(
            "the daemon to classify the killed worker as lost",
            || async {
                let mut control = control.lock().await;
                let runtime = inspect_session(&mut control, id).await.runtime?;
                (runtime.state == protocol::RuntimeState::Lost).then_some(())
            },
        )
        .await;
    }

    async fn runtime_of(&mut self, id: &SessionId) -> protocol::SessionRuntime {
        inspect_session(&mut self.control, id)
            .await
            .runtime
            .expect("the session has a runtime")
    }
}

/// Two resumable sessions, one whose profile refuses recovery, one whose
/// transcript is missing, and the rig's own session, which never reported a
/// conversation.
async fn start_incident(rig: &mut ClaudeRig) -> Incident {
    rig.write_not_resumable_profile();
    rig.transcript(REFERENCE_A);
    rig.transcript(REFERENCE_D);
    let resumable = rig
        .start_agent_with_reference("claude-fixture", REFERENCE_A)
        .await;
    let not_resumable = rig
        .start_agent_with_reference(NOT_RESUMABLE_PROFILE, REFERENCE_B)
        .await;
    let missing_transcript = rig
        .start_agent_with_reference("claude-fixture", REFERENCE_C)
        .await;
    let resumable_two = rig
        .start_agent_with_reference("claude-fixture", REFERENCE_D)
        .await;
    Incident {
        resumable,
        resumable_two,
        not_resumable,
        missing_transcript,
        no_reference: rig.session.id.clone(),
    }
}

fn detected_at(runtime: &protocol::SessionRuntime) -> OffsetDateTime {
    OffsetDateTime::parse(
        runtime
            .loss_detected_at
            .as_deref()
            .expect("a lost runtime records when it was detected"),
        &Rfc3339,
    )
    .expect("RFC 3339 detection time")
}

fn store_bytes(rig: &ClaudeRig) -> Vec<u8> {
    std::fs::read(&rig.store_path).expect("read the durable store")
}

/// Every session lost in one startup pass shares one group and a detection
/// time that is not earlier than the restart.
#[tokio::test]
async fn sessions_lost_in_one_startup_pass_share_a_loss_group() {
    let mut rig = ClaudeRig::new("loss-group-startup").await;
    let incident = start_incident(&mut rig).await;

    let before_restart = OffsetDateTime::now_utc()
        .replace_nanosecond(0)
        .expect("whole seconds");
    let mut rig = rig.lose_and_restart().await;

    let mut groups = Vec::new();
    for id in incident.all() {
        let runtime = rig.runtime_of(&id).await;
        assert_eq!(runtime.state, protocol::RuntimeState::Lost, "{id:?}");
        assert!(detected_at(&runtime) >= before_restart);
        groups.push(
            runtime
                .loss_group
                .expect("a lost runtime records its group"),
        );
    }
    assert!(groups.windows(2).all(|pair| pair[0] == pair[1]));

    let report = rig.loss_groups(serde_json::json!({})).await;
    assert_eq!(report.groups.len(), 1, "one incident: {report:?}");
    assert_eq!(report.groups[0].id, groups[0]);
    assert_eq!(
        sorted(report.groups[0].members.clone()),
        sorted(incident.all().to_vec())
    );
    assert!(report.ungrouped.is_empty());
    assert!(report.members.is_none(), "no preflight was asked for");
    rig.abandon().await;
}

/// The preflight reports exactly what `session.resume` does for each member,
/// including a member whose transcript is gone, and it writes nothing.
#[tokio::test]
async fn the_preflight_of_a_mixed_group_matches_resume_and_writes_nothing() {
    let mut rig = ClaudeRig::new("loss-group-preflight").await;
    let incident = start_incident(&mut rig).await;
    let mut rig = rig.lose_and_restart().await;

    let store_before = store_bytes(&rig);
    let mut runtimes_before = Vec::new();
    for id in incident.all() {
        runtimes_before.push(rig.runtime_of(&id).await);
    }
    let report = rig
        .loss_groups(serde_json::json!({"preflight": true}))
        .await;
    assert_eq!(
        store_bytes(&rig),
        store_before,
        "the preflight writes nothing"
    );
    for (id, before) in incident.all().iter().zip(&runtimes_before) {
        assert_eq!(
            &rig.runtime_of(id).await,
            before,
            "no worker generation was created for {id:?}"
        );
    }

    let candidates = report.members.expect("the preflight lists its members");
    let candidate = |id: &SessionId| {
        candidates
            .iter()
            .find(|candidate| &candidate.session_id == id)
            .unwrap_or_else(|| panic!("{id:?} is a member of {candidates:?}"))
            .clone()
    };
    for (id, reference) in [
        (&incident.resumable, REFERENCE_A),
        (&incident.resumable_two, REFERENCE_D),
    ] {
        let member = candidate(id);
        assert_eq!(member.outcome, RecoveryOutcome::WouldRecover);
        assert_eq!(member.native_session_id.as_deref(), Some(reference));
        assert!(member.native_last_activity_at.is_some());
        assert!(member.relaunch.is_none());
    }
    let not_resumable = candidate(&incident.not_resumable);
    assert_eq!(not_resumable.outcome, RecoveryOutcome::NotRecoverable);
    assert_eq!(not_resumable.reason.as_deref(), Some(NOT_RESUMABLE_CODE));
    assert_eq!(
        not_resumable
            .relaunch
            .as_ref()
            .map(|relaunch| relaunch.agent.as_str()),
        Some(NOT_RESUMABLE_PROFILE)
    );
    let missing = candidate(&incident.missing_transcript);
    assert_eq!(missing.outcome, RecoveryOutcome::NotRecoverable);
    assert_eq!(missing.reason.as_deref(), Some(MISSING_REFERENCE_CODE));
    let unreferenced = candidate(&incident.no_reference);
    assert_eq!(unreferenced.outcome, RecoveryOutcome::NotRecoverable);
    assert_eq!(report.groups[0].recoverable, Some(2));

    // `session.resume` returns the code the preflight promised and creates no
    // worker generation for a refused member.
    for (id, promised) in [
        (&incident.missing_transcript, &missing),
        (&incident.no_reference, &unreferenced),
        (&incident.not_resumable, &not_resumable),
    ] {
        let refused = rig
            .resume_session(id)
            .await
            .into_result()
            .expect_err("the preflight said resume refuses");
        assert_eq!(Some(refused.code.as_str()), promised.reason.as_deref());
    }
    for (id, before) in incident.all().iter().zip(&runtimes_before) {
        if [&incident.resumable, &incident.resumable_two].contains(&id) {
            continue;
        }
        assert_eq!(&rig.runtime_of(id).await, before, "{id:?} stays as it was");
    }
    rig.abandon().await;
}

/// A member whose directory came to require a sandbox is not promised a
/// recovery `session.resume` would refuse.
#[tokio::test]
async fn the_preflight_refuses_what_a_sandbox_requirement_refuses() {
    let mut rig = ClaudeRig::new("loss-group-sandbox").await;
    let incident = start_incident(&mut rig).await;
    let mut rig = rig.lose_and_restart().await;
    let policy = rig.cwd.to_path_buf().join(".pohunek");
    std::fs::create_dir(&policy).expect("create .pohunek");
    std::fs::write(policy.join("sandbox.toml"), "required = true\n").expect("write the policy");
    // A repository no project record names yet.
    let made = std::process::Command::new("git")
        .args(["init", "-q"])
        .arg(rig.cwd.to_path_buf())
        .status()
        .expect("run git");
    assert!(made.success());

    let store_before = store_bytes(&rig);
    let report = rig
        .loss_groups(serde_json::json!({"preflight": true}))
        .await;
    assert_eq!(
        store_bytes(&rig),
        store_before,
        "the preflight writes nothing"
    );

    let candidates = report.members.expect("the preflight lists its members");
    let member = candidates
        .iter()
        .find(|candidate| candidate.session_id == incident.resumable)
        .expect("the resumable member");
    assert_eq!(member.outcome, RecoveryOutcome::NotRecoverable);
    assert_eq!(member.reason.as_deref(), Some("sandbox_required"));
    let refused = rig
        .resume_session(&incident.resumable)
        .await
        .into_result()
        .expect_err("the preflight said resume refuses");
    assert_eq!(refused.code, "sandbox_required");
    rig.abandon().await;
}

/// A preflight over several members of one runtime spawns one version probe,
/// not one per member.
#[tokio::test]
async fn the_preflight_probes_each_distinct_runtime_once() {
    let mut rig = ClaudeRig::new("loss-group-probes").await;
    let incident = start_incident(&mut rig).await;
    let mut rig = rig.lose_and_restart().await;

    let probes_before = rig.version_probes();
    let report = rig
        .loss_groups(serde_json::json!({"preflight": true}))
        .await;

    // Three members reach the launch validation: the two that resume and the
    // one whose transcript is gone.
    let reached = [
        &incident.resumable,
        &incident.resumable_two,
        &incident.missing_transcript,
    ];
    let members = report.members.expect("the preflight lists its members");
    assert!(
        reached
            .iter()
            .all(|id| members.iter().any(|member| &member.session_id == *id)),
        "{members:?}"
    );
    assert_eq!(
        rig.version_probes() - probes_before,
        1,
        "one probe serves every member of the runtime"
    );
    rig.abandon().await;
}

/// Recovering a group resumes the recoverable members in place, one after the
/// other, drops them from the group, leaves the others listed with their
/// reasons, and keeps the session count.
#[tokio::test]
async fn recovering_a_group_resumes_in_place_and_reports_every_other_member() {
    let mut rig = ClaudeRig::new("loss-group-recover").await;
    let incident = start_incident(&mut rig).await;
    let mut rig = rig.lose_and_restart().await;
    let before = inspect_session(&mut rig.control, &incident.resumable).await;
    let count_before = listed_sessions(&mut rig.control).await.len();
    let report = rig
        .loss_groups(serde_json::json!({"preflight": true}))
        .await;
    let attempt = report
        .members
        .expect("members")
        .into_iter()
        .filter(|candidate| candidate.outcome == RecoveryOutcome::WouldRecover)
        .map(|candidate| candidate.session_id)
        .collect::<Vec<_>>();
    assert_eq!(
        sorted(attempt.clone()),
        sorted(vec![
            incident.resumable.clone(),
            incident.resumable_two.clone()
        ])
    );

    let mut client = pohunek_client::Client::connect_local(&rig.socket.path)
        .await
        .expect("connect the Rust client");
    let mut seen = Vec::new();
    let recovered = client
        .recover_sessions(&attempt, false, None, |member| {
            seen.push(member.session_id.clone());
        })
        .await;
    assert_eq!(seen, attempt, "the callback sees each member in turn");
    assert_eq!(recovered.len(), attempt.len());
    for member in &recovered {
        assert!(
            matches!(member.outcome, MemberOutcome::Recovered(_)),
            "{member:?}"
        );
    }
    let session = recovered
        .iter()
        .find_map(|member| match &member.outcome {
            MemberOutcome::Recovered(session) if session.id == incident.resumable => Some(session),
            _ => None,
        })
        .expect("the first resumable session recovered");
    assert_eq!(session.name, before.name);
    assert_eq!((session.cols, session.rows), (before.cols, before.rows));
    assert_eq!(session.metadata, before.metadata);
    assert_eq!(session.project_id, before.project_id);
    assert_eq!(session.worktree_path, before.worktree_path);
    assert_eq!(session.spawned_by, before.spawned_by);
    let after = rig.runtime_of(&incident.resumable).await;
    assert_eq!(
        after.runtime_generation.get(),
        before
            .runtime
            .as_ref()
            .expect("runtime")
            .runtime_generation
            .get()
            + 1
    );
    assert_eq!(after.state, protocol::RuntimeState::Live);
    assert_eq!((after.loss_group, after.loss_detected_at), (None, None));
    assert_eq!(
        listed_sessions(&mut rig.control).await.len(),
        count_before,
        "no duplicate row"
    );

    let remaining = rig.loss_groups(serde_json::json!({})).await;
    assert_eq!(
        sorted(remaining.groups[0].members.clone()),
        sorted(vec![
            incident.not_resumable.clone(),
            incident.missing_transcript.clone(),
            incident.no_reference.clone(),
        ])
    );
    rig.abandon().await;
}

/// A member that is no longer lost when its turn comes is skipped, a member
/// the daemon refuses is reported and the loop goes on.
#[tokio::test]
async fn a_recover_loop_skips_a_recovered_member_and_continues_after_a_refusal() {
    let mut rig = ClaudeRig::new("loss-group-loop").await;
    let incident = start_incident(&mut rig).await;
    let mut rig = rig.lose_and_restart().await;
    ok_payload(rig.resume_session(&incident.resumable).await);

    let mut client = pohunek_client::Client::connect_local(&rig.socket.path)
        .await
        .expect("connect the Rust client");
    let order = [
        incident.resumable.clone(),
        incident.missing_transcript.clone(),
        incident.resumable_two.clone(),
    ];
    let outcomes = client.recover_sessions(&order, false, None, |_| {}).await;
    let [skipped, refused, recovered] = outcomes.as_slice() else {
        panic!("three members were attempted: {outcomes:?}");
    };
    let MemberOutcome::Skipped(error) = &skipped.outcome else {
        panic!("a recovered session is skipped: {skipped:?}");
    };
    assert_eq!(error.code, NOT_RECOVERABLE_CODE);
    let MemberOutcome::Refused(error) = &refused.outcome else {
        panic!("a missing transcript is refused: {refused:?}");
    };
    assert_eq!(error.code, MISSING_REFERENCE_CODE);
    assert!(
        matches!(recovered.outcome, MemberOutcome::Recovered(_)),
        "the loop continues after a refusal: {recovered:?}"
    );
    assert!(refused.outcome.is_failure() && !skipped.outcome.is_failure());
    rig.abandon().await;
}

/// A loss recorded before a restart keeps its group and detection time byte
/// for byte, and the losses of the next pass form a group of their own.
#[tokio::test]
async fn an_older_loss_is_never_regrouped_by_a_restart() {
    let mut rig = ClaudeRig::new("loss-group-regroup").await;
    let incident = start_incident(&mut rig).await;
    let mut rig = rig.lose_and_restart().await;
    let stay_lost = [
        incident.not_resumable.clone(),
        incident.missing_transcript.clone(),
        incident.no_reference.clone(),
    ];
    let mut old = Vec::new();
    for id in &stay_lost {
        old.push(rig.runtime_of(id).await);
    }
    let old_group = old[0].loss_group.clone().expect("a recorded group");
    for id in [&incident.resumable, &incident.resumable_two] {
        ok_payload(rig.resume_session(id).await);
    }

    let mut rig = rig.lose_and_restart().await;

    for (id, before) in stay_lost.iter().zip(&old) {
        let runtime = rig.runtime_of(id).await;
        assert_eq!(runtime.loss_group, before.loss_group, "{id:?}");
        assert_eq!(runtime.loss_detected_at, before.loss_detected_at, "{id:?}");
    }
    let fresh = rig.runtime_of(&incident.resumable).await;
    assert_eq!(fresh.state, protocol::RuntimeState::Lost);
    let fresh_group = fresh.loss_group.expect("the new loss is grouped");
    assert_ne!(fresh_group, old_group);
    let report = rig.loss_groups(serde_json::json!({})).await;
    assert_eq!(report.groups.len(), 2, "two incidents: {report:?}");
    let fresh_members = report
        .groups
        .iter()
        .find(|group| group.id == fresh_group)
        .expect("the new group is listed")
        .members
        .clone();
    assert_eq!(
        sorted(fresh_members),
        sorted(vec![
            incident.resumable.clone(),
            incident.resumable_two.clone()
        ])
    );
    rig.abandon().await;
}

/// Rewrites every session line of the store at `path` without the loss stamp,
/// the way a store written before loss groups reads.
fn strip_loss_stamps(path: &Path) {
    let text = std::fs::read_to_string(path).expect("read the store");
    let mut body = String::new();
    for line in text.lines() {
        let mut value: Value = serde_json::from_str(line).expect("a store line is JSON");
        if let Some(runtime) = value
            .get_mut("info")
            .and_then(|info| info.get_mut("runtime"))
            .and_then(Value::as_object_mut)
        {
            runtime.remove("loss_group");
            runtime.remove("loss_detected_at");
        }
        body.push_str(&serde_json::to_string(&value).expect("encode the line"));
        body.push('\n');
    }
    std::fs::write(path, body).expect("write the store");
}

/// A loss recorded without a group is listed apart, and a session of it
/// recovers by its explicit id.
#[tokio::test]
async fn a_loss_recorded_without_a_group_is_listed_apart_and_recovers_by_id() {
    let mut rig = ClaudeRig::new("loss-group-ungrouped").await;
    let incident = start_incident(&mut rig).await;
    let rig = rig.lose_and_restart().await;
    let mut rig = rig.lose_and_restart_editing(strip_loss_stamps).await;

    let runtime = rig.runtime_of(&incident.resumable).await;
    assert_eq!(runtime.state, protocol::RuntimeState::Lost);
    assert_eq!((runtime.loss_group, runtime.loss_detected_at), (None, None));
    let report = rig.loss_groups(serde_json::json!({})).await;
    assert!(report.groups.is_empty(), "no group is invented: {report:?}");
    assert_eq!(
        sorted(report.ungrouped),
        sorted(incident.all().to_vec()),
        "every unstamped loss is listed apart"
    );
    let report = rig
        .loss_groups(serde_json::json!({
            "session_ids": [incident.resumable.clone()],
            "preflight": true,
        }))
        .await;
    let members = report.members.expect("the preflight lists its members");
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].outcome, RecoveryOutcome::WouldRecover);
    ok_payload(rig.resume_session(&incident.resumable).await);
    rig.abandon().await;
}

/// Live losses detected within the window share a group.
#[tokio::test]
async fn live_losses_within_the_window_share_a_group() {
    let mut rig = ClaudeRig::new("loss-group-live-window").await;
    let incident = start_incident(&mut rig).await;
    rig.registry_config.worker_connect_deadline = LIVE_LOSS_CONNECT_DEADLINE;
    let mut rig = rig.lose_and_restart().await;
    for id in [&incident.resumable, &incident.resumable_two] {
        ok_payload(rig.resume_session(id).await);
    }

    rig.kill_live_and_wait_lost(&incident.resumable).await;
    rig.kill_live_and_wait_lost(&incident.resumable_two).await;

    let first = rig.runtime_of(&incident.resumable).await;
    let second = rig.runtime_of(&incident.resumable_two).await;
    assert!(first.loss_group.is_some());
    assert_eq!(first.loss_group, second.loss_group);
    assert!(detected_at(&second) >= detected_at(&first));
    rig.abandon().await;
}

/// A live loss detected after the window opens a group of its own.
#[tokio::test]
async fn a_live_loss_after_the_window_opens_a_new_group() {
    let mut rig = ClaudeRig::new("loss-group-live-after-window").await;
    let incident = start_incident(&mut rig).await;
    rig.registry_config.worker_connect_deadline = LIVE_LOSS_CONNECT_DEADLINE;
    rig.registry_config.loss_group_window = SHORTEST_LOSS_GROUP_WINDOW;
    let mut rig = rig.lose_and_restart().await;
    for id in [&incident.resumable, &incident.resumable_two] {
        ok_payload(rig.resume_session(id).await);
    }

    rig.kill_live_and_wait_lost(&incident.resumable).await;
    rig.kill_live_and_wait_lost(&incident.resumable_two).await;

    let first = rig.runtime_of(&incident.resumable).await;
    let second = rig.runtime_of(&incident.resumable_two).await;
    assert!(first.loss_group.is_some() && second.loss_group.is_some());
    assert_ne!(first.loss_group, second.loss_group);
    rig.abandon().await;
}
