//! Starting a session here from the checkpoint its owner sent ahead.
//!
//! It is an incoming move without a source: the files this host holds are
//! staged and committed as a move's are, at an epoch above everything known,
//! and the commit leaves the owner a notice that it was superseded.

// Rust guideline compliant 2026-12-23

use std::collections::BTreeSet;
use std::path::Path;

use protocol::{
    CustodyState, HandoverOutcome, HostRef, MoveStep, PreparedSession, ProtocolError, SessionId,
    SessionInfo,
};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use super::custody::checked_move_ids;
use super::move_source::gave_up;
use super::move_stream::{blocking, content_error, stored_manifest_in};
use super::{timestamp_now, SessionRegistry};
use crate::checkpoint::{ContentError, Staging};
use crate::store::{MoveOutcome, MoveRecord, MoveRequester, MoveRole};

/// What this host holds of a session and could start it from.
#[derive(Debug, Clone)]
pub(crate) struct Held {
    pub(crate) peer: HostRef,
    pub(crate) checkpoint_id: String,
    pub(crate) captured_at: String,
    pub(crate) name: Option<String>,
    epoch: u64,
    manifest_digest: String,
}

impl Held {
    /// How old the state is by this host's clock.
    pub(crate) fn age_seconds(&self) -> u64 {
        OffsetDateTime::parse(&self.captured_at, &Rfc3339).map_or(0, |captured| {
            u64::try_from((OffsetDateTime::now_utc() - captured).whole_seconds()).unwrap_or(0)
        })
    }
}

fn refused(reason: &'static str) -> ProtocolError {
    ProtocolError::session_take_over_refused(reason)
}

/// Copies what a preparation holds into the directory of the move that uses it,
/// so that a failed take-over leaves the preparation as it was.
fn copy_files(from: &Path, into: &Path) -> Result<(), ContentError> {
    let listing = std::fs::read_dir(from).map_err(ContentError::io("list what is prepared"))?;
    for entry in listing {
        let entry = entry.map_err(ContentError::io("list what is prepared"))?;
        let regular = entry
            .file_type()
            .map_err(ContentError::io("list what is prepared"))?
            .is_file();
        if regular {
            std::fs::copy(entry.path(), into.join(entry.file_name()))
                .map_err(ContentError::io("copy a prepared part"))?;
        }
    }
    Ok(())
}

impl SessionRegistry {
    /// The newest checkpoint this host could start `id` from.
    ///
    /// # Errors
    ///
    /// Returns `session_take_over_refused` (`not_prepared`, `owned_here` or
    /// `move_running`), or a store or staging error.
    pub(crate) async fn take_over_plan(&self, id: &SessionId) -> Result<Held, ProtocolError> {
        let here = self
            .inner
            .sessions
            .read()
            .await
            .get(id)
            .is_some_and(|entry| !gave_up(entry.custody.as_deref()));
        if here {
            return Err(refused("owned_here"));
        }
        let arriving = self.load_moves().await?.into_iter().any(|record| {
            record.session_id == id.0
                && record.role == MoveRole::Target
                && record.outcome.is_none()
                && record.checkpoint_id.is_none()
        });
        if arriving {
            return Err(refused("move_running"));
        }
        let (peer, slot) = self
            .checkpoint_records()
            .await?
            .into_iter()
            .filter(|record| record.role == MoveRole::Target && record.session_id == id.0)
            .filter_map(|record| Some((record.peer, record.complete?)))
            .max_by(|(_, one), (_, other)| {
                (one.epoch, &one.captured_at).cmp(&(other.epoch, &other.captured_at))
            })
            .ok_or_else(|| refused("not_prepared"))?;
        let manifest_digest = slot
            .manifest_digest
            .clone()
            .ok_or_else(|| refused("not_prepared"))?;
        let directory = self.prepared_root()?.join(&slot.checkpoint_id);
        let digest = manifest_digest.clone();
        let manifest = blocking(move || stored_manifest_in(&directory, &digest)).await?;
        Ok(Held {
            peer,
            checkpoint_id: slot.checkpoint_id,
            captured_at: slot.captured_at,
            name: manifest
                .record
                .get("name")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            epoch: slot.epoch,
            manifest_digest,
        })
    }

    /// What this host could take over, by session id. A preparation that cannot
    /// be read is left out.
    ///
    /// # Errors
    ///
    /// Returns the store error.
    pub(crate) async fn prepared_sessions(&self) -> Result<Vec<PreparedSession>, ProtocolError> {
        let ids: BTreeSet<String> = self
            .checkpoint_records()
            .await?
            .into_iter()
            .filter(|record| record.role == MoveRole::Target && record.complete.is_some())
            .map(|record| record.session_id)
            .collect();
        let mut prepared = Vec::new();
        for id in ids.into_iter().map(SessionId) {
            match self.take_over_plan(&id).await {
                Ok(held) => prepared.push(PreparedSession {
                    age_seconds: held.age_seconds(),
                    session_id: id,
                    name: held.name,
                    peer: held.peer,
                    captured_at: held.captured_at,
                }),
                Err(error) if error.code == "session_take_over_refused" => {}
                Err(error) => {
                    tracing::warn!(session_id = %id.0, code = %error.code, "a preparation cannot be read");
                }
            }
        }
        Ok(prepared)
    }

    /// Starts `id` here from `held`. The work goes on when the caller's
    /// connection drops.
    ///
    /// # Errors
    ///
    /// Returns `session_take_over_refused`, the refusal of the import or the
    /// store error; the host is then as it was.
    pub(crate) async fn take_over(
        &self,
        id: &SessionId,
        held: Held,
        own_host_id: &str,
    ) -> Result<SessionInfo, ProtocolError> {
        let registry = self.clone();
        let (id, own) = (id.clone(), own_host_id.to_owned());
        tokio::spawn(async move { registry.run_take_over(&id, &held, &own).await })
            .await
            .map_err(|_joined| refused("failed"))?
    }

    async fn run_take_over(
        &self,
        id: &SessionId,
        held: &Held,
        own_host_id: &str,
    ) -> Result<SessionInfo, ProtocolError> {
        let move_id = ulid::Ulid::new().to_string();
        let source = held.peer.clone();
        self.open_take_over(id, held, &move_id, own_host_id).await?;
        let digest = held.manifest_digest.clone();
        let made = async {
            self.stage_incoming_move(id.clone(), move_id.clone(), digest.clone(), source.clone())
                .await?;
            self.commit_incoming_move(id.clone(), move_id.clone(), digest, source.clone())
                .await
        };
        match made.await {
            Ok(Some(HandoverOutcome::Committed)) => {
                // The owner is told as soon as it can be reached.
                self.inner.move_written.notify_one();
                self.start_moved_in(&move_id).await;
                // The owner may have been heard of in between.
                match self.entry_custody(id).await? {
                    Some(custody)
                        if matches!(
                            custody.state,
                            CustodyState::Conflict | CustodyState::Superseded
                        ) =>
                    {
                        let claimant = custody
                            .peer
                            .map_or_else(|| "unknown".to_owned(), |peer| peer.label);
                        Err(ProtocolError::session_take_over_conflict(
                            &id.0,
                            &claimant,
                            self.has_live_runtime(id).await,
                        ))
                    }
                    _ => self.inspect(id).await,
                }
            }
            Ok(None) => Err(refused("outcome_unknown")),
            Ok(Some(HandoverOutcome::Revoked)) => Err(refused("revoked")),
            Err(error) => {
                if let Err(left) = self.abandon_take_over(id, &move_id).await {
                    tracing::warn!(code = %left.code, "a failed take-over stays open");
                }
                Err(error)
            }
        }
    }

    /// Records the move that brings `held` in, with copies of its files.
    async fn open_take_over(
        &self,
        id: &SessionId,
        held: &Held,
        move_id: &str,
        own_host_id: &str,
    ) -> Result<(), ProtocolError> {
        let root = self.move_root()?;
        // One that a daemon which ended left open would block this one.
        for stale in self.load_moves().await?.into_iter().filter(|record| {
            record.session_id == id.0
                && record.role == MoveRole::Target
                && record.outcome.is_none()
                && record.checkpoint_id.is_some()
        }) {
            self.abandon_take_over(id, &stale.move_id).await?;
        }
        let _guard = self.lock_lifecycle(id).await;
        let now_held = self.take_over_plan(id).await?;
        if now_held.checkpoint_id != held.checkpoint_id {
            return Err(refused("preparation_changed"));
        }
        let session_id = id.0.clone();
        let owned = self
            .with_store(move |store| store.highest_owned_epoch(&session_id))
            .await?;
        let custody = self
            .entry_custody(id)
            .await
            .ok()
            .flatten()
            .map_or(0, |custody| custody.epoch);
        let epoch_to = held.epoch.max(owned).max(custody).saturating_add(1);
        checked_move_ids(id, move_id, epoch_to)?;
        let from = self.prepared_root()?.join(&held.checkpoint_id);
        let staging = Staging::open(&root, self.inner.config.move_limits)
            .map_err(|error| content_error(&error))?;
        let area_of = move_id.to_owned();
        blocking(move || copy_files(&from, staging.area(&area_of)?.path())).await?;
        let now = timestamp_now();
        let own = HostRef {
            host_id: own_host_id.to_owned(),
            overlay: held.peer.overlay.clone(),
            peer_id: String::new(),
            label: own_host_id.to_owned(),
        };
        self.write_incoming(MoveRecord {
            schema_version: crate::store::STORE_SCHEMA_VERSION,
            move_id: move_id.to_owned(),
            session_id: id.0.clone(),
            role: MoveRole::Target,
            epoch_from: held.epoch,
            epoch_to,
            peer: held.peer.clone(),
            step: MoveStep::Staging,
            manifest_digest: Some(held.manifest_digest.clone()),
            reason: None,
            requested_by: MoveRequester::Owner,
            outcome: None,
            restart_on_rollback: false,
            interrupted: false,
            request: None,
            sent: None,
            notice_epoch: None,
            notice_owner: Some(own),
            created_at: now.clone(),
            updated_at: now,
            peer_acknowledged: false,
            archived: false,
            post_create: None,
            forgotten: false,
            peer_newer_work: false,
            checkpoint_id: Some(held.checkpoint_id.clone()),
        })
        .await
    }

    /// Revokes the take-over `move_id` that did not commit and removes what it
    /// staged.
    async fn abandon_take_over(&self, id: &SessionId, move_id: &str) -> Result<(), ProtocolError> {
        {
            let _guard = self.lock_lifecycle(id).await;
            let Some(record) = self.find_move(move_id).await? else {
                return Ok(());
            };
            let outcome = self
                .resolve_incoming_locked(
                    id,
                    move_id,
                    record.epoch_from,
                    record.epoch_to,
                    record.peer,
                )
                .await?;
            if outcome != Some(HandoverOutcome::Revoked) {
                return Ok(());
            }
        }
        debug_assert!(!matches!(
            self.find_move(move_id)
                .await?
                .and_then(|record| record.outcome),
            Some(MoveOutcome::Committed)
        ));
        self.discard_incoming(move_id).await
    }
}
