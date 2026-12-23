//! Receiving the parts of a move: `handover.open` mints a one-use stream id,
//! and the connection that redeems it carries the bytes of one part.
//!
//! The manifest is received first. Every other part is accepted only as the
//! manifest names it, so the size of a move is checked before its upload. A
//! part that is cut off stays, and the next stream resumes it after a digest
//! check of what is here. One stream at a time writes the parts of a move: a
//! newer one stops the older.

// Rust guideline compliant 2026-06-26

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use protocol::{
    ErrorClass, HandoverOpenParams, HandoverOpenResult, HandoverPrepareParams, HostRef,
    MoveRequestedBy, MoveStep, ProtocolError, SessionId,
};
use tokio::sync::OwnedMutexGuard;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::custody::{checked_move_ids, same_host};
use super::{timestamp_now, SessionRegistry};
use crate::checkpoint::{
    Area, ContentError, Manifest, PartWriter, Received, Staging, MAX_MANIFEST_BYTES,
};
use crate::store::{MoveRecord, MoveRequester, MoveRole, StoreMutation};

/// Prefix of the stream ids of move parts, which tells their prelude from an
/// attach.
pub(crate) const MOVE_STREAM_PREFIX: &str = "move-";
/// Name of the part that carries the manifest.
pub(crate) const MANIFEST_PART: &str = "manifest";
/// Random bytes of a stream id.
const STREAM_ID_BYTES: usize = 32;
/// Unredeemed stream ids a host keeps at once: peers mint them.
const MAX_PENDING_STREAMS: usize = 64;
/// Hexadecimal digits of a SHA-256.
const SHA256_DIGITS: usize = 64;

/// The streams of the moves this host receives.
#[derive(Debug, Default)]
pub(super) struct MoveStreams {
    pending: Mutex<HashMap<String, PendingStream>>,
    slots: Mutex<HashMap<String, Slot>>,
    /// Held while a manifest is checked against the staging limits and kept.
    admission: Arc<Mutex<()>>,
}

/// The writer of one move.
#[derive(Debug, Clone, Default)]
struct Slot {
    cancel: CancellationToken,
    writer: Arc<tokio::sync::Mutex<()>>,
}

/// What a minted stream id stands for.
#[derive(Debug, Clone)]
pub(crate) struct PendingStream {
    /// The move.
    pub(crate) move_id: String,
    /// The session it moves.
    pub(crate) session_id: SessionId,
    /// The source, as admitted when the stream was minted.
    pub(crate) source: HostRef,
    part: String,
    size: u64,
    sha256: String,
    offset: u64,
    prefix_sha256: Option<String>,
    expires_at: Instant,
    /// Whether the part belongs to a preparation; `move_id` is then its
    /// checkpoint id.
    prepared: bool,
}

impl PendingStream {
    /// A part of the preparation `params` names, from its start.
    pub(super) fn preparation(
        params: &HandoverPrepareParams,
        source: HostRef,
        expires_at: Instant,
    ) -> Self {
        Self {
            move_id: params.checkpoint_id.clone(),
            session_id: params.session_id.clone(),
            source,
            part: params.part.clone(),
            size: params.size,
            sha256: params.sha256.clone(),
            offset: 0,
            prefix_sha256: None,
            expires_at,
            prepared: true,
        }
    }

    /// Size of the whole part.
    pub(crate) fn size(&self) -> u64 {
        self.size
    }

    /// Name of the part.
    pub(super) fn part(&self) -> &str {
        &self.part
    }

    /// Digest of the whole part.
    pub(super) fn sha256(&self) -> &str {
        &self.sha256
    }
}

/// A redeemed stream: where its bytes go. Dropping it lets the next stream of
/// the move write.
#[derive(Debug)]
pub(crate) struct OpenStream {
    pub(crate) pending: PendingStream,
    pub(crate) writer: PartWriter,
    /// Bytes already here.
    pub(crate) offset: u64,
    /// Bytes the stream still has to bring.
    pub(crate) remaining: u64,
    /// Fires when a newer stream or a settled move stops this one.
    pub(crate) cancel: CancellationToken,
    pub(crate) slot: OwnedMutexGuard<()>,
}

pub(super) fn stream_error(code: &'static str, message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ErrorClass::Daemon, code, message, None)
}

/// The wire form of a refused or failed content operation.
pub(crate) fn content_error(error: &ContentError) -> ProtocolError {
    let code = match error {
        ContentError::Refused { code, .. } => code,
        _ => "move_staging_failed",
    };
    ProtocolError::new(ErrorClass::Daemon, code, error.to_string(), None)
}

fn move_revoked() -> ProtocolError {
    stream_error("move_revoked", "the move is settled on this host")
}

pub(super) fn check_part(name: &str, sha256: &str) -> Result<(), ProtocolError> {
    let index = name.strip_prefix("conversation-");
    let known = name == MANIFEST_PART
        || name == crate::checkpoint::BUNDLE_PART
        || index.is_some_and(|index| {
            !index.is_empty() && index.len() <= 6 && index.bytes().all(|byte| byte.is_ascii_digit())
        });
    let digest = sha256.len() == SHA256_DIGITS
        && sha256
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    if !known || !digest {
        return Err(ProtocolError::bad_request(
            "unknown part or malformed digest",
        ));
    }
    Ok(())
}

fn random_stream_id() -> Result<String, ProtocolError> {
    use std::fmt::Write as _;
    let mut bytes = [0_u8; STREAM_ID_BYTES];
    getrandom::getrandom(&mut bytes).map_err(|error| {
        stream_error(
            "move_stream_id_unavailable",
            format!("could not generate a stream id: {error}"),
        )
    })?;
    let mut id = String::from(MOVE_STREAM_PREFIX);
    for byte in bytes {
        // Writing to a `String` cannot fail.
        let _ = write!(id, "{byte:02x}");
    }
    Ok(id)
}

/// Runs blocking content work and gives it back in wire form.
pub(super) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ContentError> + Send + 'static,
) -> Result<T, ProtocolError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_joined| stream_error("move_staging_failed", "the staging task failed"))?
        .map_err(|error| content_error(&error))
}

/// The manifest kept in `area`, which has the digest `sha256`.
fn stored_manifest(area: &Area, sha256: &str) -> Result<Manifest, ContentError> {
    stored_manifest_in(area.path(), sha256)
}

/// [`stored_manifest`] of the move directory `directory`.
pub(super) fn stored_manifest_in(directory: &Path, sha256: &str) -> Result<Manifest, ContentError> {
    let path = directory.join(MANIFEST_PART);
    let bytes = std::fs::read(path).map_err(ContentError::io("read the manifest"))?;
    Manifest::decode(&bytes, sha256)
}

/// Refuses a manifest that describes another move, or more than the staging
/// limits leave room for.
fn admit_manifest(
    staging: &Staging,
    area: &Area,
    pending: &PendingStream,
    epoch_from: u64,
    max_part_bytes: u64,
) -> Result<(), ContentError> {
    let manifest = stored_manifest(area, &pending.sha256)?;
    if manifest.session_id != pending.session_id.0
        || manifest.source.host_id != pending.source.host_id
        || manifest.epoch != epoch_from
    {
        return Err(ContentError::refused(
            "invalid_manifest",
            "the manifest describes another move",
        ));
    }
    if manifest.largest_part() > max_part_bytes {
        return Err(ContentError::refused(
            "limit_exceeded",
            "a part the manifest names is above its limit",
        ));
    }
    staging.check_claim(
        &pending.move_id,
        manifest.parts_size().saturating_add(pending.size),
    )
}

impl SessionRegistry {
    /// Longest silence of a part stream.
    pub(crate) fn move_stream_idle_timeout(&self) -> std::time::Duration {
        self.inner.config.move_limits.stream_idle_timeout
    }

    fn staging(&self, root: &Path) -> Result<Staging, ContentError> {
        Staging::open(root, self.inner.config.move_limits)
    }

    /// Opens a part of an incoming move for the admitted `source`, creating the
    /// move's record with the first part.
    ///
    /// # Errors
    ///
    /// Returns `move_revoked`, `move_blocked`, the refusal of a part the
    /// manifest does not name, or the store or staging error.
    pub(crate) async fn open_incoming_part(
        &self,
        params: &HandoverOpenParams,
        source: HostRef,
        root: PathBuf,
    ) -> Result<HandoverOpenResult, ProtocolError> {
        check_part(&params.part, &params.sha256)?;
        crate::checkpoint::validate_id(&params.move_id, "move id")
            .map_err(|error| content_error(&error))?;
        let epoch_from = checked_move_ids(&params.session_id, &params.move_id, params.epoch_to)?;
        let limits = self.inner.config.move_limits;
        let limit = if params.part == MANIFEST_PART {
            limits.max_part_bytes.min(MAX_MANIFEST_BYTES as u64)
        } else {
            limits.max_part_bytes
        };
        if params.size > limit {
            return Err(stream_error(
                "limit_exceeded",
                "the part is above its limit",
            ));
        }
        self.expire_incoming_moves(Some(&params.session_id)).await;
        let _guard = self.lock_lifecycle(&params.session_id).await;
        let record = self.incoming_record(params, &source, epoch_from).await?;
        if params.part == MANIFEST_PART
            && record
                .manifest_digest
                .as_ref()
                .is_some_and(|digest| *digest != params.sha256)
        {
            return Err(stream_error(
                "digest_mismatch",
                "the move has another manifest",
            ));
        }
        let pending = PendingStream {
            move_id: params.move_id.clone(),
            session_id: params.session_id.clone(),
            source,
            part: params.part.clone(),
            size: params.size,
            sha256: params.sha256.clone(),
            offset: 0,
            prefix_sha256: None,
            expires_at: Instant::now() + self.inner.config.attach_token_ttl,
            prepared: false,
        };
        let mut received = self
            .received_part(&pending, record.manifest_digest.clone(), root.clone())
            .await?;
        // What was sent ahead need not come again.
        if received.is_none() {
            if let Some(held) = self
                .held_for_move(&pending.session_id, &pending.source)
                .await
            {
                if let Err(error) = self.seed_from(&held, &root, &pending).await {
                    tracing::warn!(code = %error.code, "a held part is not reused");
                }
                received = self
                    .received_part(&pending, record.manifest_digest.clone(), root.clone())
                    .await?;
            }
        }
        if let Some(received) = received.as_ref().filter(|received| received.complete) {
            if received.len != pending.size || received.sha256 != pending.sha256 {
                return Err(stream_error(
                    "digest_mismatch",
                    "the part is already here with other content",
                ));
            }
            // A manifest kept before the record learned of it.
            if pending.part == MANIFEST_PART && record.manifest_digest.is_none() {
                self.accept_manifest(&pending, record, root).await?;
            }
            return Ok(HandoverOpenResult {
                stream_id: None,
                received: received.len,
                sha256: Some(received.sha256.clone()),
                complete: true,
            });
        }
        self.mint_stream(pending, received, params.restart)
    }

    /// Gives `pending` a stream id that resumes after what `received` names,
    /// unless `restart` asks for the whole part again.
    pub(super) fn mint_stream(
        &self,
        pending: PendingStream,
        received: Option<Received>,
        restart: bool,
    ) -> Result<HandoverOpenResult, ProtocolError> {
        let resumable = received
            .filter(|received| !restart && received.len > 0 && received.len <= pending.size);
        let pending = PendingStream {
            offset: resumable.as_ref().map_or(0, |received| received.len),
            prefix_sha256: resumable.map(|received| received.sha256),
            ..pending
        };
        let result = HandoverOpenResult {
            stream_id: Some(random_stream_id()?),
            received: pending.offset,
            sha256: pending.prefix_sha256.clone(),
            complete: false,
        };
        let mut minted = self.move_streams_pending();
        let now = Instant::now();
        minted.retain(|_, stream| stream.expires_at > now);
        if minted.len() >= MAX_PENDING_STREAMS {
            return Err(stream_error(
                "move_streams_busy",
                "too many streams wait to be used",
            ));
        }
        if let Some(stream_id) = result.stream_id.clone() {
            minted.insert(stream_id, pending);
        }
        drop(minted);
        Ok(result)
    }

    /// Held while a manifest is checked against the staging limits and kept.
    pub(super) fn move_admission(&self) -> Arc<Mutex<()>> {
        Arc::clone(&self.inner.move_streams.admission)
    }

    fn move_streams_pending(&self) -> std::sync::MutexGuard<'_, HashMap<String, PendingStream>> {
        self.inner
            .move_streams
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The record of the incoming move, written when the move is new. The
    /// caller holds the lifecycle lock.
    async fn incoming_record(
        &self,
        params: &HandoverOpenParams,
        source: &HostRef,
        epoch_from: u64,
    ) -> Result<MoveRecord, ProtocolError> {
        let known = self.find_move(&params.move_id).await?;
        if let Some(known) = &known {
            if known.role != MoveRole::Target
                || known.session_id != params.session_id.0
                || known.epoch_to != params.epoch_to
                || !same_host(&known.peer, source)
            {
                return Err(ProtocolError::move_peer_not_allowed("another_move"));
            }
            if known.outcome.is_some() {
                return Err(move_revoked());
            }
        }
        if let Some((code, detail)) = self
            .incoming_blockers(&params.session_id, &params.move_id, params.epoch_to)
            .await?
            .first()
        {
            return Err(stream_error("move_blocked", format!("{code}: {detail}")));
        }
        if let Some(known) = known {
            return Ok(known);
        }
        let now = timestamp_now();
        let record = MoveRecord {
            schema_version: crate::store::STORE_SCHEMA_VERSION,
            move_id: params.move_id.clone(),
            session_id: params.session_id.0.clone(),
            role: MoveRole::Target,
            epoch_from,
            epoch_to: params.epoch_to,
            peer: source.clone(),
            step: MoveStep::Staging,
            manifest_digest: None,
            reason: None,
            requested_by: match params.requested_by {
                MoveRequestedBy::Owner => MoveRequester::Owner,
                MoveRequestedBy::Session => MoveRequester::Session,
                MoveRequestedBy::Lid => MoveRequester::Lid,
            },
            outcome: None,
            restart_on_rollback: false,
            interrupted: false,
            request: None,
            sent: None,
            notice_epoch: None,
            notice_owner: None,
            created_at: now.clone(),
            updated_at: now,
            peer_acknowledged: false,
            archived: false,
            post_create: None,
            forgotten: false,
            peer_newer_work: false,
            checkpoint_id: None,
        };
        self.write_incoming(record.clone()).await?;
        Ok(record)
    }

    /// Writes the record of an incoming move durably.
    pub(super) async fn write_incoming(&self, record: MoveRecord) -> Result<(), ProtocolError> {
        let _persist = self.inner.persist_lock.lock().await;
        let written = self
            .with_store(move |store| store.record_move(&record))
            .await?;
        match written {
            StoreMutation::Synced(true) => Ok(()),
            StoreMutation::Synced(false) => Err(move_revoked()),
            StoreMutation::CommittedDurabilityUncertain { .. } => Err(stream_error(
                "move_record_not_durable",
                "the move could not be written durably; try again",
            )),
        }
    }

    /// What of the part is here. Any part but the manifest is refused unless
    /// the manifest of digest `admitted`, which this host accepted, names it.
    pub(super) async fn received_part(
        &self,
        pending: &PendingStream,
        admitted: Option<String>,
        root: PathBuf,
    ) -> Result<Option<Received>, ProtocolError> {
        let staging = self.staging(&root).map_err(|error| content_error(&error))?;
        let pending = pending.clone();
        blocking(move || {
            let area = staging.area(&pending.move_id)?;
            if pending.part != MANIFEST_PART {
                let named = match &admitted {
                    Some(digest) => {
                        stored_manifest(&area, digest)?.part(&pending.part)
                            == Some((pending.size, pending.sha256.as_str()))
                    }
                    None => false,
                };
                if !named {
                    return Err(ContentError::refused(
                        "part_not_in_manifest",
                        "the manifest does not name this part",
                    ));
                }
            }
            area.received(&pending.part)
        })
        .await
    }

    /// The stream `stream_id` stands for. It is used up by this call.
    ///
    /// # Errors
    ///
    /// Returns `move_stream_not_found` or `move_stream_expired`.
    pub(crate) fn take_move_stream(&self, stream_id: &str) -> Result<PendingStream, ProtocolError> {
        let pending = self
            .move_streams_pending()
            .remove(stream_id)
            .ok_or_else(|| stream_error("move_stream_not_found", "the stream id is not known"))?;
        if Instant::now() > pending.expires_at {
            return Err(stream_error(
                "move_stream_expired",
                "the stream id has expired",
            ));
        }
        Ok(pending)
    }

    /// Stops the stream writing the move and waits until its writer is gone,
    /// then holds the writer's place.
    pub(crate) async fn claim_writer(
        &self,
        move_id: &str,
    ) -> (CancellationToken, OwnedMutexGuard<()>) {
        let cancel = CancellationToken::new();
        let writer = {
            let mut slots = self
                .inner
                .move_streams
                .slots
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let slot = slots.entry(move_id.to_owned()).or_default();
            slot.cancel.cancel();
            slot.cancel = cancel.clone();
            Arc::clone(&slot.writer)
        };
        let guard = writer.lock_owned().await;
        (cancel, guard)
    }

    /// Opens the writer of a redeemed stream, after the one before it is gone.
    ///
    /// # Errors
    ///
    /// Returns `move_revoked` or the staging error.
    pub(crate) async fn begin_move_stream(
        &self,
        pending: PendingStream,
        root: PathBuf,
    ) -> Result<OpenStream, ProtocolError> {
        let (cancel, slot) = self.claim_writer(&pending.move_id).await;
        let root = if pending.prepared {
            self.ensure_open_preparation(&pending).await?;
            self.prepared_root()?
        } else {
            self.ensure_open_incoming(&pending).await?;
            root
        };
        let staging = self.staging(&root).map_err(|error| content_error(&error))?;
        let opening = pending.clone();
        let writer = blocking(move || {
            staging.area(&opening.move_id)?.writer(
                &opening.part,
                opening.size,
                &opening.sha256,
                opening.offset,
                opening.prefix_sha256.as_deref(),
            )
        })
        .await?;
        Ok(OpenStream {
            offset: pending.offset,
            remaining: pending.size - pending.offset,
            pending,
            writer,
            cancel,
            slot,
        })
    }

    async fn ensure_open_incoming(
        &self,
        pending: &PendingStream,
    ) -> Result<MoveRecord, ProtocolError> {
        self.find_move(&pending.move_id)
            .await?
            .filter(|record| record.outcome.is_none())
            .ok_or_else(move_revoked)
    }

    /// Records a part whose bytes are complete and verified. A move settled
    /// while the bytes arrived loses what was staged.
    ///
    /// # Errors
    ///
    /// Returns `move_revoked`, the refusal of the manifest, or the store error.
    pub(crate) async fn finish_move_part(
        &self,
        pending: &PendingStream,
        root: PathBuf,
    ) -> Result<(), ProtocolError> {
        let _guard = self.lock_lifecycle(&pending.session_id).await;
        if pending.prepared {
            // Its other parts are checked when the preparation completes.
            return if pending.part == MANIFEST_PART {
                self.accept_prepared_manifest(pending).await
            } else {
                self.ensure_open_preparation(pending).await
            };
        }
        let record = self.find_move(&pending.move_id).await?;
        let record = match record {
            Some(record) if record.outcome.is_none() => record,
            settled => {
                // The bytes of a stream that outlived its move are dropped.
                if let Some(record) = settled {
                    self.discard_locked(&record, &root).await?;
                }
                return Err(move_revoked());
            }
        };
        if pending.part == MANIFEST_PART {
            self.accept_manifest(pending, record, root).await?;
        }
        Ok(())
    }

    /// Keeps a received manifest the limits allow, and records its digest; any
    /// other is removed. The caller holds the lifecycle lock.
    async fn accept_manifest(
        &self,
        pending: &PendingStream,
        mut record: MoveRecord,
        root: PathBuf,
    ) -> Result<(), ProtocolError> {
        let staging = self.staging(&root).map_err(|error| content_error(&error))?;
        let admission = Arc::clone(&self.inner.move_streams.admission);
        let checked = pending.clone();
        let epoch_from = record.epoch_from;
        let max_part_bytes = self.inner.config.move_limits.max_part_bytes;
        blocking(move || {
            // The claim of one manifest is on disk before the next is checked.
            let _admission = admission.lock().unwrap_or_else(PoisonError::into_inner);
            let area = staging.area(&checked.move_id)?;
            let admitted = admit_manifest(&staging, &area, &checked, epoch_from, max_part_bytes);
            // A failure to read or measure says nothing about the manifest.
            if matches!(admitted, Err(ContentError::Refused { .. })) {
                std::fs::remove_file(area.path().join(MANIFEST_PART))
                    .map_err(ContentError::io("remove a refused manifest"))?;
            }
            admitted
        })
        .await?;
        record.manifest_digest = Some(pending.sha256.clone());
        record.updated_at = timestamp_now();
        self.write_incoming(record).await
    }

    /// Drops the place of a settled move's writer: a later stream of the move
    /// is refused by its outcome.
    pub(super) fn forget_writer(&self, move_id: &str) {
        self.inner
            .move_streams
            .slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(move_id);
    }
}
