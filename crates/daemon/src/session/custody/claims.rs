//! Ownership claims between the hosts of a session.
//!
//! A claim is an epoch and the host that owns the session at it. Claims travel
//! hop by hop between hosts that moved the session to each other: a claim that
//! changes what a host knows leaves a durable notice for every other recorded
//! peer, and one that changes nothing is not forwarded. A host that is
//! unreachable holds back the hosts behind it.
//!
//! Against the highest epoch a host knows:
//!
//! | Claim | Effect |
//! |---|---|
//! | higher epoch | this copy is stopped and marked superseded |
//! | same epoch, same owner | nothing |
//! | same epoch, another owner | conflict, nothing is stopped |
//! | lower epoch | nothing |

// Rust guideline compliant 2026-06-26

use protocol::{
    CustodyState, HostRef, MoveStep, ProtocolError, SessionId, SessionKeepResult,
    SessionRemoveResult, SessionTakeBackParams, SessionTakeBackResult, SupersedeEffect,
};
use tracing::{info, warn};

use super::{move_error, not_durable_error, same_host, CustodyUse};
use crate::session::move_source::TurnState;
use crate::session::{timestamp_now, SessionRegistry, UnansweredStop, UnconfirmedCleanup};
use crate::store::{
    Custody, MoveOutcome, MoveRecord, MoveRequester, MoveRole, SentCheckpoint, Store, StoreMutation,
};

/// Who owns a session and since which epoch, as one host says it.
///
/// Owners are compared by `host_id` only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerClaim {
    /// Ownership epoch.
    pub epoch: u64,
    /// The host that owns the session at it.
    pub owner: HostRef,
}

/// What a claim did here, and what this host knows after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimAnswer {
    /// What happened to this host's copy.
    pub effect: SupersedeEffect,
    /// The highest epoch and owner this host knows, for the caller to apply.
    pub known: OwnerClaim,
    /// This host keeps work newer than what the caller took the session over
    /// from.
    pub newer_work: bool,
}

impl ClaimAnswer {
    /// An answer that says nothing of newer work.
    fn new(effect: SupersedeEffect, known: OwnerClaim) -> Self {
        Self {
            effect,
            known,
            newer_work: false,
        }
    }
}

/// A claim another host has not acknowledged yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingNotice {
    /// The host to tell.
    pub peer: HostRef,
    /// The move that connects this host with it.
    pub move_id: String,
    /// The session.
    pub session_id: SessionId,
    /// What to tell it.
    pub claim: OwnerClaim,
    /// The checkpoint the session was taken over from, for a take-over.
    pub checkpoint_id: Option<String>,
    /// The copy with newer work was removed here.
    pub newer_work_dropped: bool,
}

/// A take-over a peer claims of a checkpoint this host sent it.
#[derive(Debug, Clone)]
struct TakeOverClaim<'a> {
    /// The checkpoint it says it started from.
    checkpoint_id: &'a str,
    /// Whether this copy holds work that checkpoint does not have.
    newer_work_here: bool,
}

/// This host, as a claim names it. The overlay is the one the peer is reached
/// over; a daemon does not know its own peer id.
fn own_host(host_id: &str, overlay: &str) -> HostRef {
    HostRef {
        host_id: host_id.to_owned(),
        overlay: overlay.to_owned(),
        peer_id: String::new(),
        label: host_id.to_owned(),
    }
}

/// What a claim finds here.
#[derive(Clone, Copy)]
enum Held<'a> {
    /// The session has a record, with this custody.
    Registered(Option<&'a Custody>),
    /// Only move records remain.
    Removed,
}

/// Whether `record` is of a move that really ran between the two hosts. A
/// revocation of a move this host never received connects nothing.
fn connects(record: &MoveRecord) -> bool {
    record.role == MoveRole::Source
        || record.outcome != Some(MoveOutcome::Revoked)
        || record.manifest_digest.is_some()
}

/// The custody a claim leaves a registered session with, when it changes it.
/// `arriving` is the record of a take-over the claim tells of.
fn custody_after(
    claim: &OwnerClaim,
    known: &OwnerClaim,
    custody: Option<&Custody>,
    arriving: Option<&MoveRecord>,
    own: &HostRef,
) -> Option<Custody> {
    let claims_another = claim.owner.host_id != known.owner.host_id;
    let state = custody.map_or(CustodyState::Owner, |custody| custody.state);
    // What cannot be compared counts as newer.
    let may_hold_newer_work = match state {
        CustodyState::Owner | CustodyState::Fenced | CustodyState::Releasing => arriving
            .is_none_or(|record| record.reason.as_deref() == Some(protocol::MOVE_NEWER_WORK_HERE)),
        // The owner confirmed that it has everything.
        CustodyState::Away => false,
        _ => custody.is_some_and(|custody| custody.may_hold_newer_work),
    };
    let changed = |state, peer: HostRef| Custody {
        may_hold_newer_work,
        epoch: claim.epoch,
        state,
        // A take-over is the move with the host it names.
        move_id: arriving
            .filter(|record| record.peer.host_id == peer.host_id)
            .map(|record| record.move_id.clone())
            .or_else(|| custody.and_then(|custody| custody.move_id.clone()))
            .or_else(|| arriving.map(|record| record.move_id.clone())),
        peer: Some(peer),
        since: timestamp_now(),
    };
    if claim.epoch > known.epoch {
        // Nobody else may hand this host ownership it does not know of.
        let state = if claim.owner.host_id == own.host_id {
            CustodyState::Conflict
        } else {
            CustodyState::Superseded
        };
        Some(changed(state, claim.owner.clone()))
    } else if claim.epoch < known.epoch {
        None
    } else if arriving.is_some() && state == CustodyState::Releasing && !claims_another {
        // The target started the session from what was sent ahead, not from
        // the move that waits here: that move cannot commit.
        Some(changed(CustodyState::Superseded, claim.owner.clone()))
    } else if claims_another && state != CustodyState::Conflict {
        // The custody names the claimant that is not this host.
        let other = if known.owner.host_id == own.host_id {
            claim.owner.clone()
        } else {
            known.owner.clone()
        };
        Some(changed(CustodyState::Conflict, other))
    } else {
        None
    }
}

/// `claim` with the owner named as this host reaches it: a sender does not
/// know its own peer id, so the recorded reference of the caller or of another
/// peer of the session replaces the one it sent.
fn with_recorded_owner(claim: OwnerClaim, caller: &HostRef, moves: &[MoveRecord]) -> OwnerClaim {
    let owner = std::iter::once(caller)
        .chain(moves.iter().map(|record| &record.peer))
        .find(|peer| peer.host_id == claim.owner.host_id && !peer.peer_id.is_empty())
        .cloned()
        .unwrap_or(claim.owner);
    OwnerClaim {
        epoch: claim.epoch,
        owner,
    }
}

/// The record of a take-over `source` made of a checkpoint sent from here:
/// the move that connects the two from now on. Nothing is left to deliver.
fn taken_over_record(
    session_id: &SessionId,
    move_id: &str,
    claim: &OwnerClaim,
    source: &HostRef,
    taken: &TakeOverClaim<'_>,
) -> MoveRecord {
    let now = timestamp_now();
    MoveRecord {
        schema_version: crate::store::STORE_SCHEMA_VERSION,
        move_id: move_id.to_owned(),
        session_id: session_id.0.clone(),
        role: MoveRole::Source,
        epoch_from: claim.epoch.saturating_sub(1),
        epoch_to: claim.epoch,
        peer: source.clone(),
        step: if taken.newer_work_here {
            MoveStep::NeedsAttention
        } else {
            MoveStep::Away
        },
        manifest_digest: None,
        reason: taken
            .newer_work_here
            .then(|| protocol::MOVE_NEWER_WORK_HERE.to_owned()),
        requested_by: MoveRequester::Owner,
        outcome: Some(MoveOutcome::Committed),
        restart_on_rollback: false,
        interrupted: false,
        request: None,
        sent: None,
        notice_epoch: None,
        notice_owner: None,
        created_at: now.clone(),
        updated_at: now,
        peer_acknowledged: true,
        archived: false,
        post_create: None,
        forgotten: false,
        peer_newer_work: false,
        checkpoint_id: Some(taken.checkpoint_id.to_owned()),
    }
}

/// The record that tells the owner the newer work of a removed copy is gone,
/// `None` when the copy held none.
fn newer_work_dropped(moves: Vec<MoveRecord>, custody: &Custody) -> Option<MoveRecord> {
    let taken_over = |record: &MoveRecord| {
        record.role == MoveRole::Source
            && record.reason.as_deref() == Some(protocol::MOVE_NEWER_WORK_HERE)
    };
    // A take-over of this host's session: the move it made names the owner. A
    // copy superseded otherwise, as the taken one after a take-back, is connected
    // to the owner by the move custody names.
    let (mut record, epoch, owner) = if let Some(index) = moves.iter().position(taken_over) {
        let mut record = moves.into_iter().nth(index)?;
        record.step = MoveStep::Away;
        let (epoch, owner) = (record.epoch_to, record.peer.clone());
        (record, epoch, owner)
    } else {
        if custody.state != CustodyState::Superseded || !custody.may_hold_newer_work {
            return None;
        }
        let move_id = custody.move_id.as_deref()?;
        let record = moves.into_iter().find(|record| record.move_id == move_id)?;
        (record, custody.epoch, custody.peer.clone()?)
    };
    record.reason = Some(protocol::MOVE_NEWER_WORK_DROPPED.to_owned());
    record.notice_epoch = Some(epoch);
    record.notice_owner = Some(owner);
    record.peer_acknowledged = false;
    record.updated_at = timestamp_now();
    Some(record)
}

/// How long ago the checkpoint `id` was captured, which its id records.
fn age_of_capture(id: Option<&str>) -> Option<String> {
    let seconds = id
        .and_then(|id| ulid::Ulid::from_string(id).ok())
        .and_then(|id| id.datetime().elapsed().ok())
        .map(|age| age.as_secs())?;
    let counted = |count: u64, unit: &str| {
        let plural = if count == 1 { "" } else { "s" };
        format!("{count} {unit}{plural} ago")
    };
    Some(match seconds {
        0..=59 => "less than a minute ago".to_owned(),
        60..=3599 => counted(seconds / 60, "minute"),
        3600..=86_399 => counted(seconds / 3600, "hour"),
        _ => counted(seconds / 86_400, "day"),
    })
}

/// The record of a take-back of a session whose move has none here.
fn taken_back_record(
    session_id: &SessionId,
    move_id: &str,
    custody: &Custody,
    peer: &HostRef,
    now: &str,
) -> MoveRecord {
    MoveRecord {
        schema_version: crate::store::STORE_SCHEMA_VERSION,
        move_id: move_id.to_owned(),
        session_id: session_id.0.clone(),
        role: MoveRole::Source,
        epoch_from: custody.epoch,
        epoch_to: custody.epoch,
        peer: peer.clone(),
        step: MoveStep::TakenBack,
        manifest_digest: None,
        reason: None,
        requested_by: MoveRequester::Owner,
        outcome: None,
        restart_on_rollback: false,
        interrupted: false,
        request: None,
        sent: None,
        notice_epoch: None,
        notice_owner: None,
        created_at: now.to_owned(),
        updated_at: now.to_owned(),
        peer_acknowledged: false,
        archived: false,
        post_create: None,
        forgotten: false,
        peer_newer_work: false,
        checkpoint_id: None,
    }
}

/// The highest epoch and owner this host knows of a session.
///
/// A registered session says it in its custody; a removed one in its move
/// records.
fn known_claim(held: Held<'_>, moves: &[MoveRecord], own: &HostRef) -> OwnerClaim {
    let mine = |epoch| OwnerClaim {
        epoch,
        owner: own.clone(),
    };
    if let Held::Registered(custody) = held {
        return custody.map_or_else(
            || mine(0),
            |custody| match (custody.state, &custody.peer) {
                (CustodyState::Owner | CustodyState::Fenced, _) | (_, None) => mine(custody.epoch),
                (_, Some(peer)) => OwnerClaim {
                    epoch: custody.epoch,
                    owner: peer.clone(),
                },
            },
        );
    }
    let committed = moves
        .iter()
        .filter(|record| record.answered() == Some(MoveOutcome::Committed))
        .map(|record| OwnerClaim {
            epoch: record.epoch_to,
            owner: match record.role {
                MoveRole::Source => record.peer.clone(),
                MoveRole::Target => own.clone(),
            },
        });
    let noticed = moves.iter().filter_map(|record| {
        record.notice_epoch.map(|epoch| OwnerClaim {
            epoch,
            owner: record.notice_owner.clone().unwrap_or_else(|| own.clone()),
        })
    });
    committed
        .chain(noticed)
        .max_by_key(|claim| claim.epoch)
        .unwrap_or_else(|| mine(0))
}

/// The records that carry a notice of `claim` to every recorded peer except
/// `from`: the latest move with each peer.
fn notices(
    moves: &[MoveRecord],
    claim: &OwnerClaim,
    from: Option<&HostRef>,
    own: &HostRef,
) -> Vec<MoveRecord> {
    let mut latest: Vec<&MoveRecord> = Vec::new();
    for record in moves {
        let peer = &record.peer.host_id;
        if *peer == own.host_id || from.is_some_and(|from| from.host_id == *peer) {
            continue;
        }
        match latest.iter_mut().find(|kept| kept.peer.host_id == *peer) {
            Some(kept) => {
                if (record.epoch_to, &record.updated_at) > (kept.epoch_to, &kept.updated_at) {
                    *kept = record;
                }
            }
            None => latest.push(record),
        }
    }
    let now = timestamp_now();
    latest
        .into_iter()
        .map(|record| {
            let mut record = record.clone();
            record.notice_epoch = Some(claim.epoch);
            record.notice_owner = Some(claim.owner.clone());
            record.peer_acknowledged = false;
            record.updated_at.clone_from(&now);
            record
        })
        .collect()
}

impl SessionRegistry {
    /// Applies the claim the peer `source` sent over the move `move_id`.
    ///
    /// Only a host that is the other end of a recorded move of the session may
    /// send one, or one this host traces as holding the checkpoint it names in
    /// `taken_over`. A move of the caller that this host has not committed is
    /// revoked first, so it cannot commit after the claim.
    ///
    /// # Errors
    ///
    /// Returns `bad_request`, `move_peer_not_allowed`, the store error,
    /// `session_store_failed` while the outcome is not surely on disk, or the
    /// error of stopping the superseded copy.
    pub async fn supersede_from_peer(
        &self,
        session_id: &SessionId,
        move_id: &str,
        claim: OwnerClaim,
        source: HostRef,
        own_host_id: &str,
        taken_over: Option<&str>,
    ) -> Result<ClaimAnswer, ProtocolError> {
        let epoch_from = super::checked_move_ids(session_id, move_id, claim.epoch)?;
        let own = own_host(own_host_id, &source.overlay);
        // Read before the lock and before the copy is stopped.
        let taken_over = match taken_over {
            Some(checkpoint_id) => Some(TakeOverClaim {
                checkpoint_id,
                newer_work_here: Box::pin(self.holds_newer_work(
                    session_id,
                    &source,
                    checkpoint_id,
                ))
                .await?,
            }),
            None => None,
        };
        // One lock over the check, the revocation and the claim: a commit of
        // the move cannot land between them.
        let _guard = self.lock_lifecycle(session_id).await;
        let moves = self.session_moves(session_id).await?;
        if moves
            .iter()
            .any(|record| record.move_id == move_id && !same_host(&record.peer, &source))
        {
            return Err(ProtocolError::move_peer_not_allowed(
                "no_move_with_this_host",
            ));
        }
        // The first claim of a take-over; a repeated one finds its record.
        let arriving = match taken_over {
            Some(taken) if !moves.iter().any(|record| record.move_id == move_id) => {
                if claim.owner.host_id != source.host_id
                    || self
                        .traced(session_id, &source, taken.checkpoint_id)
                        .await?
                        .is_none()
                {
                    return Err(ProtocolError::move_peer_not_allowed(
                        "no_move_with_this_host",
                    ));
                }
                Some(taken_over_record(
                    session_id, move_id, &claim, &source, &taken,
                ))
            }
            _ => None,
        };
        if arriving.is_none()
            && !moves
                .iter()
                .any(|record| connects(record) && same_host(&record.peer, &source))
        {
            if self.entry_custody(session_id).await.is_ok() {
                return Err(ProtocolError::move_peer_not_allowed(
                    "no_move_with_this_host",
                ));
            }
            return Ok(ClaimAnswer::new(
                SupersedeEffect::Unchanged,
                known_claim(Held::Removed, &moves, &own),
            ));
        }
        // Also a move already settled is resolved, which makes its answer
        // durable.
        let sent_from_here = arriving.is_some()
            || moves
                .iter()
                .any(|record| record.move_id == move_id && record.role == MoveRole::Source);
        if !sent_from_here
            && self
                .resolve_incoming_locked(
                    session_id,
                    move_id,
                    epoch_from,
                    claim.epoch,
                    source.clone(),
                )
                .await?
                .is_none()
        {
            return Err(not_durable_error("the move is not revoked yet"));
        }
        let claim = with_recorded_owner(claim, &source, &moves);
        let answer = self
            .apply_claim_locked(session_id, claim, Some(&source), &own, arriving)
            .await?;
        // Read from the record of the take-over, so that a repeated claim gets
        // the answer the first one did, whatever the stopped copy looks like
        // by then.
        let newer_work = self.may_hold_newer_work(session_id).await.unwrap_or(false);
        Ok(ClaimAnswer {
            newer_work,
            ..answer
        })
    }

    /// What this host traces of the checkpoint `checkpoint_id` it sent `peer`.
    async fn traced(
        &self,
        session_id: &SessionId,
        peer: &HostRef,
        checkpoint_id: &str,
    ) -> Result<Option<SentCheckpoint>, ProtocolError> {
        Ok(self
            .prepared_record(session_id, MoveRole::Source, peer)
            .await?
            .and_then(|record| {
                record
                    .sent
                    .into_iter()
                    .find(|sent| sent.checkpoint_id == checkpoint_id)
            }))
    }

    /// The host this one traces the checkpoint `checkpoint_id` of `session_id`
    /// to, when the caller is it by `host_id` and overlay peer id. Such a
    /// caller is admitted for its claim without the allow-list.
    ///
    /// # Errors
    ///
    /// Returns the store error.
    pub async fn traced_peer(
        &self,
        session_id: &SessionId,
        checkpoint_id: &str,
        host_id: &str,
        overlay: &str,
        peer_id: &str,
    ) -> Result<Option<HostRef>, ProtocolError> {
        Ok(self
            .checkpoint_records()
            .await?
            .into_iter()
            .find(|record| {
                record.same_key(&session_id.0, MoveRole::Source, host_id)
                    && record.peer.overlay == overlay
                    && record.peer.peer_id == peer_id
                    && record
                        .sent
                        .iter()
                        .any(|sent| sent.checkpoint_id == checkpoint_id)
            })
            .map(|record| record.peer))
    }

    /// Whether this copy has gone on since the checkpoint `checkpoint_id` was
    /// captured for `peer`. What cannot be read counts as gone on.
    async fn holds_newer_work(
        &self,
        session_id: &SessionId,
        peer: &HostRef,
        checkpoint_id: &str,
    ) -> Result<bool, ProtocolError> {
        let Some(sent) = self.traced(session_id, peer, checkpoint_id).await? else {
            return Ok(false);
        };
        if !self.has_session(session_id).await {
            return Ok(false);
        }
        let Ok(now) = self.departure(session_id, true).await else {
            return Ok(true);
        };
        Ok(now.state.digest() != sent.tree_digest
            || now.conversation_bytes != sent.conversation_bytes
            || self.turn_state(session_id).await == TurnState::Busy)
    }

    /// The claims this host still has to deliver.
    ///
    /// # Errors
    ///
    /// Returns the store error.
    pub async fn pending_notices(&self) -> Result<Vec<PendingNotice>, ProtocolError> {
        Ok(self
            .load_moves()
            .await?
            .into_iter()
            .filter(|record| !record.peer_acknowledged)
            .filter_map(|record| {
                let newer_work_dropped =
                    record.reason.as_deref() == Some(protocol::MOVE_NEWER_WORK_DROPPED);
                Some(PendingNotice {
                    newer_work_dropped,
                    checkpoint_id: record.checkpoint_id.filter(|_| !newer_work_dropped),
                    claim: OwnerClaim {
                        epoch: record.notice_epoch?,
                        owner: record.notice_owner?,
                    },
                    peer: record.peer,
                    move_id: record.move_id,
                    session_id: SessionId(record.session_id),
                })
            })
            .collect())
    }

    /// Applies what the peer of `notice` answered to it, and marks the notice
    /// delivered.
    ///
    /// # Errors
    ///
    /// Returns the store error, `session_store_failed`, or the error of
    /// stopping a superseded copy; the notice stays pending then.
    pub async fn apply_notice_answer(
        &self,
        notice: &PendingNotice,
        answer: OwnerClaim,
        newer_work: bool,
        own_host_id: &str,
    ) -> Result<(), ProtocolError> {
        let own = own_host(own_host_id, &notice.peer.overlay);
        let id = &notice.session_id;
        let _guard = self.lock_lifecycle(id).await;
        let moves = self.session_moves(id).await?;
        let answer = with_recorded_owner(answer, &notice.peer, &moves);
        self.apply_claim_locked(id, answer, Some(&notice.peer), &own, None)
            .await?;
        let Some(mut record) = self.find_move(&notice.move_id).await? else {
            return Ok(());
        };
        // A newer claim to the same peer stays pending.
        let delivered = record.notice_epoch == Some(notice.claim.epoch)
            && record.notice_owner.as_ref() == Some(&notice.claim.owner);
        if !delivered && !newer_work {
            return Ok(());
        }
        record.peer_acknowledged |= delivered;
        record.peer_newer_work |= newer_work;
        record.updated_at = timestamp_now();
        // The custody is written again so that clients see the new fact.
        let custody = if newer_work {
            self.entry_custody(id).await.ok().flatten()
        } else {
            None
        };
        self.write_claim(id, custody.as_ref(), std::slice::from_ref(&record))
            .await
    }

    /// Returns the ownership of a moved session to this host without an answer
    /// from the other one, at the highest epoch this host knows plus one.
    ///
    /// # Errors
    ///
    /// Returns `session_take_back_refused` without the confirmation or when the
    /// session is not one another host may own, `session_not_found`,
    /// `session_external_read_only`, or the store error.
    pub async fn take_back(
        &self,
        params: &SessionTakeBackParams,
        own_host_id: &str,
    ) -> Result<SessionTakeBackResult, ProtocolError> {
        if !params.confirm {
            return Err(ProtocolError::session_take_back_refused("unconfirmed"));
        }
        let id = &params.session_id;
        self.ensure_not_external(id).await?;
        let guard = self.lock_lifecycle(id).await;
        let Some(custody) = self.entry_custody(id).await? else {
            return Err(ProtocolError::session_take_back_refused("not_moved"));
        };
        match custody.state {
            CustodyState::Releasing
            | CustodyState::Away
            | CustodyState::Superseded
            | CustodyState::Conflict => {}
            CustodyState::Fenced => {
                return Err(ProtocolError::session_take_back_refused("move_running"));
            }
            _ => return Err(ProtocolError::session_take_back_refused("not_moved")),
        }
        // What an owner still brings here is reverted first, so that the copy
        // that is taken back is the whole one.
        self.end_incoming_moves(id).await?;
        let session_id = id.0.clone();
        let owned = self
            .with_store(move |store| store.highest_owned_epoch(&session_id))
            .await?;
        let epoch = custody.epoch.max(owned).saturating_add(1);
        let (Some(move_id), Some(peer)) = (custody.move_id.clone(), custody.peer.clone()) else {
            return Err(move_error(format!(
                "session {} names no move and no other host",
                id.0
            )));
        };
        let own = own_host(own_host_id, &peer.overlay);
        let now = timestamp_now();
        let mut moves = self.session_moves(id).await?;
        match moves.iter_mut().find(|record| record.move_id == move_id) {
            // The move this host sent ends here.
            Some(record) if record.role == MoveRole::Source => {
                record.step = MoveStep::TakenBack;
                record.restart_on_rollback = false;
            }
            Some(_) => {}
            None => moves.push(taken_back_record(id, &move_id, &custody, &peer, &now)),
        }
        // The conversation is back before the session can be resumed.
        if let Some(record) = moves
            .iter_mut()
            .find(|record| record.move_id == move_id && record.role == MoveRole::Source)
        {
            if !self.restore_archived_conversation(record).await? && record.archived {
                record.reason = Some(protocol::MOVE_CONVERSATION_EXPIRED.to_owned());
            }
            record.archived = false;
        }
        // The copy with the newer work is the session again.
        for record in &mut moves {
            if record.reason.as_deref() == Some(protocol::MOVE_NEWER_WORK_HERE) {
                record.reason = None;
            }
        }
        let claim = OwnerClaim {
            epoch,
            owner: own.clone(),
        };
        let mut records = notices(&moves, &claim, None, &own);
        // The move custody names holds what the take-back changed, also when a
        // later move with the same host is the one that carries the notice.
        if !records.iter().any(|record| record.move_id == move_id) {
            records.extend(
                moves
                    .iter()
                    .find(|record| record.move_id == move_id)
                    .cloned(),
            );
        }
        let custody = Custody {
            epoch,
            state: CustodyState::Owner,
            move_id: Some(move_id),
            peer: Some(peer),
            since: now,
            may_hold_newer_work: false,
        };
        self.write_claim(id, Some(&custody), &records).await?;
        drop(guard);
        info!(
            session_id = %id.0,
            session.epoch = epoch,
            "session taken back; the other hosts are told when they are reachable"
        );
        Ok(SessionTakeBackResult {
            session: self.inspect(id).await?,
        })
    }

    /// The take-over `custody` names when its owner has not heard of it: a
    /// session this host has passed on since is not its to withdraw.
    async fn untold_take_over(&self, id: &SessionId, custody: &Custody) -> Option<MoveRecord> {
        if custody.state != CustodyState::Owner {
            return None;
        }
        let record = self.find_move(custody.move_id.as_deref()?).await;
        let record = record.unwrap_or_else(|error| {
            warn!(session_id = %id.0, code = %error.code, "the move of a session cannot be read");
            None
        })?;
        // A take-back of this host names a higher epoch.
        (record.role == MoveRole::Target
            && record.outcome == Some(MoveOutcome::Committed)
            && record.notice_epoch == Some(record.epoch_to)
            && record.epoch_to == custody.epoch
            && !record.peer_acknowledged)
            .then_some(record)
    }

    /// Withdraws the take-over `custody` names when its owner has not heard of
    /// it: the copy it made was the only one of this host and is removed, so
    /// the owner keeps the session.
    async fn withdraw_untold_take_over(&self, id: &SessionId, custody: &Custody) {
        let _guard = self.lock_lifecycle(id).await;
        let Some(mut record) = self.untold_take_over(id, custody).await else {
            return;
        };
        record.step = MoveStep::Revoked;
        record.notice_epoch = None;
        record.notice_owner = None;
        record.peer_acknowledged = true;
        record.updated_at = timestamp_now();
        if let Err(error) = self
            .write_claim(id, None, std::slice::from_ref(&record))
            .await
        {
            warn!(session_id = %id.0, code = %error.code, "the owner is still told of a removed copy");
        }
    }

    /// Ends the moves of the removed session `id` that had sent nothing: nothing
    /// is left that could carry them.
    async fn end_requests_of_removed(&self, id: &SessionId) {
        let open = match self.session_moves(id).await {
            Ok(records) => records,
            Err(error) => {
                warn!(session_id = %id.0, code = %error.code, "moves of a removed session stay");
                return;
            }
        };
        for record in open.into_iter().filter(|record| {
            record.role == MoveRole::Source
                && record.outcome.is_none()
                && record.step != MoveStep::Releasing
        }) {
            if let Err(error) = self
                .rollback_source_move(&record.move_id, "session_removed")
                .await
            {
                warn!(session_id = %id.0, code = %error.code, "a move of a removed session stays");
            }
        }
    }

    /// Revokes every move that brings `id` here and reverts its import. The
    /// caller holds the lifecycle lock.
    async fn end_incoming_moves(&self, id: &SessionId) -> Result<(), ProtocolError> {
        let open: Vec<MoveRecord> = self
            .session_moves(id)
            .await?
            .into_iter()
            .filter(|record| record.role == MoveRole::Target && record.outcome.is_none())
            .collect();
        if open.is_empty() {
            return Ok(());
        }
        for record in open {
            let resolved = self
                .resolve_incoming_locked(
                    id,
                    &record.move_id,
                    record.epoch_from,
                    record.epoch_to,
                    record.peer,
                )
                .await?;
            if resolved.is_none() {
                return Err(not_durable_error("the move is not revoked yet"));
            }
        }
        let root = self.move_root()?;
        self.clear_revoked_imports(id, &root).await
    }

    /// Applies `claim`, which came from `from`, to what this host knows. The
    /// caller holds the lifecycle lock.
    async fn apply_claim_locked(
        &self,
        id: &SessionId,
        claim: OwnerClaim,
        from: Option<&HostRef>,
        own: &HostRef,
        arriving: Option<MoveRecord>,
    ) -> Result<ClaimAnswer, ProtocolError> {
        // `None` when the session has no record here.
        let registered = self.entry_custody(id).await.ok();
        let moves = self.session_moves(id).await?;
        let held = registered
            .as_ref()
            .map_or(Held::Removed, |custody| Held::Registered(custody.as_ref()));
        let known = known_claim(held, &moves, own);
        let claims_another = claim.owner.host_id != known.owner.host_id;
        let newer = claim.epoch > known.epoch || (claim.epoch == known.epoch && claims_another);

        let Some(custody) = registered else {
            let (effect, known) = (SupersedeEffect::Unchanged, known.clone());
            if !newer {
                return Ok(ClaimAnswer::new(effect, known));
            }
            let mut records = notices(&moves, &claim, from, own);
            records.extend(arriving);
            self.write_claim(id, None, &records).await?;
            let known = if claim.epoch > known.epoch {
                claim
            } else {
                known
            };
            return Ok(ClaimAnswer::new(effect, known));
        };

        let state = custody
            .as_ref()
            .map_or(CustodyState::Owner, |custody| custody.state);
        let next = custody_after(&claim, &known, custody.as_ref(), arriving.as_ref(), own);

        let mut records = next
            .as_ref()
            .map(|_| notices(&moves, &claim, from, own))
            .unwrap_or_default();
        // A claim already applied is written again: the earlier write may not
        // have reached the disk, and its stop may have failed.
        let again = next.is_none()
            && matches!(state, CustodyState::Superseded | CustodyState::Conflict)
            && claim.epoch == known.epoch;
        let write = next
            .clone()
            .or_else(|| again.then(|| custody.clone()).flatten());
        let current = next.or(custody);
        let effect = match (&write, current.as_ref().map(|custody| custody.state)) {
            (Some(_), Some(CustodyState::Superseded)) => SupersedeEffect::Superseded,
            (Some(_), Some(CustodyState::Conflict)) => SupersedeEffect::Conflict,
            _ => SupersedeEffect::Unchanged,
        };
        let recorded = arriving.is_some();
        records.extend(arriving);
        let durable = if write.is_some() || recorded {
            self.write_claim(id, write.as_ref(), &records).await
        } else {
            Ok(())
        };
        // The copy is stopped even when the record may not be on disk.
        if effect == SupersedeEffect::Superseded {
            self.stop_forbidden_runtime(id).await?;
        }
        durable?;

        let known = match current.as_ref() {
            Some(custody) if custody.state == CustodyState::Conflict => OwnerClaim {
                epoch: custody.epoch,
                // The claimant the caller does not name.
                owner: custody
                    .peer
                    .clone()
                    .filter(|peer| peer.host_id != claim.owner.host_id)
                    .unwrap_or_else(|| own.clone()),
            },
            current => known_claim(Held::Registered(current), &moves, own),
        };
        Ok(ClaimAnswer::new(effect, known))
    }

    /// Whether another host owns `id` and the copy here was stopped for it.
    pub(crate) async fn is_superseded(&self, id: &SessionId) -> bool {
        matches!(
            self.entry_custody(id).await,
            Ok(Some(custody)) if custody.state == CustodyState::Superseded
        )
    }

    /// Whether the copy of `id` here may hold work its owner does not have.
    ///
    /// # Errors
    ///
    /// Returns the store error.
    pub(crate) async fn may_hold_newer_work(&self, id: &SessionId) -> Result<bool, ProtocolError> {
        Ok(self
            .entry_custody(id)
            .await?
            .is_some_and(|custody| custody.may_hold_newer_work))
    }

    /// Whether `id` is `peer`'s here, at `epoch` or later.
    pub(crate) async fn is_taken_over(&self, id: &SessionId, peer: &HostRef, epoch: u64) -> bool {
        matches!(
            self.entry_custody(id).await,
            Ok(Some(custody))
                if custody.state == CustodyState::Superseded
                    && custody.epoch >= epoch
                    && custody
                        .peer
                        .as_ref()
                        .is_some_and(|owner| owner.host_id == peer.host_id)
        )
    }

    /// [`Self::remove_with`] with the owner's answer on newer work that only
    /// this copy of a moved session holds.
    ///
    /// # Errors
    ///
    /// The errors of [`Self::remove`], and `session_remove_newer_work` when
    /// such work would be lost without `lose_newer_work`.
    pub async fn remove_with_consent(
        &self,
        id: &SessionId,
        cleanup: UnconfirmedCleanup,
        lose_newer_work: bool,
    ) -> Result<SessionRemoveResult, ProtocolError> {
        self.refuse_losing_sandbox_work(id).await?;
        let custody = self.entry_custody(id).await.ok().flatten();
        // A copy this host does not own.
        let superseded = custody
            .as_ref()
            .is_some_and(|custody| custody.state != CustodyState::Owner);
        // A copy that goes for good leaves the store free for a later move
        // here; so does one whose take-over the owner never heard of.
        let withdrawn = match &custody {
            Some(custody) => self.untold_take_over(id, custody).await.is_some(),
            None => false,
        };
        let held = if superseded || withdrawn {
            self.conversation_held(id).await
        } else {
            Vec::new()
        };
        let removed = self
            .remove_with_unanswered(id, cleanup, UnansweredStop::Refuse, lose_newer_work)
            .await?;
        self.end_requests_of_removed(id).await;
        if let Some(custody) = &custody {
            self.withdraw_untold_take_over(id, custody).await;
        }
        if let Some(custody) = custody.as_ref().filter(|_| superseded) {
            self.note_newer_work_dropped(id, custody).await;
        }
        // The removal stands; a later move here would run into the files.
        if let Err(error) = self.put_away_removed(held).await {
            warn!(session_id = %id.0, code = %error.code, "a removed conversation stays");
        }
        Ok(removed)
    }

    /// Whether `session.remove` of this one session may go on: the copy is
    /// this host's to delete, and no work only it holds is lost unasked.
    ///
    /// # Errors
    ///
    /// Returns the custody refusal, `session_remove_newer_work` or the store
    /// error.
    pub(crate) async fn ensure_removable(
        &self,
        id: &SessionId,
        lose_newer_work: bool,
    ) -> Result<(), ProtocolError> {
        self.ensure_custody(id, CustodyUse::Remove).await?;
        // A move on its way here may commit into what the removal would delete.
        let arriving = self
            .session_moves(id)
            .await?
            .iter()
            .any(|record| record.role == MoveRole::Target && record.outcome.is_none());
        if arriving {
            return Err(ProtocolError::session_moving());
        }
        if lose_newer_work {
            return Ok(());
        }
        self.refuse_losing_newer_work(id).await
    }

    /// Refuses a removal that would lose work only the copy here holds.
    ///
    /// # Errors
    ///
    /// Returns `session_remove_newer_work` or the store error.
    async fn refuse_losing_newer_work(&self, id: &SessionId) -> Result<(), ProtocolError> {
        let Ok(Some(custody)) = self.entry_custody(id).await else {
            return Ok(());
        };
        if custody.state == CustodyState::Owner || !custody.may_hold_newer_work {
            return Ok(());
        }
        // Only a take-over says from how old a state the other host started.
        let checkpoint = self
            .session_moves(id)
            .await?
            .into_iter()
            .find(|record| record.role == MoveRole::Source && record.checkpoint_id.is_some())
            .and_then(|record| record.checkpoint_id);
        let peer = custody.peer.unwrap_or_else(super::unnamed_host);
        let name = self
            .inner
            .sessions
            .read()
            .await
            .get(id)
            .and_then(|entry| entry.info.name.clone())
            .unwrap_or_else(|| id.0.clone());
        Err(ProtocolError::session_remove_newer_work(
            &name,
            id,
            &peer,
            age_of_capture(checkpoint.as_deref()).as_deref(),
        ))
    }

    /// Stops saying that the other host has newer work of `id`. Nothing is
    /// deleted on either host; a later word of newer work says it again.
    ///
    /// # Errors
    ///
    /// Returns `session_not_found`, `session_external_read_only` or the store
    /// error.
    pub async fn keep_here(&self, id: &SessionId) -> Result<SessionKeepResult, ProtocolError> {
        self.ensure_not_external(id).await?;
        {
            let _guard = self.lock_lifecycle(id).await;
            let custody = self.entry_custody(id).await?;
            let dismissed: Vec<MoveRecord> = self
                .session_moves(id)
                .await?
                .into_iter()
                .filter(|record| record.peer_newer_work)
                .map(|mut record| {
                    record.peer_newer_work = false;
                    record.updated_at = timestamp_now();
                    record
                })
                .collect();
            if !dismissed.is_empty() {
                self.write_claim(id, custody.as_ref(), &dismissed).await?;
            }
        }
        Ok(SessionKeepResult {
            session: self.inspect(id).await?,
        })
    }

    /// Queues the word that the copy of `id` with newer work was removed here.
    /// The caller has removed the session, whose custody was `custody`.
    pub(crate) async fn note_newer_work_dropped(&self, id: &SessionId, custody: &Custody) {
        let _guard = self.lock_lifecycle(id).await;
        let noted = async {
            let Some(record) = newer_work_dropped(self.session_moves(id).await?, custody) else {
                return Ok(());
            };
            self.write_claim(id, None, std::slice::from_ref(&record))
                .await
        };
        // The removal stands; the other host keeps naming the newer work.
        let noted: Result<(), ProtocolError> = noted.await;
        if let Err(error) = noted {
            warn!(session_id = %id.0, code = %error.code, "the removal of newer work is not noted");
        }
    }

    /// Takes the word of `source` that the newer work it held of the take-over
    /// `move_id` is gone.
    ///
    /// # Errors
    ///
    /// Returns the store error or `session_store_failed`.
    pub(crate) async fn forget_newer_work_of_peer(
        &self,
        id: &SessionId,
        move_id: &str,
        source: &HostRef,
    ) -> Result<(), ProtocolError> {
        let _guard = self.lock_lifecycle(id).await;
        let Some(mut record) = self.find_move(move_id).await?.filter(|record| {
            record.session_id == id.0 && record.peer_newer_work && same_host(&record.peer, source)
        }) else {
            return Ok(());
        };
        record.peer_newer_work = false;
        record.updated_at = timestamp_now();
        let custody = self.entry_custody(id).await.ok().flatten();
        self.write_claim(id, custody.as_ref(), std::slice::from_ref(&record))
            .await
    }

    async fn session_moves(&self, id: &SessionId) -> Result<Vec<MoveRecord>, ProtocolError> {
        // A registry without a store has never recorded a move.
        if self.inner.store.is_none() {
            return Ok(Vec::new());
        }
        let mut moves = self.load_moves().await?;
        moves.retain(|record| record.session_id == id.0);
        Ok(moves)
    }

    /// Writes custody and notices in one rewrite, then installs the custody on
    /// the registered entry.
    async fn write_claim(
        &self,
        id: &SessionId,
        custody: Option<&Custody>,
        records: &[MoveRecord],
    ) -> Result<(), ProtocolError> {
        // The view shows the step of the move the custody names, also when
        // this write does not carry its record.
        let shown = match custody.and_then(|custody| custody.move_id.as_deref()) {
            Some(move_id) if !records.iter().any(|record| record.move_id == move_id) => {
                self.find_move(move_id).await?
            }
            _ => None,
        };
        let persist = self.inner.persist_lock.lock().await;
        let mut written = self.write_ownership(id, custody, records).await?;
        if matches!(written, StoreMutation::CommittedDurabilityUncertain { .. }) {
            // A second rewrite reaches the disk after a transient sync failure.
            written = self.write_ownership(id, custody, records).await?;
        }
        let not_durable = match written {
            StoreMutation::CommittedDurabilityUncertain { error, .. } => Some(error),
            StoreMutation::Synced(_) => None,
        };
        let on_peer = self.peer_has_newer_work(id).await;
        let published = match custody {
            Some(custody) => {
                let named = records
                    .iter()
                    .chain(&shown)
                    .find(|record| custody.move_id.as_deref() == Some(&record.move_id));
                let mut sessions = self.inner.sessions.write().await;
                sessions.get_mut(id).map(|entry| {
                    self.set_entry_custody(entry, Some(custody.clone()), named, on_peer);
                    entry.published_info()
                })
            }
            None => None,
        };
        drop(persist);
        self.inner.move_written.notify_one();
        if let Some(info) = published {
            self.emit(protocol::event::SESSION_UPDATED, &info);
        }
        match not_durable {
            None => Ok(()),
            Some(error) => {
                warn!(session_id = %id.0, error = %error, "an ownership claim may not be on disk");
                Err(not_durable_error(&error))
            }
        }
    }

    async fn write_ownership(
        &self,
        id: &SessionId,
        custody: Option<&Custody>,
        records: &[MoveRecord],
    ) -> Result<StoreMutation<bool>, ProtocolError> {
        let session_id = id.0.clone();
        let custody = custody.cloned();
        let records = records.to_vec();
        self.with_store(move |store: &Store| {
            store.record_ownership(&session_id, custody.as_ref(), &records)
        })
        .await
    }
}
