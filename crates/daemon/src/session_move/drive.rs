//! Carries a session to another host, from this end.
//!
//! Every step is persisted before the action it names, and no lock is held
//! across a call to the target. A move that fails before the commit may have
//! been sent is rolled back and the agent resumed; from then on only the
//! target's answer ends it, which the settlement asks for.

// Rust guideline compliant 2026-06-26

use std::io::SeekFrom;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use pohunek_client::Client;
use protocol::{
    method, ErrorClass, HandoverCheckParams, HandoverCheckResult, HandoverOpenParams,
    HandoverOpenResult, HandoverOutcome, HandoverPrepareParams, HandoverStageParams, HostRef,
    LaunchBinding, MoveAwaits, MoveFinding, MoveRequestedBy, MoveSendEntry, MoveStep,
    ProtocolError, SessionId, SessionMovePolicy, SessionMoveResult,
};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use tokio::io::AsyncSeekExt as _;
use tracing::{info, warn};

use super::allow_list;
use super::peer::{call_error, PeerLinks};
use crate::checkpoint::HostRef as ManifestHost;
use crate::session::{
    prefix_digest, CaptureRequest, Departing, Departure, OutgoingPart, SessionRegistry,
    SourceMoveRequest, SourceProgress, TurnState,
};
use crate::store::{
    BackgroundPolicy, MoveOutcome, MoveRecord, MoveRequest, MoveRequester, MoveRole, MoveWhen,
};

/// What this daemon drives a move with.
#[derive(Debug, Clone)]
pub(crate) struct Driver {
    pub(crate) sessions: SessionRegistry,
    pub(crate) peers: PeerLinks,
    /// This host's stable id, which every call names.
    pub(crate) host_id: String,
    /// The directory of `move.toml`.
    pub(crate) config_dir: Arc<Path>,
    /// Where a scenario ends the daemon under a move.
    #[cfg(test)]
    pub(crate) halt: Option<Halt>,
}

/// A point of a move at which its daemon can die: the driver does nothing
/// after it, not even cleaning up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Halt {
    Fenced,
    /// Not an end of the daemon: a prompt reaches the agent just before
    /// its input is fenced.
    #[cfg(test)]
    PromptAtFence,
    Stopping,
    Stopped,
    Captured,
    /// The parts are on the target and it was not asked to stage them.
    Uploaded,
    Sent,
    Staged,
    Releasing,
    Committed,
}

/// The code of the error that carries a halt out of the driver.
const HALTED: &str = "move_driver_halted";

/// The code of a refusal by either allow-list.
const NOT_ALLOWED: &str = "move_peer_not_allowed";

/// What the person asked of the move.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Asked {
    pub(crate) end_background: bool,
    /// Nobody can answer a question of the agent on the target.
    pub(crate) unattended: bool,
    /// The owner, or the session itself.
    pub(crate) requester: MoveRequester,
}

/// How often a living target is asked for the answer of one import, so that an
/// import of a large session has this many git time limits.
const STAGE_ASKS: u32 = 6;

/// What of the busy findings stands in the way of `requester`: the turn that
/// asks is the one a session's own move waits for.
fn waited_for(busy: &[MoveFinding], requester: MoveRequester) -> Vec<MoveFinding> {
    busy.iter()
        .filter(|finding| requester == MoveRequester::Owner || finding.code != "session_not_idle")
        .cloned()
        .collect()
}

/// Whether the deadline of the requested move `record` has passed.
pub(crate) fn past_deadline(record: &MoveRecord) -> bool {
    record
        .request
        .as_ref()
        .and_then(|request| request.deadline_at.as_deref())
        .and_then(|at| OffsetDateTime::parse(at, &Rfc3339).ok())
        .is_some_and(|deadline| OffsetDateTime::now_utc() > deadline)
}

/// What a plan found: the facts to move, when nothing stands in the way.
struct Plan {
    findings: SessionMoveResult,
    ready: Option<Ready>,
}

struct Ready {
    departure: Departure,
    peer: HostRef,
    check: HandoverCheckResult,
}

/// The place of the one upload of `id`, ahead of a move or in it.
pub(super) fn upload_slot(id: &SessionId) -> String {
    format!("upload-{}", id.0)
}

/// What the parts of one upload belong to.
#[derive(Debug, Clone)]
pub(super) enum Opener {
    /// A move.
    Move {
        move_id: String,
        session_id: SessionId,
        source_host_id: String,
        requested_by: MoveRequestedBy,
        epoch_to: u64,
    },
    /// A preparation.
    Preparation {
        checkpoint_id: String,
        session_id: SessionId,
        source_host_id: String,
        epoch: u64,
    },
}

impl Opener {
    /// Asks the target for a stream of `part`.
    async fn open(
        &self,
        target: &mut Client,
        part: &OutgoingPart,
        restart: bool,
    ) -> Result<HandoverOpenResult, ProtocolError> {
        let opened = match self.clone() {
            Self::Move {
                move_id,
                session_id,
                source_host_id,
                requested_by,
                epoch_to,
            } => {
                target
                    .call::<method::HandoverOpen>(HandoverOpenParams {
                        move_id,
                        session_id,
                        source_host_id,
                        requested_by,
                        epoch_to,
                        part: part.name.clone(),
                        size: part.size,
                        sha256: part.sha256.clone(),
                        restart,
                    })
                    .await
            }
            Self::Preparation {
                checkpoint_id,
                session_id,
                source_host_id,
                epoch,
            } => {
                target
                    .call::<method::HandoverPrepare>(HandoverPrepareParams {
                        checkpoint_id,
                        session_id,
                        source_host_id,
                        epoch,
                        part: part.name.clone(),
                        size: part.size,
                        sha256: part.sha256.clone(),
                        restart,
                    })
                    .await
            }
        };
        opened.map_err(call_error)
    }
}

fn finding(code: &str, detail: impl Into<String>) -> MoveFinding {
    MoveFinding {
        code: code.to_owned(),
        detail: detail.into(),
        names: Vec::new(),
        count: None,
        on_target: false,
    }
}

fn on_target(found: &[MoveFinding]) -> impl Iterator<Item = MoveFinding> + '_ {
    found.iter().cloned().map(|finding| MoveFinding {
        on_target: true,
        ..finding
    })
}

/// A finding when the code is above what the target takes in one part, told
/// before the agent is stopped.
fn above_part_limit(departure: &Departure, check: &HandoverCheckResult) -> Option<MoveFinding> {
    (departure.code_bytes > check.limits.max_part_bytes).then(|| MoveFinding {
        on_target: true,
        ..finding(
            "limit_exceeded",
            "the changes to carry are above the target's limit for one part; raise [move] \
             max_part_bytes there",
        )
    })
}

pub(super) fn requested_by(requester: MoveRequester) -> MoveRequestedBy {
    match requester {
        MoveRequester::Session => MoveRequestedBy::Session,
        _ => MoveRequestedBy::Owner,
    }
}

fn failed(code: &'static str, message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ErrorClass::Daemon, code, message, None)
}

impl Driver {
    /// Ends the driver here when a scenario asked for it.
    #[cfg_attr(
        not(test),
        expect(
            clippy::unused_self,
            clippy::unnecessary_wraps,
            reason = "only a test build holds a halt point"
        )
    )]
    fn reach(&self, point: Halt) -> Result<(), ProtocolError> {
        #[cfg(test)]
        if self.halt == Some(point) {
            return Err(failed(HALTED, "the scenario ends the daemon here"));
        }
        let _ = point;
        Ok(())
    }

    /// Plans the move of `id` to the host `to` and, unless `plan_only` or
    /// something stands in the way, starts it.
    ///
    /// # Errors
    ///
    /// Returns `move_blocked` naming every blocker of a move that was asked
    /// for, `move_peer_not_allowed` for a host the `send` list lacks, or the
    /// error of reaching it.
    pub(crate) async fn move_session(
        &self,
        id: SessionId,
        to: &str,
        plan_only: bool,
        asked: Asked,
    ) -> Result<SessionMoveResult, ProtocolError> {
        let own_session = asked.requester == MoveRequester::Session;
        let move_id = ulid::Ulid::new().to_string();
        let entry = match self.send_entry(to).await {
            Ok(entry) => Some(entry),
            // A plan still says what else stands in the way, and names the
            // repository the list would need.
            // Only a host the list lacks: an ambiguous name is refused.
            Err(error)
                if plan_only
                    && error.code == NOT_ALLOWED
                    && error.msg.contains("reason=not_listed") =>
            {
                None
            }
            Err(error) => return Err(error),
        };
        if let Some(pending) = self.sessions.pending_move(&id).await? {
            return self
                .answer_pending(pending, entry.as_ref(), plan_only, own_session)
                .await;
        }
        // Boxed: what a plan holds would otherwise be carried by every caller.
        let plan = Box::pin(self.plan(&id, &move_id, entry.as_ref(), asked)).await?;
        let mut result = plan.findings;
        result.own_session = own_session;
        if plan_only {
            return Ok(result);
        }
        let Some(ready) = plan.ready else {
            let reasons: Vec<String> = result
                .blockers
                .iter()
                .map(|blocker| format!("{}: {}", blocker.code, blocker.detail))
                .collect();
            return Err(failed("move_blocked", reasons.join("; ")));
        };
        let on_background = if asked.end_background {
            BackgroundPolicy::End
        } else {
            BackgroundPolicy::Refuse
        };
        if own_session {
            let ask = entry.is_none_or(|entry| entry.session_may_move == SessionMovePolicy::Ask);
            let target = ready.peer.label.clone();
            self.sessions
                .begin_source_move(SourceMoveRequest {
                    move_id: move_id.clone(),
                    session_id: id.clone(),
                    peer: ready.peer,
                    requested_by: MoveRequester::Session,
                    awaits_approval: ask,
                    request: Some(MoveRequest {
                        when: MoveWhen::WaitTurn,
                        on_background,
                        deadline_at: Some(self.sessions.request_deadline()),
                    }),
                })
                .await?;
            if ask {
                let ends = if asked.end_background {
                    self.sessions.background_names(&id).await
                } else {
                    Vec::new()
                };
                self.sessions.notify_move_request(&id, &target, &ends);
            }
            result.move_id = Some(move_id);
            result.awaits = Some(if ask {
                MoveAwaits::Approval
            } else {
                MoveAwaits::TurnEnd
            });
            return Ok(result);
        }
        let driven = self.sessions.drive_move(&move_id);
        self.sessions
            .begin_source_move(SourceMoveRequest {
                move_id: move_id.clone(),
                session_id: id,
                peer: ready.peer.clone(),
                requested_by: MoveRequester::Owner,
                awaits_approval: false,
                request: Some(MoveRequest {
                    when: MoveWhen::Idle,
                    on_background,
                    deadline_at: None,
                }),
            })
            .await?;
        let carrier = self.clone();
        let running = move_id.clone();
        self.sessions.spawn_move(async move {
            Box::pin(carrier.run(&running, ready)).await;
            drop(driven);
        });
        result.move_id = Some(move_id);
        Ok(result)
    }

    /// A move of the session already waits. The owner's command for the same
    /// target approves a request; the session's own gets the same answer
    /// again.
    async fn answer_pending(
        &self,
        pending: MoveRecord,
        entry: Option<&MoveSendEntry>,
        plan_only: bool,
        own_session: bool,
    ) -> Result<SessionMoveResult, ProtocolError> {
        if entry.is_none_or(|entry| entry.peer.host_id != pending.peer.host_id) {
            return Err(failed(
                "move_request_open",
                format!(
                    "a move of the session to {label} waits already; withdraw it first with \
                     `pohunek session move {label} {id} --cancel`",
                    label = pending.peer.label,
                    id = pending.session_id,
                ),
            ));
        }
        let mut awaits = if pending.step == MoveStep::Requested {
            MoveAwaits::Approval
        } else {
            MoveAwaits::TurnEnd
        };
        if awaits == MoveAwaits::Approval && !own_session && !plan_only {
            self.sessions
                .advance_source_move(
                    &pending.move_id,
                    MoveStep::Waiting,
                    SourceProgress::default(),
                )
                .await?;
            self.sessions
                .clear_move_notice(&SessionId(pending.session_id.clone()));
            awaits = MoveAwaits::TurnEnd;
        }
        // What an approval ends is said before and with it.
        let warnings = match &pending.request {
            Some(request) if request.on_background == BackgroundPolicy::End => self
                .sessions
                .background_names(&SessionId(pending.session_id.clone()))
                .await
                .into_iter()
                .map(|name| {
                    finding(
                        "background_work_ends",
                        format!("the move ends {name}; it is not started again"),
                    )
                })
                .collect(),
            _ => Vec::new(),
        };
        Ok(SessionMoveResult {
            move_id: (!plan_only).then_some(pending.move_id),
            blockers: Vec::new(),
            warnings,
            repository: None,
            retry_max_ms: None,
            own_session,
            awaits: Some(awaits),
        })
    }

    /// Waits for the turn of a session that asked to move to end, then
    /// carries the move out. The plan is made afresh: the list, the session
    /// and the target may all have changed since the request.
    pub(crate) async fn carry_waiting(&self, move_id: &str) {
        let mut events = self.sessions.subscribe();
        let settle = self.sessions.move_limits().turn_settle;
        let mut idle_since: Option<Instant> = None;
        let record = loop {
            let Ok(Some(record)) = self.sessions.move_record(move_id).await else {
                return;
            };
            if record.role != MoveRole::Source || record.step != MoveStep::Waiting {
                return;
            }
            if past_deadline(&record) {
                return self.give_up(&record, "request_expired").await;
            }
            match self
                .sessions
                .turn_state(&SessionId(record.session_id.clone()))
                .await
            {
                TurnState::Gone => return self.give_up(&record, "session_stopped").await,
                TurnState::Busy => idle_since = None,
                TurnState::Idle => {
                    let since = *idle_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= settle {
                        break record;
                    }
                }
            }
            let look_again =
                idle_since.map_or(settle, |since| settle.saturating_sub(since.elapsed()));
            tokio::select! {
                // A lagged or closed stream only means: look again.
                _event = events.recv() => {}
                () = tokio::time::sleep(look_again) => {}
            }
        };
        let id = SessionId(record.session_id.clone());
        let asked = Asked {
            end_background: record
                .request
                .as_ref()
                .is_some_and(|request| request.on_background == BackgroundPolicy::End),
            unattended: true,
            requester: MoveRequester::Session,
        };
        let plan = match self.send_entry(&record.peer.host_id).await {
            Ok(entry) => self.plan(&id, move_id, Some(&entry), asked).await,
            Err(error) => Err(error),
        };
        let ready = match plan {
            Ok(Plan {
                ready: Some(ready), ..
            }) => ready,
            Ok(plan) => {
                let code = plan
                    .findings
                    .blockers
                    .first()
                    .map_or("move_blocked", |blocker| blocker.code.as_str())
                    .to_owned();
                return self.give_up(&record, &code).await;
            }
            Err(error) => return self.give_up(&record, &error.code).await,
        };
        self.run(move_id, ready).await;
        self.after_requested(&record).await;
    }

    /// A prompt that arrived before the stop put the agent back to work: the
    /// request stands and waits again. Any other failure is told to the owner.
    async fn after_requested(&self, record: &MoveRecord) {
        let Ok(Some(ended)) = self.sessions.move_record(&record.move_id).await else {
            return;
        };
        if ended.step != MoveStep::RolledBack {
            return;
        }
        let reason = ended.reason.unwrap_or_default();
        let id = SessionId(record.session_id.clone());
        if reason != "session_not_idle" {
            self.sessions
                .notify_move_failed(&id, &record.peer.label, &reason);
            return;
        }
        let again = self
            .sessions
            .begin_source_move(SourceMoveRequest {
                move_id: ulid::Ulid::new().to_string(),
                session_id: id.clone(),
                peer: record.peer.clone(),
                requested_by: MoveRequester::Session,
                awaits_approval: false,
                request: record.request.clone(),
            })
            .await;
        if let Err(error) = again {
            warn!(session_id = %id.0, code = %error.code, "a requested move was not kept");
        }
    }

    /// Ends a requested move that cannot run and tells the owner why.
    pub(crate) async fn give_up(&self, record: &MoveRecord, reason: &str) {
        let id = SessionId(record.session_id.clone());
        match self
            .sessions
            .rollback_source_move(&record.move_id, reason)
            .await
        {
            Ok(()) => {
                self.sessions.clear_move_notice(&id);
                self.sessions
                    .notify_move_failed(&id, &record.peer.label, reason);
            }
            Err(error) => {
                warn!(session_id = %id.0, code = %error.code, "a requested move was not ended");
            }
        }
    }

    /// The `send` entry of the host `to`, read afresh. `to` is its stable id,
    /// its overlay identity or the name its overlay shows for it.
    async fn send_entry(&self, to: &str) -> Result<MoveSendEntry, ProtocolError> {
        let dir = Arc::clone(&self.config_dir);
        let list = tokio::task::spawn_blocking(move || allow_list::load(&dir))
            .await
            .map_err(|_joined| failed("move_config_invalid", "reading move.toml did not finish"))?
            .map_err(|error| failed("move_config_invalid", error.to_string()))?;
        let (mut named, others): (Vec<_>, Vec<_>) = list
            .send
            .into_iter()
            .partition(|entry| entry.peer.host_id == to || entry.peer.peer_id == to);
        // An identity needs no overlay; a name does.
        if named.is_empty() {
            for entry in others {
                let name = self
                    .peers
                    .name(&entry.peer.overlay, &entry.peer.peer_id)
                    .await?;
                if name.is_some_and(|name| name.eq_ignore_ascii_case(to)) {
                    named.push(entry);
                }
            }
        }
        match (named.pop(), named.is_empty()) {
            (Some(entry), true) => Ok(entry),
            (Some(_), false) => Err(ProtocolError::move_peer_not_allowed("ambiguous")),
            (None, _) => Err(ProtocolError::move_peer_not_allowed("not_listed")),
        }
    }

    async fn plan(
        &self,
        id: &SessionId,
        move_id: &str,
        entry: Option<&MoveSendEntry>,
        asked: Asked,
    ) -> Result<Plan, ProtocolError> {
        let Asked {
            end_background,
            unattended,
            requester,
        } = asked;
        let retry = self.sessions.move_limits().retry_max;
        let retry_max_ms = Some(u64::try_from(retry.as_millis()).unwrap_or(u64::MAX));
        let planned = |repository: Option<String>, blockers, warnings| SessionMoveResult {
            move_id: None,
            blockers,
            warnings,
            repository,
            retry_max_ms,
            own_session: false,
            awaits: None,
        };
        let refused = |blockers: Vec<MoveFinding>| Plan {
            findings: planned(None, blockers, Vec::new()),
            ready: None,
        };
        if self.sessions.has_outgoing_move(id).await && requester == MoveRequester::Owner {
            return Ok(refused(vec![finding(
                "move_running",
                "a move of the session is running; `pohunek session list` shows how it stands",
            )]));
        }
        let departure = match self.sessions.departure(id, end_background).await {
            Ok(departure) => departure,
            Err(blockers) => return Ok(refused(blockers)),
        };
        let mut blockers = waited_for(&departure.busy, requester);
        let repository = departure.repository.clone();
        let Some(entry) = entry else {
            blockers.push(finding(
                "target_not_allowed",
                format!(
                    "the host is not a move target of {repository} yet; allow it with `pohunek \
                     move allow-to` on the host that runs the session"
                ),
            ));
            return Ok(Plan {
                findings: planned(Some(repository), blockers, Vec::new()),
                ready: None,
            });
        };
        if !entry.projects.contains(&departure.repository) {
            blockers.push(finding(
                "project_not_allowed",
                format!(
                    "sessions of {repository} may not move there yet; allow it with `pohunek \
                     move allow-to` on the host that runs the session",
                    repository = departure.repository
                ),
            ));
        }
        let peer = self.host_of(entry).await;
        if !self.target_takes_moves(&peer).await? {
            return Ok(refused(vec![finding(
                "move_unsupported_on_target",
                "pohunek there does not take moved sessions; update it, then run this again",
            )]));
        }
        let Some(check) = self
            .check_unless_unwelcome(&departure, move_id, &peer, unattended, requester)
            .await?
        else {
            blockers.push(MoveFinding {
                on_target: true,
                ..finding(
                    "source_not_allowed",
                    "sessions from this host are not accepted yet; accept them with `pohunek \
                     move allow-from` there",
                )
            });
            return Ok(Plan {
                findings: planned(Some(repository), blockers, Vec::new()),
                ready: None,
            });
        };
        if check.host_id != peer.host_id {
            blockers.push(finding(
                "peer_identity_differs",
                "the listed peer is now another host; pair it again with `pohunek move allow-to`",
            ));
        }
        blockers.extend(on_target(&check.blockers));
        blockers.extend(above_part_limit(&departure, &check));
        let mut warnings = departure.warnings.clone();
        warnings.extend(on_target(&check.warnings));
        let ready = blockers.is_empty().then_some(Ready {
            departure,
            peer,
            check,
        });
        Ok(Plan {
            findings: planned(Some(repository), blockers, warnings),
            ready,
        })
    }

    /// The host of `entry` under the name its overlay shows for it.
    pub(super) async fn host_of(&self, entry: &MoveSendEntry) -> HostRef {
        let name = self
            .peers
            .name(&entry.peer.overlay, &entry.peer.peer_id)
            .await;
        HostRef {
            host_id: entry.peer.host_id.clone(),
            overlay: entry.peer.overlay.clone(),
            peer_id: entry.peer.peer_id.clone(),
            // `--host` takes the overlay's peer id and not the daemon's id.
            label: name
                .ok()
                .flatten()
                .unwrap_or_else(|| entry.peer.peer_id.clone()),
        }
    }

    pub(super) async fn target_takes_moves(&self, peer: &HostRef) -> Result<bool, ProtocolError> {
        let limits = self.sessions.move_limits();
        let mut target = self.peers.connect(peer, limits.git_timeout).await?;
        let capabilities = target
            .call::<method::HostInspect>(())
            .await
            .map_err(call_error)?;
        Ok(capabilities.session_move_supported)
    }

    /// The target's check, or `None` when it does not accept this host yet:
    /// the one refusal that passes once the person there allows it.
    async fn check_unless_unwelcome(
        &self,
        departure: &Departure,
        move_id: &str,
        peer: &HostRef,
        unattended: bool,
        requester: MoveRequester,
    ) -> Result<Option<HandoverCheckResult>, ProtocolError> {
        match self
            .check(departure, move_id, peer, unattended, requester)
            .await
        {
            Ok(check) => Ok(Some(check)),
            Err(error)
                if error.code == NOT_ALLOWED && error.to_string().contains("reason=not_listed") =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    pub(super) async fn check(
        &self,
        departure: &Departure,
        move_id: &str,
        peer: &HostRef,
        unattended: bool,
        requester: MoveRequester,
    ) -> Result<HandoverCheckResult, ProtocolError> {
        let limits = self.sessions.move_limits();
        let mut target = self.peers.connect(peer, limits.git_timeout).await?;
        let epoch = departure
            .record
            .custody
            .as_ref()
            .map_or(0, |custody| custody.epoch);
        let recovery = &departure.recovery;
        target
            .call::<method::HandoverCheck>(HandoverCheckParams {
                move_id: move_id.to_owned(),
                session_id: departure.session_id.clone(),
                source_host_id: self.host_id.clone(),
                requested_by: requested_by(requester),
                epoch_to: epoch.saturating_add(1),
                repository: departure.repository.clone(),
                branch: departure.state.branch.clone(),
                head: departure.state.head.clone(),
                agent: recovery.agent.clone(),
                agent_options: recovery.agent_options.clone(),
                launch_args_digest: Some(crate::session::launch_args_digest(&recovery.args)),
                unattended,
                binding: LaunchBinding::clone(&departure.binding),
                program_version: departure.program_version.clone(),
                size_bytes: departure
                    .conversation_bytes
                    .saturating_add(departure.code_bytes),
                skip_repo_hooks: recovery.skip_repo_hooks,
                hook_scripts: departure.hook_scripts.clone(),
                filters: departure.filters.clone(),
            })
            .await
            .map_err(call_error)
    }

    /// Carries out the move `move_id` and ends it, however it goes.
    async fn run(&self, move_id: &str, ready: Ready) {
        let id = ready.departure.session_id.clone();
        match Box::pin(self.carry(move_id, ready)).await {
            Ok(()) => info!(session_id = %id.0, move_id, "a move reached its commit"),
            Err(error) if error.code == HALTED => return,
            Err(error) => {
                warn!(session_id = %id.0, move_id, code = %error.code, "a move failed");
                // What the move staged goes first, which leaves a full disk room
                // for the record of its end.
                self.sessions.discard_departure(move_id).await;
                // Refused once a commit may have been sent: the target's answer
                // decides then.
                if let Err(rollback) = self
                    .sessions
                    .rollback_source_move(move_id, &error.code)
                    .await
                {
                    warn!(
                        session_id = %id.0,
                        move_id,
                        code = %rollback.code,
                        "a failed move was not rolled back"
                    );
                }
                return;
            }
        }
        self.sessions.discard_departure(move_id).await;
    }

    /// The commits the capture may leave out, and the one it may link to: what
    /// both hosts hold now. The check of the plan may be older than the last
    /// upload, so a host that sent ahead asks again.
    async fn linkable(
        &self,
        departure: &Departure,
        move_id: &str,
        peer: &HostRef,
        requester: MoveRequester,
        haves: Vec<String>,
    ) -> (Vec<String>, Option<String>) {
        let id = &departure.session_id;
        let Some(sent) = self.sessions.sent_preparation(id, peer).await else {
            return (haves, None);
        };
        match self.check(departure, move_id, peer, false, requester).await {
            Ok(now) => (now.haves, now.prepared_commit.filter(|held| *held == sent)),
            Err(error) => {
                warn!(code = %error.code, "what the target holds is not known");
                (haves, None)
            }
        }
    }

    async fn carry(&self, move_id: &str, ready: Ready) -> Result<(), ProtocolError> {
        let Ready {
            departure,
            peer,
            check,
        } = ready;
        let id = departure.session_id.clone();
        // An upload ahead of the move stops and no other starts, so that what
        // both hosts hold stands still until the move has sent its content.
        let (_cancel, _upload) = self.sessions.claim_writer(&upload_slot(&id)).await;
        self.step(move_id, MoveStep::Fenced, SourceProgress::default())
            .await?;
        self.reach(Halt::Fenced)?;
        #[cfg(test)]
        if self.halt == Some(Halt::PromptAtFence) {
            self.sessions.prompt_arrives(&id).await;
        }
        // A prompt accepted just before the fence cancels the move. The reason
        // the session keeps is what stood in the way.
        let end_background = self.sessions.ends_background(move_id).await?;
        if let Some(blocker) = self
            .sessions
            .busy_blockers(&id, end_background)
            .await
            .into_iter()
            .next()
        {
            return Err(ProtocolError::new(
                ErrorClass::Daemon,
                blocker.code,
                blocker.detail,
                None,
            ));
        }
        // A stopped session reports no background work.
        self.sessions.keep_ended_work(move_id, &id).await?;
        let record = self
            .step(
                move_id,
                MoveStep::Stopping,
                SourceProgress {
                    restart_on_rollback: Some(departure.live),
                    ..SourceProgress::default()
                },
            )
            .await?;
        self.reach(Halt::Stopping)?;
        self.sessions.stop_source_move(move_id).await?;
        self.reach(Halt::Stopped)?;
        // The agent may have started another conversation since the check.
        let departure = self.sessions.reread_departure(departure).await?;

        let (haves, link) = self
            .linkable(&departure, move_id, &peer, record.requested_by, check.haves)
            .await;
        let request = CaptureRequest {
            root: self.sessions.move_root()?,
            move_id: move_id.to_owned(),
            epoch: record.epoch_from,
            // A daemon does not know its own peer id.
            source: ManifestHost {
                host_id: self.host_id.clone(),
                overlay: peer.overlay.clone(),
                peer_id: self.host_id.clone(),
                label: self.host_id.clone(),
            },
            haves,
            link,
        };
        let departing = self.sessions.capture_departure(&departure, request).await?;
        let within = |size: u64, limit: u64| size <= limit;
        let total: u64 = departing.parts.iter().map(|part| part.size).sum();
        if !within(total, check.limits.max_move_bytes)
            || departing
                .parts
                .iter()
                .any(|part| !within(part.size, check.limits.max_part_bytes))
        {
            return Err(failed(
                "limit_exceeded",
                "the move is above the target's limits",
            ));
        }
        self.step(
            move_id,
            MoveStep::Captured,
            SourceProgress {
                manifest_digest: Some(departing.manifest_digest.clone()),
                sent: Some(departing.sent.clone()),
                ..SourceProgress::default()
            },
        )
        .await?;

        self.reach(Halt::Captured)?;
        self.send(move_id, &record, &peer, &departing).await?;
        self.reach(Halt::Sent)?;
        self.step(move_id, MoveStep::Staged, SourceProgress::default())
            .await?;
        self.reach(Halt::Staged)?;
        // Durable before the commit leaves this host.
        self.step(move_id, MoveStep::Releasing, SourceProgress::default())
            .await?;
        self.reach(Halt::Releasing)?;
        self.commit(move_id, &record, &peer, departing.manifest_digest)
            .await?;
        Ok(())
    }

    async fn step(
        &self,
        move_id: &str,
        step: MoveStep,
        progress: SourceProgress,
    ) -> Result<MoveRecord, ProtocolError> {
        self.sessions
            .advance_source_move(move_id, step, progress)
            .await
    }

    /// Sends every part and has the target stage them.
    async fn send(
        &self,
        move_id: &str,
        record: &MoveRecord,
        peer: &HostRef,
        departing: &Departing,
    ) -> Result<(), ProtocolError> {
        let limits = self.sessions.move_limits();
        let mut target = self.peers.connect(peer, limits.git_timeout).await?;
        let opener = Opener::Move {
            move_id: move_id.to_owned(),
            session_id: SessionId(record.session_id.clone()),
            source_host_id: self.host_id.clone(),
            requested_by: requested_by(record.requested_by),
            epoch_to: record.epoch_to,
        };
        for part in &departing.parts {
            self.send_part(&mut target, &opener, part).await?;
        }
        self.reach(Halt::Uploaded)?;
        let staged = HandoverStageParams {
            move_id: move_id.to_owned(),
            session_id: SessionId(record.session_id.clone()),
            source_host_id: self.host_id.clone(),
            manifest_digest: departing.manifest_digest.clone(),
        };
        // An import is several git commands, each as long as one request here.
        // A target that still answers is asked again: it goes on importing, and
        // answers a finished import at once.
        let mut asked = 1;
        loop {
            let Err(error) = target
                .call::<method::HandoverStage>(staged.clone())
                .await
                .map_err(call_error)
            else {
                return Ok(());
            };
            if error.code != "move_peer_unreachable"
                || asked == STAGE_ASKS
                || !self.peers.answers(peer, limits.stream_idle_timeout).await
            {
                return Err(error);
            }
            asked += 1;
            target = self.peers.connect(peer, limits.git_timeout).await?;
        }
    }

    /// Sends what the target misses of `part`, continuing what it holds when
    /// that is the start of this part.
    pub(super) async fn send_part(
        &self,
        target: &mut Client,
        upload: &Opener,
        part: &OutgoingPart,
    ) -> Result<(), ProtocolError> {
        let unreadable = || failed("move_staging_failed", "a staged part cannot be read");
        let mut opened = upload.open(target, part, false).await?;
        if !opened.complete && opened.received > 0 {
            let (path, received) = (part.path.clone(), opened.received);
            let held = tokio::task::spawn_blocking(move || prefix_digest(&path, received))
                .await
                .map_err(|_joined| unreadable())?
                .map_err(|_io| unreadable())?;
            if opened.sha256.as_deref() != Some(held.as_str()) {
                opened = upload.open(target, part, true).await?;
            }
        }
        if opened.complete {
            return Ok(());
        }
        let stream_id = opened
            .stream_id
            .ok_or_else(|| failed("move_staging_failed", "the target gave no stream"))?;
        let mut file = tokio::fs::File::open(&part.path)
            .await
            .map_err(|_io| unreadable())?;
        file.seek(SeekFrom::Start(opened.received))
            .await
            .map_err(|_io| unreadable())?;
        let idle = self.sessions.move_limits().stream_idle_timeout;
        let stream = tokio::time::timeout(idle, target.attach_raw(&stream_id))
            .await
            .map_err(|_silent| failed("move_peer_unreachable", "the part stream did not open"))?
            .map_err(call_error)?;
        let answer = stream
            .send_move_part(&mut file, idle)
            .await
            .map_err(call_error)?;
        if answer.complete {
            Ok(())
        } else {
            Err(failed("move_staging_failed", "a part did not arrive whole"))
        }
    }

    /// Asks the target to take the session. Without its durable answer the move
    /// stays releasing, and the settlement asks again.
    async fn commit(
        &self,
        move_id: &str,
        record: &MoveRecord,
        peer: &HostRef,
        manifest_digest: String,
    ) -> Result<(), ProtocolError> {
        let asked = async {
            let limits = self.sessions.move_limits();
            let mut target = self.peers.connect(peer, limits.git_timeout).await?;
            let answer = target
                .call::<method::HandoverCommit>(HandoverStageParams {
                    move_id: move_id.to_owned(),
                    session_id: SessionId(record.session_id.clone()),
                    source_host_id: self.host_id.clone(),
                    manifest_digest,
                })
                .await
                .map_err(call_error)?;
            self.reach(Halt::Committed)?;
            if let Some(outcome) = answer.outcome {
                let outcome = match outcome {
                    HandoverOutcome::Committed => MoveOutcome::Committed,
                    HandoverOutcome::Revoked => MoveOutcome::Revoked,
                };
                self.sessions.resolve_source_move(move_id, outcome).await?;
            }
            Ok::<_, ProtocolError>(())
        };
        match asked.await {
            Err(error) if error.code == HALTED => Err(error),
            Err(error) => {
                warn!(move_id, code = %error.code, "a commit got no answer; it is asked for again");
                // Whoever watches the session learns that nothing is known yet.
                self.sessions.note_unanswered_commit(move_id).await
            }
            Ok(()) => Ok(()),
        }
    }
}
