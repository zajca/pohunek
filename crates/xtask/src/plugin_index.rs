//! Plugin index commands: the owner ceremony (`catalog keygen`,
//! `index endorse`, `index revoke`, `index channel`) and the index tooling
//! (`index build`, `message`, `attach`, `verify`, `throwaway`).
//!
//! The commands run on the owner's machine in the key ceremony. A seed is read
//! only from a key file under the rules of [`crate::catalog_key`] and is never
//! printed, logged or taken from an argument. Every document is verified with
//! the rules the daemon's index verifier applies before it is written, and is
//! written to a path that must not exist yet, so a refused input leaves no
//! file and a finished document is never overwritten. The index tooling never
//! reads a key file: signing happens outside the process.

// Rust guideline compliant 2026-11-06

mod admit;
mod build;
mod sign;
mod throwaway;

pub(crate) use admit::{check_entry, CheckArgs, CheckStage};
pub(crate) use build::{build, print_source, BuildArgs};
pub(crate) use sign::{
    attach, message, verify_material, verify_whole, AttachArgs, VerifyIndexArgs, VerifyMaterialArgs,
};
pub(crate) use throwaway::{write as throwaway, ThrowawayArgs};

use build::MAX_KEY_RECORD_FILE_BYTES;

use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};

use ed25519_dalek::{Signature, Signer as _, SigningKey, VerifyingKey};
use nix::fcntl::OFlag;
use package::{
    index_key_record_signing_message, parse_anchor, revocation_signing_message, CatalogSignature,
    IndexChannel, IndexKeyRecord, IndexScope, KeyId, RevocationBody, SignedRevocations,
    INDEX_SCHEMA_VERSION, MAX_ANCHOR_BYTES, MAX_INDEX_KEY_WINDOW_SECONDS,
    MAX_INDEX_LIFETIME_SECONDS, MAX_REVOKED_KEYS,
};
use zeroize::Zeroizing;

use crate::catalog::{hex, io_error, read_input};
use crate::catalog_key::{read_signing_key, write_new_key_file};
use crate::XtaskError;

/// Mode of every public document the ceremony writes: readable by all.
const DOCUMENT_MODE: u32 = 0o644;

/// Bytes of operating-system randomness an Ed25519 seed takes.
const SEED_BYTES: usize = 32;

/// Largest accepted `--previous` revocation document.
///
/// A document with [`MAX_REVOKED_KEYS`] ids of 64 characters each is below
/// 8 KiB when indented; 16 KiB leaves room for formatting without admitting an
/// arbitrary file.
const MAX_REVOCATIONS_FILE_BYTES: u64 = 16 * 1024;

/// The sequence of the first revocation document of a chain.
const FIRST_REVOCATION_SEQUENCE: u64 = 1;

/// Parses a 64-character lowercase hex key id given on the command line.
fn parse_key_id(text: &str, what: &str) -> Result<KeyId, XtaskError> {
    KeyId::parse(text)
        .map_err(|_cause| XtaskError::Usage(format!("{what} is not 64 lowercase hex characters")))
}

/// Parses `--scope`: the tier a key record or an index document belongs to.
///
/// An unknown name is refused with the name it gave, so a typo never selects a
/// tier silently.
pub(crate) fn parse_scope(text: &str) -> Result<IndexScope, XtaskError> {
    IndexScope::parse(text).ok_or_else(|| {
        XtaskError::Usage(format!(
            "--scope must be `{}` or `{}`, not `{text}`",
            IndexScope::Official.as_str(),
            IndexScope::Verified.as_str()
        ))
    })
}

/// Writes `bytes` to the new file `path` with mode 0644, without following a
/// final symbolic link.
///
/// The create is exclusive, so an existing path is refused and never changed.
/// A failure after the file was created removes it again.
pub(crate) fn write_new_document(path: &Path, bytes: &[u8]) -> Result<(), XtaskError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(DOCUMENT_MODE)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC).bits())
        .open(path)
        .map_err(io_error(path))?;
    // The create mode is masked by the umask; the document is public, so the
    // mode is set explicitly.
    let written = file
        .set_permissions(std::fs::Permissions::from_mode(DOCUMENT_MODE))
        .and_then(|()| file.write_all(bytes))
        .and_then(|()| file.sync_all());
    if let Err(source) = written {
        // The file is ours: it did not exist before the exclusive create.
        let _ = std::fs::remove_file(path);
        return Err(XtaskError::Io {
            path: path.to_path_buf(),
            source,
        });
    }
    Ok(())
}

/// The document bytes: indented JSON with one trailing newline.
pub(crate) fn document_bytes<T: serde::Serialize>(value: &T) -> Result<Vec<u8>, XtaskError> {
    let mut bytes = serde_json::to_vec_pretty(value).map_err(XtaskError::Json)?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// What `catalog keygen` reports: the new key's id and public key.
pub(crate) struct NewKey {
    pub(crate) key_id: KeyId,
    pub(crate) public_key: String,
}

/// Creates a new Ed25519 key file at `output` and returns its public half.
///
/// The seed comes from operating-system randomness, lives in a zeroizing
/// buffer and leaves the process only through the 0600 key file.
pub(crate) fn keygen(output: &Path) -> Result<NewKey, XtaskError> {
    let mut seed = Zeroizing::new([0_u8; SEED_BYTES]);
    getrandom::getrandom(&mut *seed).map_err(|error| {
        XtaskError::Usage(format!(
            "operating-system randomness is unavailable: {error}"
        ))
    })?;
    write_new_key_file(output, &seed)?;
    let public = SigningKey::from_bytes(&seed).verifying_key();
    Ok(NewKey {
        key_id: KeyId::derive(&public),
        public_key: hex(&public.to_bytes()),
    })
}

/// The inputs of `index endorse`.
pub(crate) struct EndorseArgs {
    pub(crate) endorser_key_file: PathBuf,
    pub(crate) key_file: PathBuf,
    pub(crate) scope: String,
    pub(crate) other_tier_record: Option<PathBuf>,
    pub(crate) not_before: u64,
    pub(crate) not_after: u64,
    pub(crate) output: PathBuf,
}

/// What `index endorse` reports: the record's key id and its endorser.
pub(crate) struct Endorsed {
    pub(crate) key_id: KeyId,
    pub(crate) endorsed_by: KeyId,
}

/// Refuses an endorsement window the index verifier or the ceremony forbids.
///
/// A key must outlive at least one index document
/// ([`MAX_INDEX_LIFETIME_SECONDS`]), must not be valid for longer than
/// [`MAX_INDEX_KEY_WINDOW_SECONDS`] and must not have expired already.
fn check_window(not_before: u64, not_after: u64, now: u64) -> Result<(), XtaskError> {
    let refuse = |reason: &str| Err(XtaskError::Usage(format!("the key window {reason}")));
    if not_after <= not_before {
        return refuse("is empty: --not-after must be greater than --not-before");
    }
    let window = not_after - not_before;
    if window < MAX_INDEX_LIFETIME_SECONDS {
        return refuse(&format!(
            "is shorter than one index lifetime ({MAX_INDEX_LIFETIME_SECONDS} seconds)"
        ));
    }
    if window > MAX_INDEX_KEY_WINDOW_SECONDS {
        return refuse(&format!(
            "is longer than {MAX_INDEX_KEY_WINDOW_SECONDS} seconds (366 days)"
        ));
    }
    if not_after <= now {
        return refuse("has already ended: --not-after is not in the future");
    }
    Ok(())
}

/// Checks `record` with the rules the index verifier applies to a key record of
/// the tier `scope`, endorsed by `endorser`.
fn verify_record(
    record: &IndexKeyRecord,
    endorser: &VerifyingKey,
    scope: IndexScope,
) -> Result<(), XtaskError> {
    let refuse = |reason: &str| {
        Err(XtaskError::Usage(format!(
            "the endorsement record is invalid: {reason}"
        )))
    };
    let public = hex_array::<32>(&record.public_key)
        .ok_or_else(|| XtaskError::Usage("the endorsed public key is malformed".into()))?;
    let key = VerifyingKey::from_bytes(&public)
        .map_err(|_cause| XtaskError::Usage("the endorsed public key is malformed".into()))?;
    if key.is_weak() {
        return refuse("the endorsed key is weak");
    }
    if KeyId::derive(&key) != record.key_id {
        return refuse("the key id does not match the public key");
    }
    if record.key_id == KeyId::derive(endorser) {
        return refuse("a root cannot endorse itself as an index key");
    }
    if record.not_after <= record.not_before {
        return refuse("the window is empty");
    }
    if record.not_after - record.not_before > MAX_INDEX_KEY_WINDOW_SECONDS {
        return refuse("the window is longer than 366 days");
    }
    if record.scope != scope.as_str() {
        return refuse(&format!("the scope is `{}`, not `{scope}`", record.scope));
    }
    if record.endorsed_by != KeyId::derive(endorser) {
        return refuse("the endorser id does not match the endorser key");
    }
    let signature = hex_array::<64>(&record.signature)
        .map(|raw| Signature::from_bytes(&raw))
        .ok_or_else(|| XtaskError::Usage("the endorsement signature is malformed".into()))?;
    endorser
        .verify_strict(&index_key_record_signing_message(record), &signature)
        .map_err(|_cause| XtaskError::Usage("the endorsement signature does not verify".into()))
}

/// Decodes exactly `N` bytes from lowercase hex.
fn hex_array<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != N * 2 {
        return None;
    }
    let nibble = |digit: u8| match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        _ => None,
    };
    let mut out = [0_u8; N];
    let (pairs, _remainder) = text.as_bytes().as_chunks::<2>();
    for (slot, [high, low]) in out.iter_mut().zip(pairs) {
        *slot = (nibble(*high)? << 4) | nibble(*low)?;
    }
    Some(out)
}

/// The tier `scope` does not name.
fn other_tier(scope: IndexScope) -> IndexScope {
    match scope {
        IndexScope::Official => IndexScope::Verified,
        IndexScope::Verified => IndexScope::Official,
    }
}

/// The file name the index repository publishes the record of `scope` under.
///
/// The two records are published side by side as `official.record.json` and
/// `verified.record.json`, so the name says which tier a record in that
/// directory belongs to. [`published_record_beside`] derives the other tier's
/// record from exactly this name, and [`refuse_unpublished_output`] requires
/// every record the ceremony writes to carry it.
fn record_file_name(scope: IndexScope) -> String {
    format!("{}.record.json", scope.as_str())
}

/// The path of the other tier's record beside the record `output` writes.
///
/// The index repository publishes both records in one directory, as
/// `keys/official.record.json` and `keys/verified.record.json`, so the record
/// being written names where the other tier's record is: an `--output` of
/// `keys/verified.record.json` implies `keys/official.record.json`. A bare file
/// name derives its sibling from the working directory, the same way the write
/// resolves it.
fn published_record_beside(output: &Path, scope: IndexScope) -> PathBuf {
    output
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(record_file_name(scope))
}

/// `path` with its `.` components dropped and its `..` components folded,
/// without touching the filesystem.
///
/// Two spellings of one path compare equal here, which is what
/// [`refuse_unpublished_output`] needs: it asks whether two names denote one
/// file, and a path that does not exist yet cannot be canonicalized.
fn folded_path(path: &Path) -> PathBuf {
    let mut folded = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !folded.pop() {
                    folded.push(Component::ParentDir);
                }
            }
            other => folded.push(other),
        }
    }
    folded
}

/// Refuses an `--output` that is not the published record of `scope`.
///
/// The one-key-one-tier check reads the record [`published_record_beside`]
/// derives, so the file name of `--output` is part of the rule that check
/// relies on: `--scope official` writes `official.record.json` and `--scope
/// verified` writes `verified.record.json`, the two names the index repository
/// publishes. A record written under the other tier's name would be read as
/// that tier's record by the next endorsement of it, and a record under any
/// third name would be invisible to the check in both directions, so the name
/// is refused before a key file is read or a file is created.
///
/// The derived sibling must also be a different file from the record being
/// written. The name rule already makes it one, because a tier's name is not
/// the other tier's; the refusal states the invariant, so the check can never
/// read the file it is about to write if that rule is ever loosened.
fn refuse_unpublished_output(output: &Path, scope: IndexScope) -> Result<(), XtaskError> {
    let expected = record_file_name(scope);
    let name = output.file_name().and_then(std::ffi::OsStr::to_str);
    if name != Some(expected.as_str()) {
        return Err(XtaskError::Usage(format!(
            "--output `{}` must be named `{expected}`: the index repository publishes the `{}` \
             record under that name, and the `{}` record beside it is the one the one-key-one-tier \
             check reads",
            output.display(),
            scope.as_str(),
            other_tier(scope).as_str()
        )));
    }
    let published = published_record_beside(output, other_tier(scope));
    if folded_path(&published) == folded_path(output) {
        return Err(XtaskError::Usage(format!(
            "--output `{}` derives the `{}` record the one-key-one-tier check reads as itself, so \
             the check would read the record it is about to write",
            output.display(),
            other_tier(scope).as_str()
        )));
    }
    Ok(())
}

/// Refuses a key id whose other-tier record is already endorsed.
///
/// One key signs one tier. A verified key that is also endorsed as `official`
/// would be a second official signer, so the verified signing environment could
/// sign the official documents, which is the shortcut #2467 rules out. Nothing
/// in a document can show this: an official document carries only official
/// records, so the verifier never sees the other endorsement. The ceremony
/// therefore checks the other tier's record here.
///
/// The check needs nothing from the caller. Both records are published side by
/// side in the directory the new record is written to, so the other tier's
/// record is read from [`published_record_beside`] on every endorsement of
/// either scope. `--other-tier-record` only adds a record that is published
/// somewhere else; it never replaces the one beside the output, so an
/// endorsement that omits the flag is checked exactly like one that passes it,
/// and `--scope official` cannot turn a verified key into a second official
/// signer.
///
/// A published record that does not exist is not a bypass. It means that tier
/// has no record in the directory the new one is written to: the state of a
/// fresh index repository before section 2b of the runbook, and of a first
/// endorsement whose other tier has no key yet. There is then no second
/// endorsement to refuse, and the only record that can authorize the other
/// tier's signer is the published one this reads, because
/// [`refuse_unpublished_output`] lets the ceremony write only
/// `<tier>.record.json` and the ceremony writes that file into the index
/// repository's `keys/` directory. The command cannot tell that directory from
/// any other one holding a record of that name: a record written outside the
/// index repository leaves this check reading a file that does not exist, so
/// the ceremony never writes one there, and `--other-tier-record` is how an
/// owner names a record the ceremony cannot derive.
fn refuse_double_endorsement(
    output: &Path,
    other_tier_record: Option<&Path>,
    key_id: &KeyId,
    scope: IndexScope,
) -> Result<(), XtaskError> {
    let other_scope = other_tier(scope);
    // A record the caller names must be readable: a wrong path is an error and
    // never a silently skipped check.
    if let Some(path) = other_tier_record {
        refuse_endorsed_key_id(path, key_id, scope, other_scope)?;
    }
    let published = published_record_beside(output, other_scope);
    if other_tier_record != Some(published.as_path()) && published.exists() {
        refuse_endorsed_key_id(&published, key_id, scope, other_scope)?;
    }
    Ok(())
}

/// Refuses `key_id` when the record at `path` belongs to the tier
/// `other_scope` and already endorses it.
fn refuse_endorsed_key_id(
    path: &Path,
    key_id: &KeyId,
    scope: IndexScope,
    other_scope: IndexScope,
) -> Result<(), XtaskError> {
    let bytes = read_input(path, MAX_KEY_RECORD_FILE_BYTES)?;
    let other: IndexKeyRecord = serde_json::from_slice(&bytes).map_err(|_cause| {
        XtaskError::Usage(format!("`{}` is not an index key record", path.display()))
    })?;
    if IndexScope::parse(&other.scope) == Some(scope) {
        return Err(XtaskError::Usage(format!(
            "`{}` carries the scope `{}`, but it must be the `{}` record",
            path.display(),
            scope.as_str(),
            other_scope.as_str()
        )));
    }
    if other.key_id != *key_id {
        return Ok(());
    }
    Err(XtaskError::Usage(format!(
        "key id {key_id} is already endorsed under `{}` by `{}`, so it cannot be endorsed as \
         `{}`: one key signs one tier",
        other_scope.as_str(),
        path.display(),
        scope.as_str()
    )))
}

/// Endorses the key in `args.key_file` as an index key of `args.scope`.
///
/// The record carries the tier `--scope` names, and the record is verified as
/// that tier before it is written, so a record the daemon would refuse under
/// the same scope never reaches a file. A key id the other tier already
/// endorses is refused ([`refuse_double_endorsement`]), wherever the caller's
/// flags point. Every refusal and the verification of the signed record happen
/// before the output file is created.
pub(crate) fn endorse(args: &EndorseArgs, now: u64) -> Result<Endorsed, XtaskError> {
    let scope = parse_scope(&args.scope)?;
    refuse_unpublished_output(&args.output, scope)?;
    check_window(args.not_before, args.not_after, now)?;
    let endorser = read_signing_key(&args.endorser_key_file)?;
    let index_key = read_signing_key(&args.key_file)?;

    let endorser_public = endorser.verifying_key();
    let index_public = index_key.verifying_key();
    let key_id = KeyId::derive(&index_public);
    refuse_double_endorsement(
        &args.output,
        args.other_tier_record.as_deref(),
        &key_id,
        scope,
    )?;
    let mut record = IndexKeyRecord {
        key_id,
        public_key: hex(&index_public.to_bytes()),
        scope: args.scope.clone(),
        not_before: args.not_before,
        not_after: args.not_after,
        endorsed_by: KeyId::derive(&endorser_public),
        signature: String::new(),
    };
    let signature = endorser.sign(&index_key_record_signing_message(&record));
    record.signature = hex(&signature.to_bytes());
    verify_record(&record, &endorser_public, scope)?;

    write_new_document(&args.output, &document_bytes(&record)?)?;
    Ok(Endorsed {
        key_id: record.key_id,
        endorsed_by: record.endorsed_by,
    })
}

/// The inputs of `index revoke`.
pub(crate) struct RevokeArgs {
    pub(crate) endorser_key_file: PathBuf,
    pub(crate) sequence: u64,
    pub(crate) key_ids: Vec<String>,
    pub(crate) previous: Option<PathBuf>,
    pub(crate) output: PathBuf,
}

/// What `index revoke` reports.
pub(crate) struct Revoked {
    pub(crate) sequence: u64,
    pub(crate) revoked: usize,
}

/// Checks `document` as a revocation list signed by `endorser`.
fn verify_revocations(
    document: &SignedRevocations,
    endorser: &VerifyingKey,
) -> Result<(), XtaskError> {
    let refuse = |reason: &str| {
        Err(XtaskError::Usage(format!(
            "the revocation document is invalid: {reason}"
        )))
    };
    let body = &document.revocations;
    if body.schema_version != INDEX_SCHEMA_VERSION {
        return refuse("unsupported schema version");
    }
    if body.revoked_key_ids.len() > MAX_REVOKED_KEYS {
        return refuse("too many revoked key ids");
    }
    if document.signature.key_id != KeyId::derive(endorser) {
        return refuse("it is not signed by the endorser key");
    }
    let signature = hex_array::<64>(&document.signature.signature)
        .map(|raw| Signature::from_bytes(&raw))
        .ok_or_else(|| XtaskError::Usage("the revocation signature is malformed".into()))?;
    let message = revocation_signing_message(body)
        .map_err(|error| XtaskError::Usage(format!("the revocation list is invalid: {error}")))?;
    endorser
        .verify_strict(&message, &signature)
        .map_err(|_cause| XtaskError::Usage("the revocation signature does not verify".into()))
}

/// Reads and verifies the `--previous` document against the endorser.
fn read_previous(path: &Path, endorser: &VerifyingKey) -> Result<RevocationBody, XtaskError> {
    let bytes = read_input(path, MAX_REVOCATIONS_FILE_BYTES)?;
    let document: SignedRevocations = serde_json::from_slice(&bytes).map_err(|_cause| {
        XtaskError::Usage(format!("`{}` is not a revocation document", path.display()))
    })?;
    verify_revocations(&document, endorser)?;
    Ok(document.revocations)
}

/// Refuses a revocation list that does not extend `previous`: its sequence
/// must rise and it must keep every previously revoked id.
fn check_successor(
    previous: &RevocationBody,
    sequence: u64,
    revoked: &BTreeSet<KeyId>,
) -> Result<(), XtaskError> {
    if sequence <= previous.sequence {
        return Err(XtaskError::Usage(format!(
            "--sequence must be greater than the previous sequence {}",
            previous.sequence
        )));
    }
    if let Some(dropped) = previous
        .revoked_key_ids
        .iter()
        .find(|id| !revoked.contains(*id))
    {
        return Err(XtaskError::Usage(format!(
            "a revocation list never shrinks: key id {dropped} of the previous document is missing"
        )));
    }
    Ok(())
}

/// Writes the next revocation document, signed by the endorser.
///
/// The new list is exactly `args.key_ids`. With `--previous` the sequence must
/// rise and the list must keep every previously revoked id; a first document
/// has sequence 1. A list never shrinks, and the endorser never revokes
/// itself: that is an anchor change in a core release.
pub(crate) fn revoke(args: &RevokeArgs) -> Result<Revoked, XtaskError> {
    let mut revoked = BTreeSet::new();
    for text in &args.key_ids {
        revoked.insert(parse_key_id(text, "--key-id")?);
    }
    if revoked.len() > MAX_REVOKED_KEYS {
        return Err(XtaskError::Usage(format!(
            "more than {MAX_REVOKED_KEYS} revoked key ids"
        )));
    }
    let endorser = read_signing_key(&args.endorser_key_file)?;
    let endorser_public = endorser.verifying_key();
    let endorser_id = KeyId::derive(&endorser_public);
    if revoked.contains(&endorser_id) {
        return Err(XtaskError::Usage(
            "the endorser key cannot revoke itself; revoking it is an anchor change in a core release"
                .into(),
        ));
    }

    match &args.previous {
        None if args.sequence != FIRST_REVOCATION_SEQUENCE => {
            return Err(XtaskError::Usage(format!(
                "without --previous only --sequence {FIRST_REVOCATION_SEQUENCE} is accepted"
            )));
        }
        None => {}
        Some(path) => {
            let previous = read_previous(path, &endorser_public)?;
            check_successor(&previous, args.sequence, &revoked)?;
        }
    }

    let body = RevocationBody {
        schema_version: INDEX_SCHEMA_VERSION,
        sequence: args.sequence,
        revoked_key_ids: revoked.into_iter().collect(),
    };
    let message = revocation_signing_message(&body)
        .map_err(|error| XtaskError::Usage(format!("the revocation list is invalid: {error}")))?;
    let signature = endorser.sign(&message);
    let document = SignedRevocations {
        revocations: body,
        signature: CatalogSignature {
            key_id: endorser_id,
            signature: hex(&signature.to_bytes()),
        },
    };
    verify_revocations(&document, &endorser_public)?;

    write_new_document(&args.output, &document_bytes(&document)?)?;
    Ok(Revoked {
        sequence: document.revocations.sequence,
        revoked: document.revocations.revoked_key_ids.len(),
    })
}

/// The inputs of `index channel`.
pub(crate) struct ChannelArgs {
    pub(crate) anchor: PathBuf,
    pub(crate) endorser_key_id: String,
    pub(crate) output: PathBuf,
}

/// Writes the channel document naming `args.endorser_key_id`, which must be a
/// root of the anchor.
pub(crate) fn channel(args: &ChannelArgs) -> Result<(), XtaskError> {
    let endorser_id = parse_key_id(&args.endorser_key_id, "--endorser-key-id")?;
    let anchor_bytes = read_input(
        &args.anchor,
        u64::try_from(MAX_ANCHOR_BYTES).unwrap_or(u64::MAX),
    )?;
    let anchor = parse_anchor(&anchor_bytes).map_err(XtaskError::Anchor)?;
    if anchor.revoked_key_ids().contains(&endorser_id) {
        return Err(XtaskError::Usage(
            "the endorser key is revoked by the trust anchor; no index could verify under it"
                .into(),
        ));
    }
    let channel = IndexChannel::new(endorser_id);
    channel
        .endorser(&anchor)
        .map_err(|error| XtaskError::Usage(error.to_string()))?;
    let bytes = channel
        .to_bytes()
        .map_err(|error| XtaskError::Usage(error.to_string()))?;
    write_new_document(&args.output, &bytes)
}
