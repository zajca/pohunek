//! Raw attach stream tokens, redemption, and lifecycle.

use super::custody::{refusal, CustodyUse};
use super::{
    debug, event, event_payload, session_not_found, session_not_running, AtomicU64, AttachEvent,
    CancellationToken, ErrorClass, Ordering, ProtocolError, RuntimeHandle, SessionAttachParams,
    SessionId, SessionRegistry, SessionState, SystemTime, UNIX_EPOCH,
};
use crate::runtime::DataStream;

/// Longest accepted `session.attach` client label, in bytes.
///
/// The label is echoed by `session.inspect`, so it is bounded and printable.
const MAX_CLIENT_LABEL_BYTES: usize = 64;

/// Random bytes in a minted attach stream id.
///
/// Stream ids are bearer handles: `session.inspect` lists them to any caller
/// that can inspect, so predicting one must not be possible from an earlier
/// id. 128 bits of OS randomness hex-encoded (32 chars) keeps the id within
/// the worker `StreamId` alphabet and length limit while making a guess
/// infeasible; the rights checks on detach and redeem are the second layer.
const STREAM_ID_RANDOM_BYTES: usize = 16;

/// Draws tried for a fresh stream id before minting fails closed.
///
/// A collision with a live pending id needs a 128-bit repeat; the bound only
/// keeps a broken entropy source from looping forever.
const STREAM_ID_MAX_DRAWS: usize = 4;

fn runtime_is_lost(entry: &super::SessionEntry) -> bool {
    entry
        .info
        .runtime
        .as_ref()
        .is_some_and(|runtime| runtime.state == super::RuntimeState::Lost)
}
use pohunek_worker_protocol::{AttachStart, Dimensions as WorkerDimensions, StreamId};

#[derive(Debug, Clone)]
pub(super) struct PendingAttach {
    pub(super) session_id: SessionId,
    pub(super) initial_dimensions: Option<protocol::TerminalDimensions>,
    /// Resolved ownership for this token, decided at mint so the attach result
    /// can report it before the client connects.
    pub(super) is_owner: bool,
    /// Whether the client asked for the framed stream AND the session can serve
    /// it (live runtime identity, worker at the resume-capable version); the
    /// daemon echoes the format at mint and the bridge frames the stream at
    /// redeem. Framing is decided once here, never re-decided per stream.
    pub(super) framed: bool,
    /// Validated resume point for a framed attach. `None` means the client
    /// offered none, or its coordinate named another worker life (the stale
    /// offset is dropped, never replayed).
    pub(super) resume: Option<protocol::AttachResumePoint>,
    /// Stable client claim, recorded when the token is redeemed. A returning
    /// owner re-claims its role within the grace window through it.
    pub(super) client_label: Option<String>,
    /// Role the client asked for at mint, recorded with the client at redeem:
    /// an explicit `viewer` is never promoted when the owner's grace lapses.
    pub(super) requested: protocol::AttachOwnership,
    pub(super) expires_at: tokio::time::Instant,
}

/// Live attach ownership for one session.
///
/// The map is guarded by a `std` mutex: every access is a short, await-free
/// read or update, so the daemon attach bridge can re-check ownership on each
/// input read without holding a lock across an await.
#[derive(Debug)]
pub(super) struct OwnershipState {
    owner: Option<AttachOwner>,
    /// When the current owner's stream ended; `None` while it is connected.
    owner_gone_at: Option<tokio::time::Instant>,
    /// Redeemed (connected) attach streams of this session, by stream id.
    clients: std::collections::HashMap<String, ClientRecord>,
    /// The owners `take` displaced, oldest first.
    ///
    /// A take can replace a take whose token has not redeemed yet, so this is a
    /// chain rather than a single slot: the pending token it replaced is one
    /// more displaced owner, and the owner the first take displaced must stay
    /// restorable. A `take` whose token never redeems restores the newest entry
    /// left in the chain, and every released token removes its own entry, so a
    /// restore never hands the role to a stream with neither a client nor a
    /// pending token.
    ///
    /// The chain is non-empty only while the owner is an unredeemed token. Every
    /// way a stream becomes the owner as a redeemed stream clears it: redeeming
    /// while it already owns the session, and being restored by a released take
    /// after it redeemed while displaced, whether the stream still has a client
    /// or has already disconnected. Entries below a redeemed owner can never be
    /// popped, because a pop only happens when an unredeemed token is released.
    /// An established owner's stream ending and a lapsed grace clear the chain
    /// too, so it holds at most one entry per `take` minted since the owner last
    /// redeemed, never one per handover of the session.
    displaced_owners: Vec<DisplacedOwner>,
    /// Registration order of the next recorded client. The promotion after a
    /// lapsed grace picks the lowest one, so "oldest" is the connection order
    /// and never depends on the wall clock's resolution.
    next_client_seq: u64,
    /// The stream id that owns the session now, published on every ownership
    /// change. The attach bridge follows it to tell the worker which role its
    /// stream has: the worker answers the basic terminal queries exactly while
    /// no owner stream is live.
    owner_watch: tokio::sync::watch::Sender<Option<String>>,
}

impl Default for OwnershipState {
    fn default() -> Self {
        Self {
            owner: None,
            owner_gone_at: None,
            clients: std::collections::HashMap::new(),
            displaced_owners: Vec::new(),
            next_client_seq: 0,
            owner_watch: tokio::sync::watch::channel(None).0,
        }
    }
}

impl OwnershipState {
    /// Drops the displaced-owner chain below an owner that is redeemed.
    ///
    /// A redeemed owner is either still in `clients` or already disconnected
    /// after redeeming (`owner_gone_at` is set). Entries below it can never be
    /// popped: a pop happens only when an unredeemed token is released, while a
    /// redeemed owner's stream ending clears the chain. Every way a stream
    /// becomes the owner as a redeemed stream calls this, so the chain stays
    /// bounded by the takes minted since that happened.
    fn settle_chain_below_redeemed_owner(&mut self) {
        let owner_is_redeemed = self.owner.as_ref().is_some_and(|owner| {
            self.owner_gone_at.is_some() || self.clients.contains_key(&owner.stream_id)
        });
        if owner_is_redeemed {
            self.displaced_owners.clear();
        }
    }

    /// Number of displaced owners still in the chain, for tests that assert
    /// the bound the code enforces.
    #[cfg(test)]
    pub(super) fn displaced_owner_count(&self) -> usize {
        self.displaced_owners.len()
    }

    /// Publishes the current owner to the session's attach bridges.
    fn publish_owner(&self) {
        let _ = self
            .owner_watch
            .send(self.owner.as_ref().map(|owner| owner.stream_id.clone()));
    }

    /// The ownership view `session.inspect` reports and `attach_ownership`
    /// carries, built from the state under the lock.
    fn view(&self) -> protocol::SessionAttachOwnership {
        let owner_stream = self.owner.as_ref().map(|owner| owner.stream_id.clone());
        let owner = owner_stream
            .as_ref()
            .map(|_| protocol::SessionAttachClient {
                client_label: self
                    .owner
                    .as_ref()
                    .and_then(|owner| owner.client_label.clone()),
                since_ms: self.owner.as_ref().map_or(0, |owner| owner.since_ms),
                owner: true,
                connected: self.owner_gone_at.is_none(),
                // The owner can be a minted token that has not redeemed yet;
                // exposing its id would let a caller redeem it.
                stream_id: None,
            });
        let clients = self
            .clients
            .iter()
            .map(|(stream_id, record)| protocol::SessionAttachClient {
                client_label: record.client_label.clone(),
                since_ms: record.since_ms,
                owner: owner_stream.as_deref() == Some(stream_id.as_str()),
                connected: true,
                stream_id: Some(stream_id.clone()),
            })
            .collect();
        protocol::SessionAttachOwnership { owner, clients }
    }

    /// Whether the state holds nothing an attach could follow any more.
    fn is_empty(&self) -> bool {
        self.owner.is_none() && self.clients.is_empty() && self.displaced_owners.is_empty()
    }
}

#[derive(Debug, Clone)]
struct AttachOwner {
    stream_id: String,
    client_label: Option<String>,
    since_ms: u64,
}

/// An owner displaced by a `take`, with the disconnect state it had then.
#[derive(Debug, Clone)]
struct DisplacedOwner {
    owner: AttachOwner,
    gone_at: Option<tokio::time::Instant>,
}

#[derive(Debug, Clone)]
struct ClientRecord {
    client_label: Option<String>,
    since_ms: u64,
    /// Registration order of this client within its session, from
    /// [`OwnershipState::next_client_seq`].
    connected_seq: u64,
    /// Role the client asked for. A client that asked for `viewer` is never
    /// promoted to owner, however long it stays connected.
    requested: protocol::AttachOwnership,
}

#[derive(Debug, Clone)]
pub(super) struct ActiveAttach {
    pub(super) session_id: SessionId,
    pub(super) cancel: CancellationToken,
}

#[derive(Debug, Clone)]
pub(super) struct RecentAttachFailure {
    pub(super) stream_id: String,
    pub(super) error: ProtocolError,
    pub(super) finished_at: tokio::time::Instant,
}

/// Redeemed raw attach stream state for the API bridge.
#[derive(Debug)]
pub struct RedeemedAttach {
    /// One-shot stream id that was redeemed.
    pub stream_id: String,
    /// Session being attached.
    pub session_id: SessionId,
    /// Whether this attach owns the session's PTY geometry and input.
    pub is_owner: bool,
    /// Whether the bridge frames this stream with ring offsets.
    pub framed: bool,
    /// Whether the redeemed token carried a resume offset the worker may
    /// replay from. A framed resume counts as started even before its first
    /// repaint, so a resume at the ring end accepts live output directly.
    pub resume_sent: bool,
    /// Runtime identity the framed offsets belong to. Absent only when the
    /// session carries no live runtime identity yet.
    pub runtime_identity: Option<protocol::SessionRuntimeIdentity>,
    /// Runtime stream backing the public bridge.
    pub runtime: RedeemedRuntime,
    /// The stream id that owns the session now, published on every ownership
    /// change. The bridge follows it to keep the worker's owner count right.
    pub owner_watch: tokio::sync::watch::Receiver<Option<String>>,
    /// The attach role the worker was opened with, if any.
    ///
    /// The role is decided at mint, so it can differ from the live role at
    /// redeem; the bridge seeds its mirror from this value and reconciles it
    /// once against the live role before it forwards anything.
    pub role_sent: Option<bool>,
    /// Cancellation signal fired by detach or explicit lifecycle revocation.
    pub cancel: CancellationToken,
}

/// Runtime-specific stream already authorized for one public attach.
#[derive(Debug)]
pub enum RedeemedRuntime {
    /// Framed stream connected directly to the durable worker.
    Worker(DataStream),
}

impl SessionRegistry {
    /// Mint a one-shot raw attach stream token for a running session.
    ///
    /// Rejects a *self-feeding* attach: when the client reports (via the
    /// `POHUNEK_SESSION_ID` / `POHUNEK_WORKER_ID` it inherited from a PTY) that it
    /// is running inside this very session worker, its stdout is the
    /// session's own PTY slave, so streaming the PTY's output to it would be
    /// written straight back into the PTY as input and re-read as output — an
    /// infinite, log-flooding loop. Both the session id **and** the daemon
    /// worker id must match. The daemon instance id is not an ownership
    /// identity and therefore cannot weaken self-feedback protection after a
    /// restart. The existence/running check runs first so a stale origin
    /// pointing at a gone/stopped session yields the truthful `session_not_found`/
    /// `session_not_running` rather than a misleading self-feedback error.
    #[expect(
        clippy::too_many_lines,
        reason = "mint validates the request, resolves the live worker life, framing and ownership in one place"
    )]
    pub async fn attach(
        &self,
        params: &SessionAttachParams,
    ) -> Result<protocol::SessionAttachResult, ProtocolError> {
        let id = &params.session_id;
        if params.resume.is_some()
            && params.stream_format != Some(protocol::AttachStreamFormat::Framed)
        {
            return Err(ProtocolError::bad_request(
                "session.attach resume requires stream_format=framed",
            ));
        }
        if let Some(label) = params.client_label.as_deref() {
            if label.is_empty()
                || label.len() > MAX_CLIENT_LABEL_BYTES
                || label.chars().any(char::is_control)
            {
                return Err(ProtocolError::bad_request(
                    "session.attach client_label must be 1..=64 printable bytes",
                ));
            }
        }
        self.prune_expired_pending_attaches().await;
        self.ensure_not_external(id).await?;
        self.ensure_custody(id, CustodyUse::Attach).await?;
        let target_worker_id = {
            let sessions = self.inner.sessions.read().await;
            let entry = sessions.get(id).ok_or_else(|| session_not_found(&id.0))?;
            // A lost runtime is refused when the token is redeemed.
            if entry.info.state != SessionState::Running && !runtime_is_lost(entry) {
                return Err(session_not_running(id));
            }
            entry
                .info
                .runtime
                .as_ref()
                .and_then(|runtime| runtime.worker_id.clone())
        };
        let (live_identity, worker) = {
            let sessions = self.inner.sessions.read().await;
            let entry = sessions.get(id).ok_or_else(|| session_not_found(&id.0))?;
            let worker = match &entry.runtime {
                RuntimeHandle::Worker(worker) => Some(worker.clone()),
                RuntimeHandle::Unavailable(_) => None,
            };
            (super::live_runtime_identity(entry), worker)
        };
        let supports_resume = match &worker {
            Some(worker) => worker.supports_attach_resume().await,
            None => false,
        };
        // Framing is decided once, at mint: the format is echoed only when a
        // live runtime identity exists and the worker negotiated resume, so a
        // minted token never silently falls back to raw between mint and redeem.
        let framed = params.stream_format == Some(protocol::AttachStreamFormat::Framed)
            && live_identity.is_some()
            && supports_resume;
        // A resume point names one worker life: a different worker instance or
        // a different logical-session generation is a stale coordinate. The
        // daemon drops it and replays the snapshot instead, never the offset.
        let resume = if framed {
            match params.resume.as_ref() {
                None => None,
                Some(point) => {
                    let matches = live_identity.as_ref().is_some_and(|runtime| {
                        runtime.worker_instance_id() == point.worker_instance_id()
                            && runtime.runtime_generation() == point.runtime_generation()
                    });
                    if matches {
                        Some(point.clone())
                    } else {
                        tracing::debug!(
                            session_id = %id.0,
                            "attach resume point named another worker life; replaying the snapshot"
                        );
                        None
                    }
                }
            }
        } else {
            None
        };

        // The session exists and is running; only now is a self-feed possible.
        let same_origin_session = params.origin_session_id.as_ref() == Some(id);
        let same_worker = target_worker_id
            .as_deref()
            .is_some_and(|worker| params.origin_worker_id.as_deref() == Some(worker));
        if same_origin_session && same_worker {
            return Err(attach_self_feedback(id));
        }
        let ownership = params.ownership.unwrap_or_default();
        let mut pending_attaches = self.inner.pending_attaches.lock().await;
        let mut stream_id = None;
        for _ in 0..STREAM_ID_MAX_DRAWS {
            let candidate = random_stream_id()?;
            if !pending_attaches.contains_key(&candidate) {
                stream_id = Some(candidate);
                break;
            }
        }
        let stream_id = stream_id.ok_or_else(stream_id_unavailable)?;
        let is_owner =
            self.resolve_ownership(id, &stream_id, ownership, params.client_label.clone());
        let pending = PendingAttach {
            session_id: id.clone(),
            initial_dimensions: params.initial_dimensions,
            is_owner,
            framed,
            resume,
            client_label: params.client_label.clone(),
            requested: ownership,
            expires_at: tokio::time::Instant::now() + self.inner.config.attach_token_ttl,
        };
        pending_attaches.insert(stream_id.clone(), pending);
        Ok(protocol::SessionAttachResult {
            stream_id,
            is_owner: Some(is_owner),
            stream_format: framed.then_some(protocol::AttachStreamFormat::Framed),
        })
    }

    /// Redeem a one-shot attach token and register a live attach stream.
    pub async fn redeem_attach(&self, stream_id: &str) -> Result<RedeemedAttach, ProtocolError> {
        self.prune_expired_pending_attaches().await;
        let pending = {
            let mut pending_attaches = self.inner.pending_attaches.lock().await;
            pending_attaches.remove(stream_id)
        }
        .ok_or_else(|| attach_token_error("attach_not_found", stream_id))?;

        if tokio::time::Instant::now() > pending.expires_at {
            self.release_attach_claim(stream_id, &pending.session_id);
            return Err(attach_token_error("attach_expired", stream_id));
        }

        let session_id = pending.session_id.clone();
        let result = self.redeem_attach_inner(stream_id, pending).await;
        if result.is_err() {
            // The client never connected, so free the token's ownership claim
            // now instead of holding it for the full grace period.
            self.release_attach_claim(stream_id, &session_id);
        }
        result
    }

    #[expect(
        clippy::too_many_lines,
        reason = "redeem re-checks the resume identity and framing, opens the worker stream and records the client in one place"
    )]
    async fn redeem_attach_inner(
        &self,
        stream_id: &str,
        pending: PendingAttach,
    ) -> Result<RedeemedAttach, ProtocolError> {
        let (runtime, loss_reason, runtime_identity) = {
            let sessions = self.inner.sessions.read().await;
            let entry = sessions
                .get(&pending.session_id)
                .ok_or_else(|| session_not_found(&pending.session_id.0))?;
            if let Some(error) = refusal(entry.custody.as_deref(), CustodyUse::Attach) {
                return Err(error);
            }
            if entry.info.state != SessionState::Running {
                return Err(super::not_running_refusal(&pending.session_id, entry));
            }
            (
                entry.runtime.clone(),
                super::runtime_loss_reason(entry),
                super::live_runtime_identity(entry),
            )
        };
        // The resume point was validated at mint; re-check it against the live
        // runtime at redeem, so a worker replaced inside the token TTL window
        // drops the stale offset instead of replaying it.
        let resume = match pending.resume.as_ref() {
            None => None,
            Some(point) => {
                let matches = runtime_identity.as_ref().is_some_and(|live| {
                    live.worker_instance_id() == point.worker_instance_id()
                        && live.runtime_generation() == point.runtime_generation()
                });
                if matches {
                    Some(point.clone())
                } else {
                    debug!(
                        session_id = %pending.session_id.0,
                        "attach resume point went stale between mint and redeem; replaying the snapshot"
                    );
                    None
                }
            }
        };
        let resume_sent = resume.is_some();
        let runtime = match runtime {
            RuntimeHandle::Worker(worker) => {
                // Framing was decided at mint; when the live identity or the
                // resume-capable worker vanished since, refuse with a typed
                // error instead of silently going raw.
                if pending.framed
                    && (runtime_identity.is_none() || !worker.supports_attach_resume().await)
                {
                    return Err(ProtocolError::session_runtime_changed());
                }
                let private_stream_id = StreamId::new(stream_id).map_err(|error| {
                    super::runtime_error("worker_attach_invalid", error.to_string())
                })?;
                // Only the owner's geometry drives the PTY; a viewer attaches at
                // the size the worker already has.
                let dimensions = if pending.is_owner {
                    pending.initial_dimensions
                } else {
                    None
                }
                .map(|dimensions| WorkerDimensions::new(dimensions.cols(), dimensions.rows()))
                .transpose()
                .map_err(|error| {
                    super::runtime_error("worker_attach_invalid", error.to_string())
                })?;
                let mut data = worker
                    .open_attach_with_resume(
                        private_stream_id,
                        AttachStart {
                            dimensions,
                            // The worker answers the basic terminal queries
                            // exactly while no owner stream is live: a viewer's
                            // terminal answers them, but the daemon drops viewer
                            // input, so the program would never see that reply.
                            owner: Some(pending.is_owner),
                        },
                        resume.as_ref().map(|resume| resume.after_offset().get()),
                    )
                    .await
                    .map_err(super::worker_error_to_protocol)?;
                if let Some(update) = data.dimension_update.take() {
                    self.record_dimensions(&pending.session_id, &update).await?;
                }
                RedeemedRuntime::Worker(data)
            }
            RuntimeHandle::Unavailable(state) => {
                return Err(super::unavailable_runtime_error(
                    &pending.session_id,
                    state,
                    loss_reason.as_deref(),
                ));
            }
        };

        let cancel = CancellationToken::new();
        let role_sent = match &runtime {
            RedeemedRuntime::Worker(data) => data.owner_sent,
        };
        {
            let mut active_attaches = self.inner.active_attaches.lock().await;
            active_attaches.insert(
                stream_id.to_owned(),
                ActiveAttach {
                    session_id: pending.session_id.clone(),
                    cancel: cancel.clone(),
                },
            )
        };

        if let Err(err) = self.ensure_session_running(&pending.session_id).await {
            let mut active_attaches = self.inner.active_attaches.lock().await;
            active_attaches.remove(stream_id);
            return Err(err);
        }

        // The client is recorded as connected at redeem, not at mint: a
        // minted-but-never-redeemed token must not show up in `session.inspect`.
        let mut map = self.lock_ownership();
        let state = map.entry(pending.session_id.clone()).or_default();
        let connected_seq = state.next_client_seq;
        state.next_client_seq = state.next_client_seq.saturating_add(1);
        state.clients.insert(
            stream_id.to_owned(),
            ClientRecord {
                client_label: pending.client_label.clone(),
                since_ms: now_ms(),
                connected_seq,
                requested: pending.requested,
            },
        );
        let owner_watch = state.owner_watch.subscribe();
        // The stream is now a live client; if it holds the owner role the chain
        // below it is unreachable (see the helper).
        state.settle_chain_below_redeemed_owner();
        drop(map);

        self.emit_attach(event::ATTACH_OPENED, &pending.session_id, stream_id);
        Ok(RedeemedAttach {
            stream_id: stream_id.to_owned(),
            session_id: pending.session_id,
            is_owner: pending.is_owner,
            framed: pending.framed,
            resume_sent,
            runtime_identity,
            runtime,
            owner_watch,
            role_sent,
            cancel,
        })
    }

    /// The session a pending (not yet redeemed) token names, without
    /// consuming it.
    ///
    /// The redeem path peeks with this before redeeming so a refused redeem
    /// leaves the token live for its legitimate redeemer within the TTL. An
    /// expired token is not a pending token: it is pruned (which releases its
    /// ownership claim) and reported as absent, so the redeem answers the typed
    /// `attach_not_found`/`attach_expired` instead of turning expiry into a
    /// rights decision on a stream that no longer exists.
    pub async fn pending_attach_session_id(&self, stream_id: &str) -> Option<SessionId> {
        self.prune_expired_pending_attaches().await;
        let now = tokio::time::Instant::now();
        self.inner
            .pending_attaches
            .lock()
            .await
            .get(stream_id)
            .filter(|pending| pending.expires_at > now)
            .map(|pending| pending.session_id.clone())
    }

    /// The session an attach stream belongs to, while the stream is pending or active.
    pub async fn attach_session_id(&self, stream_id: &str) -> Option<SessionId> {
        if let Some(active) = self.inner.active_attaches.lock().await.get(stream_id) {
            return Some(active.session_id.clone());
        }
        self.inner
            .pending_attaches
            .lock()
            .await
            .get(stream_id)
            .map(|pending| pending.session_id.clone())
    }

    /// Claim ownership of the session an attached stream belongs to.
    ///
    /// `false` for a stream that is not an active attach of a live session: the
    /// caller cannot tell an unknown stream from a refused claim, so a guessed
    /// id reveals nothing.
    pub async fn claim_stream_ownership(&self, stream_id: &str) -> bool {
        let Some(session_id) = self.attach_session_id(stream_id).await else {
            return false;
        };
        self.claim_ownership(&session_id, stream_id)
    }

    /// Cancel an active raw attach stream. Unknown streams are a no-op.
    pub async fn detach(&self, stream_id: &str) -> protocol::SessionDetachResult {
        let cancel = {
            let active_attaches = self.inner.active_attaches.lock().await;
            active_attaches.get(stream_id).and_then(|active| {
                if active.cancel.is_cancelled() {
                    None
                } else {
                    Some(active.cancel.clone())
                }
            })
        };
        let detached = if let Some(cancel) = cancel {
            cancel.cancel();
            true
        } else {
            false
        };
        let error = if detached {
            None
        } else {
            self.take_attach_failure(stream_id).await
        };
        protocol::SessionDetachResult { detached, error }
    }

    /// Deregister a raw attach stream after its bridge exits.
    pub async fn finish_attach(&self, stream_id: &str, error: Option<ProtocolError>) {
        let active = {
            let mut active_attaches = self.inner.active_attaches.lock().await;
            active_attaches.remove(stream_id)
        };

        if let Some(active) = active {
            self.emit_attach(event::ATTACH_CLOSED, &active.session_id, stream_id);
            self.release_attached_owner(&active.session_id, stream_id);
        }
        if let Some(error) = error {
            self.store_attach_failure(stream_id, error).await;
        }
    }

    /// Whether `stream_id` currently owns `session_id`.
    ///
    /// The owner keeps its role for `attach_owner_grace` after it disconnects,
    /// so a brief reconnect re-attaches without a takeover fight. A timer armed
    /// when the owner disconnects lapses the grace and publishes the promotion
    /// at the deadline; the read re-checks the deadline as a backstop for a
    /// timer that has not run yet, so no read can report a stale owner.
    pub(crate) fn is_attach_owner(&self, session_id: &SessionId, stream_id: &str) -> bool {
        // Input of a session this host does not own is acknowledged and
        // dropped like a viewer's.
        if self.is_input_fenced(session_id) {
            return false;
        }
        let now = tokio::time::Instant::now();
        let grace = self.inner.config.attach_owner_grace;
        let mut map = self.lock_ownership();
        let Some(state) = map.get_mut(session_id) else {
            return false;
        };
        if expire_lapsed_owner(state, now, grace) {
            // The input path reads ownership, and a deadline it meets before the
            // reservation timer runs would otherwise never be announced.
            self.publish_ownership(session_id, state);
        }
        let is_owner = state
            .owner
            .as_ref()
            .is_some_and(|owner| owner.stream_id == stream_id);
        let empty = state.is_empty();
        if empty {
            map.remove(session_id);
        }
        is_owner
    }

    /// The ownership view for `session.inspect`, when a client is attached.
    pub(super) fn attach_ownership_view(
        &self,
        session_id: &SessionId,
    ) -> Option<protocol::SessionAttachOwnership> {
        let now = tokio::time::Instant::now();
        let grace = self.inner.config.attach_owner_grace;
        let mut map = self.lock_ownership();
        let state = map.get_mut(session_id)?;
        if expire_lapsed_owner(state, now, grace) {
            // A read can meet a deadline its timer has not reached yet, so the
            // promotion it makes is announced here too.
            self.publish_ownership(session_id, state);
        }
        let empty = state.is_empty();
        if empty {
            map.remove(session_id);
            return None;
        }
        Some(state.view())
    }

    /// The role a first attach should ask for, as `host.inspect` reports it.
    ///
    /// The registry never applies the policy itself: a request that asks for
    /// `auto` is the same whether the terminal opened for the first time or
    /// woke from a network drop, so only the client knows which one it is. It
    /// reads this role once and asks for it on the attach the operator started.
    #[must_use]
    pub fn attach_default_ownership(&self) -> protocol::AttachOwnership {
        match self.inner.config.attach_ownership {
            pohunek_service_config::AttachOwnershipPolicy::LastWins => {
                protocol::AttachOwnership::Take
            }
            pohunek_service_config::AttachOwnershipPolicy::Sticky => {
                protocol::AttachOwnership::Auto
            }
        }
    }

    /// Make an already redeemed attach stream the owner of its session.
    ///
    /// The promotion twin of [`Self::resolve_ownership`]: the role moves to a
    /// stream the daemon already holds, so the client keeps its connection, its
    /// output history and its screen instead of detaching and attaching again to
    /// take the session. A stream that is not an active attach of `session_id`
    /// answers `false`, exactly like a refused claim, so a caller cannot
    /// enumerate stream ids by trying them.
    ///
    /// The displaced owner is kept the same way a `take` keeps it, and the chain
    /// is settled under the claimer: a redeemed owner is one no later release can
    /// restore, so the entries below it are dropped here for the same reason
    /// (#2661, #2664).
    pub(super) fn claim_ownership(&self, session_id: &SessionId, stream_id: &str) -> bool {
        let now = tokio::time::Instant::now();
        let grace = self.inner.config.attach_owner_grace;
        let since_ms = now_ms();
        let mut map = self.lock_ownership();
        let Some(state) = map.get_mut(session_id) else {
            return false;
        };
        let lapsed = expire_lapsed_owner(state, now, grace);
        let Some(record) = state.clients.get(stream_id).cloned() else {
            if lapsed {
                // The claim changed nothing, but the lapse it met did.
                self.publish_ownership(session_id, state);
            }
            return false;
        };
        let already_owner = state.owner_gone_at.is_none()
            && state
                .owner
                .as_ref()
                .is_some_and(|owner| owner.stream_id == stream_id);
        if !already_owner {
            if let Some(previous) = state.owner.take() {
                let gone_at = state.owner_gone_at.take();
                state.displaced_owners.push(DisplacedOwner {
                    owner: previous,
                    gone_at,
                });
                debug!(
                    session_id = %session_id.0,
                    stream_id,
                    "attach ownership claimed"
                );
            }
            state.owner_gone_at = None;
            state.owner = Some(AttachOwner {
                stream_id: stream_id.to_owned(),
                client_label: record.client_label,
                since_ms,
            });
        }
        state.settle_chain_below_redeemed_owner();
        if let Some(record) = state.clients.get_mut(stream_id) {
            // The client asked for the role by claiming it, so a later lapse of
            // its own grace may promote it again instead of skipping it as a
            // client that attached as a viewer.
            record.requested = protocol::AttachOwnership::Take;
        }
        self.publish_ownership(session_id, state);
        true
    }

    /// Resolve ownership for a freshly minted token.
    ///
    /// `auto` claims a free or lapsed session, and re-claims a disconnected
    /// owner's role when the stable client label matches within the grace
    /// window; `take` always claims; `viewer` never claims. The decision is
    /// made at mint so the attach result can report the role before the client
    /// connects; the client is recorded at redeem, and the token's claim is
    /// freed when it expires, fails to redeem, or its bridge exits.
    fn resolve_ownership(
        &self,
        session_id: &SessionId,
        stream_id: &str,
        requested: protocol::AttachOwnership,
        client_label: Option<String>,
    ) -> bool {
        let now = tokio::time::Instant::now();
        let grace = self.inner.config.attach_owner_grace;
        let since_ms = now_ms();
        let mut map = self.lock_ownership();
        let state = map.entry(session_id.clone()).or_default();
        expire_lapsed_owner(state, now, grace);
        let wants_owner = match requested {
            protocol::AttachOwnership::Viewer => false,
            protocol::AttachOwnership::Take => true,
            // A disconnected owner reserves its role only while other clients
            // stay attached: their next attach must not steal it during the
            // grace window. A returning owner proves itself with its stable
            // client label and gets the role back within the window. When the
            // owner was the only attached client, the session is free at once,
            // so today's single-client reconnect — which carries no ownership
            // data — re-claims immediately.
            protocol::AttachOwnership::Auto => {
                if state.owner.is_none() {
                    true
                } else if state.owner_gone_at.is_some() {
                    let returning = client_label.as_ref().is_some_and(|label| {
                        state
                            .owner
                            .as_ref()
                            .and_then(|owner| owner.client_label.as_ref())
                            == Some(label)
                    });
                    returning || state.clients.is_empty()
                } else {
                    false
                }
            }
        };
        if wants_owner {
            if let Some(previous) = state.owner.take() {
                // Keep the displaced owner so a take whose token never redeems
                // restores it instead of silently demoting it. Replacing a take
                // whose token is still pending pushes that token on top of the
                // owner the earlier take displaced, so the second take cannot
                // forget the still-connected owner the first one displaced.
                let gone_at = state.owner_gone_at.take();
                state.displaced_owners.push(DisplacedOwner {
                    owner: previous,
                    gone_at,
                });
                debug!(
                    session_id = %session_id.0,
                    stream_id,
                    "attach ownership taken over"
                );
            }
            state.owner_gone_at = None;
            state.owner = Some(AttachOwner {
                stream_id: stream_id.to_owned(),
                client_label,
                since_ms,
            });
        }
        self.publish_ownership(session_id, state);
        wants_owner
    }

    /// Release the claim of a token whose client never connected.
    ///
    /// When the released claim holds the owner role, the newest displaced owner
    /// is restored, so a still-connected previous owner is never silently
    /// demoted by a token that never redeemed. A released token that another
    /// take had already displaced drops its own chain entry instead, so a later
    /// restore never revives a stream that cannot have a client.
    fn release_attach_claim(&self, stream_id: &str, session_id: &SessionId) {
        let mut map = self.lock_ownership();
        let mut reservation = None;
        let empty = if let Some(state) = map.get_mut(session_id) {
            state.clients.remove(stream_id);
            if state
                .owner
                .as_ref()
                .is_some_and(|owner| owner.stream_id == stream_id)
            {
                // Restore the newest displaced owner: the released claim was the
                // one on top of the chain, so nothing newer can still claim the
                // role.
                if let Some(displaced) = state.displaced_owners.pop() {
                    state.owner = Some(displaced.owner);
                    state.owner_gone_at = displaced.gone_at;
                    // A restored owner that was already gone resumes its grace
                    // reservation, so its deadline still lapses the role even
                    // when the earlier timer ran while the owner was displaced.
                    if let (Some(owner), Some(gone_at)) =
                        (state.owner.as_ref(), state.owner_gone_at)
                    {
                        reservation = Some((owner.stream_id.clone(), gone_at));
                    }
                    // A take can redeem while it is displaced, and it can also
                    // disconnect before this pop. Either outcome means the
                    // restored owner already redeemed, so the same rule as the
                    // redeem path drops the entries below it, which no pop can
                    // reach any more.
                    state.settle_chain_below_redeemed_owner();
                } else {
                    state.owner = None;
                    state.owner_gone_at = None;
                }
            } else {
                // A token that a later take displaced and that never redeemed
                // releases its own claim here. Drop its entry: the stream can
                // no longer have a client, so a later restore must not make it
                // the owner.
                state
                    .displaced_owners
                    .retain(|displaced| displaced.owner.stream_id != stream_id);
            }
            self.publish_ownership(session_id, state);
            state.is_empty()
        } else {
            false
        };
        if empty {
            map.remove(session_id);
        }
        drop(map);
        if let Some((stream_id, gone_at)) = reservation {
            self.arm_owner_grace(session_id, &stream_id, gone_at);
        }
    }

    /// Mark an attached stream as disconnected; its ownership lapses after
    /// `attach_owner_grace`.
    fn release_attached_owner(&self, session_id: &SessionId, stream_id: &str) {
        let now = tokio::time::Instant::now();
        let mut map = self.lock_ownership();
        let mut reservation = None;
        let empty = if let Some(state) = map.get_mut(session_id) {
            state.clients.remove(stream_id);
            if state
                .owner
                .as_ref()
                .is_some_and(|owner| owner.stream_id == stream_id)
            {
                state.owner_gone_at = Some(now);
                // The take that displaced an earlier owner is established once
                // its stream ran; a later lapse promotes a connected viewer.
                state.displaced_owners.clear();
                reservation = Some((stream_id.to_owned(), now));
            } else if let Some(displaced) = state
                .displaced_owners
                .iter_mut()
                .find(|displaced| displaced.owner.stream_id == stream_id)
            {
                // The displaced owner's stream ended while the take that
                // displaced it was still pending: record when it went, so the
                // owner restored by a failed take lapses instead of holding
                // the role as a phantom nobody can disconnect.
                displaced.gone_at = Some(now);
            }
            self.publish_ownership(session_id, state);
            state.is_empty()
        } else {
            false
        };
        if empty {
            map.remove(session_id);
        }
        drop(map);
        if let Some((stream_id, gone_at)) = reservation {
            self.arm_owner_grace(session_id, &stream_id, gone_at);
        }
    }

    /// Arms the one sleep that lapses a disconnected owner's grace.
    ///
    /// One task is spawned per reservation and sleeps until the deadline, then
    /// publishes the lapse and any promotion, so the worker learns the new role
    /// before a later query is answered. The task re-checks the owner and its
    /// disconnect instant under the lock: a reconnect, a take or a new
    /// reservation since it slept leaves the state untouched, and a stale timer
    /// therefore never lapses a later owner.
    fn arm_owner_grace(
        &self,
        session_id: &SessionId,
        stream_id: &str,
        gone_at: tokio::time::Instant,
    ) {
        let deadline = gone_at + self.inner.config.attach_owner_grace;
        let registry = self.clone();
        let session_id = session_id.clone();
        let stream_id = stream_id.to_owned();
        self.spawn_background("attach_owner_grace", async move {
            tokio::time::sleep_until(deadline).await;
            registry.lapse_owner_grace(&session_id, &stream_id, gone_at);
        });
    }

    /// Lapses the reservation a timer was armed for, if it is still current.
    fn lapse_owner_grace(
        &self,
        session_id: &SessionId,
        stream_id: &str,
        gone_at: tokio::time::Instant,
    ) {
        let now = tokio::time::Instant::now();
        let grace = self.inner.config.attach_owner_grace;
        let mut map = self.lock_ownership();
        let empty = if let Some(state) = map.get_mut(session_id) {
            let same_reservation = state
                .owner
                .as_ref()
                .is_some_and(|owner| owner.stream_id == stream_id)
                && state.owner_gone_at == Some(gone_at);
            if same_reservation && expire_lapsed_owner(state, now, grace) {
                self.publish_ownership(session_id, state);
            }
            state.is_empty()
        } else {
            false
        };
        if empty {
            map.remove(session_id);
        }
    }

    /// Drop the ownership entry of a removed session entirely: ownership is
    /// meaningless once the session is gone, and later bridge exits find no
    /// entry and no-op.
    pub(super) fn drop_ownership_entry(&self, session_id: &SessionId) {
        self.lock_ownership().remove(session_id);
    }

    fn lock_ownership(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::HashMap<SessionId, OwnershipState>> {
        self.inner
            .attach_ownership
            .lock()
            .expect("attach ownership mutex is never poisoned")
    }

    pub(super) async fn cancel_session_attaches(&self, id: &SessionId) {
        let active_attaches = self.inner.active_attaches.lock().await;
        for (stream_id, active) in active_attaches.iter() {
            if active.session_id == *id {
                debug!(session_id = %id.0, stream_id, "cancelling active attach");
                active.cancel.cancel();
            }
        }
    }

    async fn prune_expired_pending_attaches(&self) {
        let now = tokio::time::Instant::now();
        let expired: Vec<(String, SessionId)> = {
            let mut pending_attaches = self.inner.pending_attaches.lock().await;
            let mut expired = Vec::new();
            pending_attaches.retain(|stream_id, pending| {
                if pending.expires_at > now {
                    true
                } else {
                    expired.push((stream_id.clone(), pending.session_id.clone()));
                    false
                }
            });
            expired
        };
        for (stream_id, session_id) in expired {
            self.release_attach_claim(&stream_id, &session_id);
        }
    }

    async fn store_attach_failure(&self, stream_id: &str, error: ProtocolError) {
        let capacity = self.inner.config.attach_result_capacity;
        if capacity == 0 {
            return;
        }
        let now = tokio::time::Instant::now();
        let mut failures = self.inner.recent_attach_failures.lock().await;
        prune_attach_failures(&mut failures, now, self.inner.config.attach_result_ttl);
        while failures.len() >= capacity {
            failures.pop_front();
        }
        failures.push_back(RecentAttachFailure {
            stream_id: stream_id.to_owned(),
            error,
            finished_at: now,
        });
    }

    async fn take_attach_failure(&self, stream_id: &str) -> Option<ProtocolError> {
        let now = tokio::time::Instant::now();
        let mut failures = self.inner.recent_attach_failures.lock().await;
        prune_attach_failures(&mut failures, now, self.inner.config.attach_result_ttl);
        let position = failures
            .iter()
            .position(|failure| failure.stream_id == stream_id)?;
        failures.remove(position).map(|failure| failure.error)
    }

    pub(super) async fn remove_pending_attaches_for_session(&self, id: &SessionId) {
        let removed: Vec<(String, SessionId)> = {
            let mut pending_attaches = self.inner.pending_attaches.lock().await;
            let mut removed = Vec::new();
            pending_attaches.retain(|stream_id, pending| {
                if pending.session_id == *id {
                    removed.push((stream_id.clone(), pending.session_id.clone()));
                    false
                } else {
                    true
                }
            });
            removed
        };
        for (stream_id, session_id) in removed {
            self.release_attach_claim(&stream_id, &session_id);
        }
    }

    fn emit_attach(&self, name: &str, session_id: &SessionId, stream_id: &str) {
        let event = crate::events::event(
            name,
            event_payload(AttachEvent {
                session_id: session_id.clone(),
                stream_id: stream_id.to_owned(),
            }),
        );
        self.publish(event);
    }

    /// Announces the ownership state of `session_id` after it moved.
    ///
    /// The attach bridges follow the owner through the watch, and subscribers
    /// learn every role through an `attach_ownership` event: a live header then
    /// shows a claim, a displacement or the promotion after a lapsed grace
    /// without waiting for an unrelated session event or a reconnect. (#2911)
    fn publish_ownership(&self, session_id: &SessionId, state: &OwnershipState) {
        state.publish_owner();
        let event = crate::events::event(
            event::ATTACH_OWNERSHIP,
            event_payload(protocol::AttachOwnershipEvent {
                session_id: session_id.clone(),
                ownership: state.view(),
            }),
        );
        self.publish(event);
    }
}

fn prune_attach_failures(
    failures: &mut std::collections::VecDeque<RecentAttachFailure>,
    now: tokio::time::Instant,
    ttl: std::time::Duration,
) {
    failures.retain(|failure| now.saturating_duration_since(failure.finished_at) < ttl);
}

/// Clear an owner whose grace period after disconnect has passed.
///
/// The reservation timer calls this at the deadline, so the ownership change is
/// announced then instead of whenever a later read happens to look. A read whose
/// `now` is past the deadline calls it too, as a backstop for a timer that has
/// not run yet.
///
/// When the grace lapses while other clients are connected, the
/// first-registered connected one that did not attach as an explicit viewer is
/// promoted to owner, so the session does not sit ownerless while a client
/// that asked for the role is attached.
///
/// Returns whether the grace lapsed: the caller announces the new roles, since
/// a promotion moves the role of a client that stays connected.
fn expire_lapsed_owner(
    state: &mut OwnershipState,
    now: tokio::time::Instant,
    grace: std::time::Duration,
) -> bool {
    if state.owner.is_some()
        && state
            .owner_gone_at
            .is_some_and(|gone_at| now.saturating_duration_since(gone_at) >= grace)
    {
        state.owner = None;
        state.owner_gone_at = None;
        state.displaced_owners.clear();
        // Every entry in `clients` belongs to a redeemed, still-connected
        // stream; promote the first-registered (oldest connected) one that
        // asked for more than `viewer`. A client that explicitly attached as
        // a viewer keeps its input dropped, so promoting it would give the
        // session an owner whose input never reaches the PTY.
        if let Some((stream_id, record)) = state
            .clients
            .iter()
            .filter(|(_, record)| record.requested != protocol::AttachOwnership::Viewer)
            .min_by_key(|(_, record)| record.connected_seq)
            .map(|(stream_id, record)| (stream_id.clone(), record.clone()))
        {
            state.owner = Some(AttachOwner {
                stream_id,
                client_label: record.client_label,
                since_ms: record.since_ms,
            });
        }
        return true;
    }
    false
}

/// Wall-clock milliseconds since the Unix epoch, for the inspect view.
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// Raised when the attaching client's session and worker IDs match the target.
///
/// The worker ID remains stable across daemon restarts. Stable code:
/// `attach_self_feedback`.
fn attach_self_feedback(id: &SessionId) -> ProtocolError {
    ProtocolError::new(
        ErrorClass::Daemon,
        "attach_self_feedback",
        format!(
            "refusing to attach to session {} from inside its own terminal: \
             that would loop the session's output back into its own input",
            id.0
        ),
        Some(
            "run the attach from a different terminal (one not already inside this session)"
                .to_owned(),
        ),
    )
}

/// A fresh unguessable stream id, or a typed error when the OS entropy
/// source fails. Minting never falls back to a counter: a predictable id
/// would undo the rights checks even though they stay in place.
fn random_stream_id() -> Result<String, ProtocolError> {
    let mut bytes = [0_u8; STREAM_ID_RANDOM_BYTES];
    getrandom::getrandom(&mut bytes).map_err(|err| {
        ProtocolError::new(
            ErrorClass::Daemon,
            "attach_stream_id_unavailable",
            format!("could not generate an attach stream id: {err}"),
            None,
        )
    })?;
    let mut id = String::with_capacity(2 + STREAM_ID_RANDOM_BYTES * 2);
    id.push_str("a-");
    for byte in bytes {
        use std::fmt::Write as _;
        // Writing to a `String` cannot fail.
        let _ = write!(id, "{byte:02x}");
    }
    Ok(id)
}

fn stream_id_unavailable() -> ProtocolError {
    ProtocolError::new(
        ErrorClass::Daemon,
        "attach_stream_id_unavailable",
        "could not generate a unique attach stream id",
        None,
    )
}

fn attach_token_error(code: &'static str, stream_id: &str) -> ProtocolError {
    ProtocolError::new(
        ErrorClass::Runtime,
        code,
        format!("attach stream is not available: {stream_id}"),
        None,
    )
}

/// Generate an opaque id distinguishing this daemon process instance.
///
/// Combines the pid, the wall clock's distance from the epoch, and a process-wide
/// monotonic counter. Two live instances always differ (distinct live pids); a
/// restart on a recycled pid differs as long as the wall clock advances between
/// the two starts; the counter disambiguates registries built within one process
/// at the same instant (e.g. tests). The clock distance is taken in *either*
/// direction so the id never collapses to a fixed value when the clock is set
/// before 1970 (an RTC-less boot before NTP). Used for daemon request origin,
/// worker control identity, and the managed child's launch-time
/// `POHUNEK_DAEMON_ID`. The self-feeding attach guard matches session and worker
/// IDs instead. Not a secret.
pub(super) fn generate_daemon_instance_id() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => elapsed.as_nanos(),
        // Clock is before the epoch: use how far before, so the value still varies
        // with the clock instead of pinning to a fixed 0.
        Err(before_epoch) => before_epoch.duration().as_nanos(),
    };
    format!("d-{}-{nanos}-{seq}", std::process::id())
}
