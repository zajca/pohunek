//! Turn-end preparation: once the agent of a session has been idle for a
//! while, its capture is sent to the host the `send` entry prepares its
//! repository for.
//!
//! One capture is sent at a time. A session is looked at once per idle
//! period: a turn that begins while its capture is taken discards it, and the
//! end of that turn starts over.

// Rust guideline compliant 2026-12-23

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use protocol::{
    method, HandoverPrepareCompleteParams, HandoverPrepareDropParams, HostRef, MoveFinding,
    MovePeersResult, MoveSendEntry, ProtocolError, SessionId,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use super::allow_list;
use super::drive::{upload_slot, Driver, Opener};
use super::peer::{call_error, PeerLinks};
use crate::checkpoint::{keep_captured, HostRef as ManifestHost, Preparation};
use crate::session::OwnerClaim;
use crate::session::{CaptureRequest, SessionRegistry, TurnState};
use crate::store::{CheckpointRecord, MoveRequester, MoveRole};

/// Why a source record stands still: a limit of one of the hosts.
const PAUSED_LIMIT: &str = "limit";
/// What a worktree can hold that keeps it from moving until a person acts.
const CONTENT_BLOCKERS: [&str; 10] = [
    "git_operation_in_progress",
    "detached_head",
    "no_commit",
    "unmerged_paths",
    "sparse_checkout",
    "nested_repository",
    "dirty_submodule",
    "special_file",
    "path_not_utf8",
    "too_many_private_files",
];

/// The reason a preparation shows for `findings`, when its content is what
/// stands in the way.
fn held_back(findings: &[MoveFinding]) -> Option<&str> {
    findings.iter().find_map(|finding| {
        if finding.code == "limit_exceeded" {
            Some(PAUSED_LIMIT)
        } else {
            CONTENT_BLOCKERS
                .iter()
                .find(|code| **code == finding.code)
                .copied()
        }
    })
}

/// What the current idle period of a session still owes.
#[derive(Debug, Clone, Copy)]
struct Quiet {
    due: Instant,
    done: bool,
    turn: Option<u64>,
}

/// When a target that did not answer a drop is asked again.
#[derive(Debug, Clone, Copy)]
struct Retry {
    due: Instant,
    wait: std::time::Duration,
}

/// Sends captures ahead of moves.
#[derive(Debug)]
pub(crate) struct Preparer {
    sessions: SessionRegistry,
    peers: PeerLinks,
    host_id: String,
    config_dir: Arc<Path>,
    quiet: HashMap<String, Quiet>,
    /// Drops a target still owes, by session and host.
    dropping: HashMap<(String, String), Retry>,
    /// What a scenario lets happen while a capture is under way.
    #[cfg(test)]
    pub(crate) meanwhile: Option<Meanwhile>,
}

/// What can overtake a capture.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Meanwhile {
    /// A prompt reaches the agent while the capture is taken.
    Prompt,
    /// A move takes the session before the capture is sent.
    Move,
}

fn failed(code: &'static str, message: &str) -> ProtocolError {
    ProtocolError::new(protocol::ErrorClass::Daemon, code, message.to_owned(), None)
}

/// Whether the `send` list still prepares what `record` was sent for. A record
/// that holds nothing names no repository; its host has to prepare something.
fn still_prepared(list: &MovePeersResult, record: &CheckpointRecord) -> bool {
    let repository = record
        .complete
        .iter()
        .chain(&record.pending)
        .find_map(|slot| slot.repository.as_deref());
    list.send
        .iter()
        .filter(|entry| entry.peer.host_id == record.peer.host_id)
        .any(|entry| {
            repository.map_or(!entry.prepare.is_empty(), |repository| {
                entry.prepare.iter().any(|project| project == repository)
            })
        })
}

/// A finding that stops the preparation; a running turn or background work
/// only delays a move.
fn codes(findings: &[MoveFinding]) -> String {
    findings
        .iter()
        .map(|finding| finding.code.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

impl Preparer {
    pub(crate) fn new(
        sessions: SessionRegistry,
        peers: PeerLinks,
        host_id: String,
        config_dir: &Path,
    ) -> Self {
        Self {
            sessions,
            peers,
            host_id,
            config_dir: Arc::from(config_dir),
            quiet: HashMap::new(),
            dropping: HashMap::new(),
            #[cfg(test)]
            meanwhile: None,
        }
    }

    /// Prepares what is due, and again when a session changes or falls due.
    pub(crate) async fn run(mut self, stop: CancellationToken) {
        let mut events = self.sessions.subscribe();
        self.sessions.show_preparations().await;
        loop {
            let next = tokio::select! {
                () = stop.cancelled() => break,
                next = self.pass() => next,
            };
            let wait = next.map_or_else(
                || self.sessions.move_limits().retry_max,
                |due| due.saturating_duration_since(Instant::now()),
            );
            tokio::select! {
                () = stop.cancelled() => break,
                // A lagged or closed stream only means: look again.
                _event = events.recv() => {}
                () = tokio::time::sleep(wait) => {}
            }
        }
    }

    /// Prepares every session that is due. Returns when the next one is.
    pub(crate) async fn pass(&mut self) -> Option<Instant> {
        let list = self.list().await?;
        let next = self.prepare_due(&list).await;
        // A host that does not answer a drop must not delay what is due.
        let owed = Box::pin(self.tidy(&list)).await;
        next.into_iter().chain(owed).min()
    }

    async fn prepare_due(&mut self, list: &MovePeersResult) -> Option<Instant> {
        if list.send.iter().all(|entry| entry.prepare.is_empty()) {
            self.quiet.clear();
            return None;
        }
        let settle = self.sessions.move_limits().turn_settle;
        let idle = self.sessions.idle_sessions().await;
        self.quiet
            .retain(|id, _| idle.iter().any(|session| session.0 == *id));
        let mut next: Option<Instant> = None;
        for id in idle {
            let now = Instant::now();
            let turn = self.sessions.turn_marker(&id);
            let fresh = Quiet {
                due: now + settle,
                done: false,
                turn,
            };
            let quiet = self.quiet.entry(id.0.clone()).or_insert(fresh);
            if quiet.turn != turn {
                *quiet = fresh;
            }
            let quiet = *quiet;
            if quiet.done {
                continue;
            }
            let due = if quiet.due > now {
                quiet.due
            } else {
                match self.prepare(&id, list).await {
                    Ok(()) => {
                        self.quiet.insert(
                            id.0.clone(),
                            Quiet {
                                done: true,
                                ..quiet
                            },
                        );
                        continue;
                    }
                    Err(error) => {
                        debug!(session_id = %id.0, code = %error.code, "a preparation waits");
                        let due = now + self.sessions.move_limits().retry_max;
                        self.quiet.insert(id.0.clone(), Quiet { due, ..quiet });
                        due
                    }
                }
            };
            next = Some(next.map_or(due, |next| next.min(due)));
        }
        next
    }

    /// Has a target drop what was sent of a session that can no longer move
    /// from here or is no longer prepared for it, then forgets it here. A
    /// target that does not answer is asked again, less and less often; the
    /// trace of what it may hold stays as long as the session does, while what
    /// is kept here is released once it expires. Also releases what this host
    /// was sent and no longer needs. Returns when to ask next.
    async fn tidy(&mut self, list: &MovePeersResult) -> Option<Instant> {
        let records = match self.sessions.checkpoint_records().await {
            Ok(records) => records,
            Err(error) => {
                warn!(code = %error.code, "preparations cannot be read");
                return None;
            }
        };
        let mut next: Option<Instant> = None;
        for record in records {
            if record.role != MoveRole::Source {
                continue;
            }
            let id = SessionId(record.session_id.clone());
            // A move under way may be building on it.
            if self.sessions.has_outgoing_move(&id).await
                || (self.sessions.may_send(&id).await && still_prepared(list, &record))
            {
                continue;
            }
            let key = (id.0.clone(), record.peer.host_id.clone());
            let now = Instant::now();
            let expired = self.sessions.expired(&record);
            if expired {
                if let Err(error) = self
                    .sessions
                    .release_sent_preparation(&id, &record.peer)
                    .await
                {
                    warn!(session_id = %id.0, code = %error.code, "an expired capture stays kept");
                }
            }
            // The target may have taken a removed session over: its trace stays
            // until the target confirms the drop, while anything is kept of
            // what was sent.
            let released = expired || (record.pending.is_none() && record.complete.is_none());
            let gone = !self.sessions.has_session(&id).await;
            if let Some(retry) = self
                .dropping
                .get(&key)
                .filter(|retry| !(gone && released) && retry.due > now)
            {
                next = Some(next.map_or(retry.due, |next| next.min(retry.due)));
                continue;
            }
            if let Err(error) = self.drop_there(&id, &record.peer).await {
                debug!(session_id = %id.0, code = %error.code, "the target keeps it");
                if !(gone && released) {
                    let limits = self.sessions.move_limits();
                    let wait = self
                        .dropping
                        .get(&key)
                        .map_or(limits.retry_initial, |retry| {
                            (retry.wait * 2).min(limits.retry_max)
                        });
                    let due = now + wait;
                    self.dropping.insert(key, Retry { due, wait });
                    next = Some(next.map_or(due, |next| next.min(due)));
                    continue;
                }
            }
            self.dropping.remove(&key);
            if let Err(error) = self
                .sessions
                .forget_sent_preparation(&id, &record.peer)
                .await
            {
                warn!(session_id = %id.0, code = %error.code, "not forgotten");
            }
        }
        if let Err(error) = self.sessions.release_obsolete_preparations().await {
            warn!(code = %error.code, "an obsolete preparation stays kept");
        }
        next
    }

    async fn drop_there(&self, id: &SessionId, peer: &HostRef) -> Result<(), ProtocolError> {
        let limits = self.sessions.move_limits();
        let mut target = self.peers.connect(peer, limits.git_timeout).await?;
        let answer = target
            .call::<method::HandoverPrepareDrop>(HandoverPrepareDropParams {
                session_id: id.clone(),
                source_host_id: self.host_id.clone(),
            })
            .await
            .map_err(call_error)?;
        let Some(taken) = answer.taken_over else {
            return Ok(());
        };
        let claim = OwnerClaim {
            epoch: taken.epoch,
            owner: peer.clone(),
        };
        self.sessions
            .supersede_from_peer(
                id,
                &taken.move_id,
                claim,
                peer.clone(),
                &self.host_id,
                Some(&taken.checkpoint_id),
            )
            .await?;
        // The target keeps what it holds until it has heard the answer.
        Err(failed(
            "prepare_taken_over",
            "the target took the session over",
        ))
    }

    async fn list(&self) -> Option<MovePeersResult> {
        let dir = Arc::clone(&self.config_dir);
        if let Ok(Ok(list)) = tokio::task::spawn_blocking(move || allow_list::load(&dir)).await {
            Some(list)
        } else {
            warn!("move.toml cannot be read");
            None
        }
    }

    /// The entry that prepares the repository `repository` now.
    async fn entry_for(&self, repository: &str) -> Option<MoveSendEntry> {
        self.list().await?.send.into_iter().find(|entry| {
            entry.prepare.iter().any(|project| project == repository)
                && entry.projects.iter().any(|project| project == repository)
        })
    }

    /// Captures `id` and sends it to the host its repository is prepared for.
    /// `Ok` also for a session nothing is prepared for.
    async fn prepare(&self, id: &SessionId, list: &MovePeersResult) -> Result<(), ProtocolError> {
        // A move of the session takes this place and stops the upload.
        let (cancel, _upload) = self.sessions.claim_writer(&upload_slot(id)).await;
        if self.sessions.has_outgoing_move(id).await {
            return Ok(());
        }
        let Some(departure) = self.ready(id, list).await? else {
            return Ok(());
        };
        let repository = departure.repository.clone();
        let Some(entry) = list.send.iter().find(|entry| {
            entry.prepare.contains(&repository) && entry.projects.contains(&repository)
        }) else {
            return Ok(());
        };
        let driver = Driver {
            sessions: self.sessions.clone(),
            peers: self.peers.clone(),
            host_id: self.host_id.clone(),
            config_dir: Arc::clone(&self.config_dir),
            #[cfg(test)]
            halt: None,
        };
        let peer = driver.host_of(entry).await;
        if !driver.target_takes_moves(&peer).await? {
            return Ok(());
        }
        let checkpoint_id = ulid::Ulid::new().to_string();
        let check = driver
            .check(
                &departure,
                &checkpoint_id,
                &peer,
                false,
                MoveRequester::Owner,
            )
            .await?;
        if self.paused_by_target(id, &peer, &check.blockers).await? {
            return Ok(());
        }
        if check.host_id != peer.host_id || !check.blockers.is_empty() {
            return Err(failed(
                "prepare_blocked",
                "the target would not take a move",
            ));
        }
        let epoch = departure
            .record
            .custody
            .as_ref()
            .map_or(0, |custody| custody.epoch);
        let ours = self
            .sessions
            .begin_sent_preparation(&departure, &peer, &checkpoint_id, epoch)
            .await?;
        // Linked only to what both hosts still hold.
        let link = ours.filter(|ours| check.prepared_commit.as_ref() == Some(ours));
        // Whether the target was asked to keep the capture.
        let mut asked = false;
        let sent = self
            .send(
                &driver,
                &departure,
                &peer,
                &checkpoint_id,
                epoch,
                check.haves,
                link,
                &cancel,
                &mut asked,
            )
            .await;
        let Err(error) = sent else {
            return Ok(());
        };
        let unsent = (!asked).then_some(checkpoint_id.as_str());
        if let Err(abandoned) = self
            .sessions
            .abandon_sent_preparation(id, &peer, unsent)
            .await
        {
            warn!(session_id = %id.0, code = %abandoned.code, "an unsent capture stays kept");
        }
        // Asking again would capture the same and be refused the same: the next
        // turn tries again.
        if matches!(error.code.as_str(), "prepare_limit" | "limit_exceeded") {
            if let Err(paused) = self
                .sessions
                .pause_preparation(id, &peer, PAUSED_LIMIT)
                .await
            {
                warn!(session_id = %id.0, code = %paused.code, "not recorded");
            }
            return Ok(());
        }
        Err(error)
    }

    /// Whether no turn began while the capture was taken, which would have
    /// made it a mixture.
    async fn unchanged_since(&self, departure: &crate::session::Departure) -> bool {
        let id = &departure.session_id;
        let after = self.sessions.departure(id, true).await;
        #[cfg(test)]
        if self.meanwhile == Some(Meanwhile::Prompt) {
            self.sessions.prompt_arrives(id).await;
        }
        self.sessions.turn_state(id).await == TurnState::Idle
            && after.is_ok_and(|after| {
                after.state == departure.state
                    && after.conversation_bytes == departure.conversation_bytes
            })
    }

    /// The session `id` when it can be captured now. One whose content cannot
    /// move is shown as paused.
    async fn ready(
        &self,
        id: &SessionId,
        list: &MovePeersResult,
    ) -> Result<Option<crate::session::Departure>, ProtocolError> {
        // Background work goes on; only what is on disk is captured.
        match self.sessions.departure(id, true).await {
            Ok(departure) => Ok(departure.busy.is_empty().then_some(departure)),
            Err(findings) => {
                debug!(
                    session_id = %id.0,
                    reasons = %codes(&findings),
                    "a session cannot be prepared"
                );
                if let Some(reason) = held_back(&findings) {
                    self.pause(id, list, reason).await?;
                }
                Ok(None)
            }
        }
    }

    /// Shows the preparation of `id` as paused when `blockers` of the target
    /// stay until a person acts there.
    async fn paused_by_target(
        &self,
        id: &SessionId,
        peer: &HostRef,
        blockers: &[MoveFinding],
    ) -> Result<bool, ProtocolError> {
        let Some(reason) = blockers.iter().find_map(|blocker| match &*blocker.code {
            "filter_not_configured" => Some("filter_not_configured"),
            "move_too_large" => Some(PAUSED_LIMIT),
            _ => None,
        }) else {
            return Ok(false);
        };
        self.sessions.pause_preparation(id, peer, reason).await?;
        Ok(true)
    }

    /// Shows that the preparation of `id` stands still because its content
    /// cannot move.
    async fn pause(
        &self,
        id: &SessionId,
        list: &MovePeersResult,
        reason: &str,
    ) -> Result<(), ProtocolError> {
        let Some(repository) = self.sessions.departing_repository(id).await else {
            return Ok(());
        };
        let Some(entry) = list.send.iter().find(|entry| {
            entry.prepare.contains(&repository) && entry.projects.contains(&repository)
        }) else {
            return Ok(());
        };
        let driver = Driver {
            sessions: self.sessions.clone(),
            peers: self.peers.clone(),
            host_id: self.host_id.clone(),
            config_dir: Arc::clone(&self.config_dir),
            #[cfg(test)]
            halt: None,
        };
        let peer = driver.host_of(entry).await;
        self.sessions.pause_preparation(id, &peer, reason).await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the steps of one upload share these"
    )]
    async fn send(
        &self,
        driver: &Driver,
        departure: &crate::session::Departure,
        peer: &HostRef,
        checkpoint_id: &str,
        epoch: u64,
        haves: Vec<String>,
        link: Option<String>,
        cancel: &CancellationToken,
        asked: &mut bool,
    ) -> Result<(), ProtocolError> {
        let id = &departure.session_id;
        let root = self.sessions.prepared_root()?;
        let request = CaptureRequest {
            root,
            move_id: checkpoint_id.to_owned(),
            epoch,
            source: ManifestHost {
                host_id: self.host_id.clone(),
                overlay: peer.overlay.clone(),
                peer_id: self.host_id.clone(),
                label: self.host_id.clone(),
            },
            haves,
            link,
        };
        let departing = self.sessions.capture_departure(departure, request).await?;
        if !self.unchanged_since(departure).await {
            return Err(failed("prepare_overtaken", "the session went on"));
        }
        // The person may have switched preparation off meanwhile.
        if self
            .entry_for(&departure.repository)
            .await
            .is_none_or(|entry| entry.peer.host_id != peer.host_id)
        {
            return Err(failed("prepare_off", "preparation was switched off"));
        }
        let incoming = departing.parts.iter().map(|part| part.size).sum();
        if let Some(record) = self
            .sessions
            .prepared_record(id, MoveRole::Source, peer)
            .await?
        {
            let linked = departing.code.linked.is_some();
            self.sessions
                .check_prepared_cap(&record, incoming, linked)
                .await?;
        }
        self.keep(departure, checkpoint_id, departing.code.clone())
            .await?;
        let limits = self.sessions.move_limits();
        let mut target = self.peers.connect(peer, limits.git_timeout).await?;
        let opener = Opener::Preparation {
            checkpoint_id: checkpoint_id.to_owned(),
            session_id: id.clone(),
            source_host_id: self.host_id.clone(),
            epoch,
        };
        let upload = async {
            for part in &departing.parts {
                driver.send_part(&mut target, &opener, part).await?;
            }
            Ok::<(), ProtocolError>(())
        };
        // A move takes the session and with it the upload.
        #[cfg(test)]
        if self.meanwhile == Some(Meanwhile::Move) {
            cancel.cancel();
        }
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(failed("prepare_overtaken", "a move takes the session"));
            }
            sent = upload => sent?,
        }
        // Not cancelled from here: what the target keeps is recorded here too.
        *asked = true;
        let completed = target
            .call::<method::HandoverPrepareComplete>(HandoverPrepareCompleteParams {
                checkpoint_id: checkpoint_id.to_owned(),
                session_id: id.clone(),
                source_host_id: self.host_id.clone(),
                manifest_digest: departing.manifest_digest.clone(),
            })
            .await
            .map_err(call_error)?;
        if completed.prepared_commit != departing.code.worktree_commit {
            return Err(failed("prepare_differs", "the target kept another commit"));
        }
        let total: u64 = departing.parts.iter().map(|part| part.size).sum();
        let bundle = departing.code.bundle.size;
        self.sessions
            .finish_sent_preparation(
                id,
                peer,
                checkpoint_id,
                departing.manifest_digest,
                completed.prepared_commit,
                total.saturating_sub(bundle),
                bundle,
                departing.code.linked.is_some(),
            )
            .await
    }

    /// Holds the captured objects here too, for the next capture to build on.
    async fn keep(
        &self,
        departure: &crate::session::Departure,
        checkpoint_id: &str,
        code: crate::checkpoint::CodeSection,
    ) -> Result<(), ProtocolError> {
        let context = self.sessions.move_context().await;
        let root = self.sessions.prepared_root()?;
        let (worktree, session_id, checkpoint_id) = (
            departure.worktree.path.clone(),
            departure.session_id.0.clone(),
            checkpoint_id.to_owned(),
        );
        tokio::task::spawn_blocking(move || {
            keep_captured(
                &context,
                &worktree,
                &root,
                Preparation {
                    session_id: &session_id,
                    checkpoint_id: &checkpoint_id,
                },
                &code,
            )
        })
        .await
        .map_err(|_joined| failed("move_staging_failed", "keeping the capture failed"))?
        .map_err(|error| crate::session::content_error(&error))
    }
}
