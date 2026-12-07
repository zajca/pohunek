//! `plugin sync-lock` and `plugin lock-check`: the official plugin snapshot.
//!
//! `sync-lock` reads the published signed official index, verifies it with the
//! daemon's verifier against the committed trust anchor and channel file, and
//! rewrites `packaging/official-plugins.lock.json` (schema 1) from it. Each
//! entry records the source of one official runtime package: the repository,
//! its numeric id, the release tag, the package and runtime id, the version,
//! the archive digest, the platforms and the index sequence it was taken from.
//!
//! The signed entry carries no source metadata (the index repository's
//! `[source]` table is admission-only and never enters the document), so the
//! source of an entry is read from the entries tree of the same index
//! release: `index-<sequence>`, the tag the index repository publishes with
//! the signed document. Every source field is cross-checked against the
//! signed entry, and the release URL the signed entry names must be the
//! release-asset URL of that repository at that tag, so the lock can never
//! record a repository or tag the signed index does not point at.
//!
//! Both commands read `packaging/official-plugins.exclusions.json`, the
//! reviewed file that names the packages a release leaves out or pins. An
//! unknown package id, a malformed entry or a file that is missing is refused
//! by name; the applied exceptions are recorded in the lock, so an empty lock
//! is distinguishable from a truncated one. A pin resolves only to a version
//! the current index still authorizes with the digest the previous lock
//! records; anything else is refused by name.
//!
//! `lock-check` compares the committed lock with the live index: a locked
//! archive the index no longer authorizes (its version dropped, or another
//! digest admitted under it) fails, and a lock the index outgrew only warns,
//! so a nightly run reports the drift and a release refuses a revoked digest.
//! A deliberate pin is exempt from the drift warning alone, because holding a
//! version is the reason it exists; its revocation check stays. An index
//! runtime package the lock neither lists nor excludes also fails when the
//! lock is empty, so a truncated snapshot cannot pass as a reviewed
//! all-package exclusion. Neither command reads a key file or a credential.

// Rust guideline compliant 2026-11-16

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use package::{
    parse_anchor, parse_index_channel, verify_index, IndexEntry, IndexEntryKind, IndexScope,
    IndexVerifierState, KeyId, PackageDigest, RootKey, MAX_ANCHOR_BYTES, MAX_INDEX_BYTES,
    MAX_INDEX_CHANNEL_BYTES, MAX_PLATFORM_BYTES,
};
use plugin_kit::entry::EntryFile;
use semver::Version;
use serde::{Deserialize, Serialize};

use super::features_check::{fetch, FetchFailure};
use super::OFFICIAL_INDEX_URL;
use crate::catalog::{io_error, read_input};
use crate::plugin_index::document_bytes;
use crate::XtaskError;

/// Schema version of the lock document.
pub(crate) const LOCK_SCHEMA_VERSION: u64 = 1;

/// Repository the official index publishes from.
const INDEX_REPOSITORY: &str = "https://raw.githubusercontent.com/pohunekd/pohunek-plugin-index";

/// Directory of the index repository's entries tree that holds the official
/// entries.
const OFFICIAL_DIR: &str = "official";

/// Extension of an entry file of the entries tree.
const ENTRY_EXTENSION: &str = "toml";

/// Prefix of the release tag the index repository publishes a sequence under.
const INDEX_TAG_PREFIX: &str = "index-";

/// Tested prefix of a release-asset URL: `<host>/<owner>/<name>/releases/download/<tag>/<asset>`.
const RELEASE_URL_PREFIX: &str = "https://github.com/";

/// Path of a release asset inside a release URL.
const RELEASE_URL_PATH: &str = "/releases/download/";

/// Largest accepted lock document: one short line per entry, well under the
/// index limit.
const MAX_LOCK_BYTES: u64 = 256 * 1024;

/// Largest accepted entry file of the entries tree.
const MAX_ENTRY_BYTES: u64 = 16 * 1024;

/// Mode of the written lock file: readable by all.
const LOCK_FILE_MODE: u32 = 0o644;

/// Checkout-relative trust anchor the official index must verify against.
const COMMITTED_ANCHOR: &str = "packaging/runtime-catalog-anchor.json";

/// Checkout-relative plugin index channel file naming the endorser root.
const COMMITTED_CHANNEL: &str = "packaging/plugin-index-channel.json";

/// Checkout-relative official plugin snapshot the release bundles from.
pub(crate) const COMMITTED_LOCK: &str = "packaging/official-plugins.lock.json";

/// Checkout-relative, reviewed exclusions and pins the snapshot must honour.
const COMMITTED_EXCLUSIONS: &str = "packaging/official-plugins.exclusions.json";

/// Schema version of the exclusion document.
const EXCLUSIONS_SCHEMA_VERSION: u64 = 1;

/// Largest accepted exclusion document: one short entry per exception.
const MAX_EXCLUSIONS_BYTES: u64 = 64 * 1024;

/// Largest accepted reason: enough for a review sentence, still bounded.
const MAX_REASON_BYTES: usize = 1024;

/// One locked official runtime package.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LockEntry {
    /// `owner/name` of the repository the package was released from.
    pub(crate) repo: String,
    /// GitHub repository id, never 0.
    pub(crate) repo_id: u64,
    /// Release tag the package was published under.
    pub(crate) tag: String,
    /// Package id the entry authorizes.
    pub(crate) package_id: String,
    /// Runtime id the package provides.
    pub(crate) runtime_id: String,
    /// Package version.
    pub(crate) version: String,
    /// Digest of the package archive bytes, `sha256:<64 hex>`.
    pub(crate) sha256: String,
    /// Platforms the package supports, ascending.
    pub(crate) platforms: Vec<String>,
    /// Sequence of the official index the entry was taken from.
    pub(crate) index_sequence: u64,
}

/// What a release does with one official package.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ExclusionAction {
    /// Leave the package out of the snapshot entirely.
    Exclude,
    /// Hold the package at one exact version the current index still lists.
    Pin,
}

/// One reviewed exception: a package a release must leave out or pin.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Exclusion {
    pub(crate) action: ExclusionAction,
    pub(crate) package_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) version: Option<String>,
    pub(crate) reason: String,
}

/// The exclusion document.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ExclusionFile {
    schema_version: u64,
    entries: Vec<Exclusion>,
}

/// The lock document.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LockFile {
    pub(crate) schema_version: u64,
    /// The reviewed exceptions applied to `entries`, kept here so an empty
    /// lock cannot be mistaken for a truncated one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) exclusions: Vec<Exclusion>,
    pub(crate) entries: Vec<LockEntry>,
}

/// The inputs of `plugin sync-lock`.
pub(crate) struct SyncLockArgs {
    /// Published signed index: an https URL, a `file://` URL or a local path.
    pub(crate) index: Option<String>,
    /// Entries tree of the index release: a directory holding `official/`, or
    /// the base URL of the index repository. The verified `index-<sequence>`
    /// tag is appended to a URL.
    pub(crate) tree: Option<String>,
    pub(crate) anchor: Option<PathBuf>,
    pub(crate) channel: Option<PathBuf>,
    pub(crate) output: Option<PathBuf>,
}

/// The inputs of `plugin lock-check`.
pub(crate) struct LockCheckArgs {
    pub(crate) index: Option<String>,
    pub(crate) anchor: Option<PathBuf>,
    pub(crate) channel: Option<PathBuf>,
    pub(crate) lock: Option<PathBuf>,
}

/// What `plugin sync-lock` reports.
pub(crate) struct Synced {
    pub(crate) entries: usize,
    pub(crate) sequence: u64,
    pub(crate) changed: bool,
}

/// What `plugin lock-check` reports.
pub(crate) struct Checked {
    pub(crate) entries: usize,
    pub(crate) sequence: u64,
    /// Drift lines: the index admits something the lock does not carry.
    pub(crate) behind: Vec<String>,
}

/// Whether a source string names a URL instead of a local path.
fn is_url(source: &str) -> bool {
    source.contains("://")
}

/// The trust the index must verify under: the endorser root the channel names
/// among the anchor's roots, and the anchor's revoked key ids.
struct Trust {
    endorser: RootKey,
    base_revoked: BTreeSet<KeyId>,
}

/// The anchor and channel paths a run verifies under: the named files, or the
/// committed ones below the checkout `root`.
fn trust_paths(root: &Path, anchor: Option<&Path>, channel: Option<&Path>) -> (PathBuf, PathBuf) {
    (
        anchor.map_or_else(|| root.join(COMMITTED_ANCHOR), Path::to_path_buf),
        channel.map_or_else(|| root.join(COMMITTED_CHANNEL), Path::to_path_buf),
    )
}

fn load_trust(anchor: &Path, channel: &Path) -> Result<Trust, XtaskError> {
    let anchor_bytes = read_input(anchor, u64::try_from(MAX_ANCHOR_BYTES).unwrap_or(u64::MAX))?;
    let anchor = parse_anchor(&anchor_bytes).map_err(XtaskError::Anchor)?;
    let channel_bytes = read_input(
        channel,
        u64::try_from(MAX_INDEX_CHANNEL_BYTES).unwrap_or(u64::MAX),
    )?;
    let channel = parse_index_channel(&channel_bytes)
        .map_err(|error| XtaskError::Usage(format!("plugin index channel file: {error}")))?;
    let endorser = channel
        .endorser(&anchor)
        .map_err(|error| XtaskError::Usage(format!("plugin index channel file: {error}")))?;
    Ok(Trust {
        endorser,
        base_revoked: anchor.revoked_key_ids().iter().cloned().collect(),
    })
}

/// Fetches `source` (an https URL, a `file://` URL or a local path) bounded.
///
/// A lost or refused transfer is an error here, never a warning: the lock is
/// built from the document and a silently skipped read would write a lock that
/// records less than the index says. `file://` and plain paths are accepted
/// only when the caller named a local source.
fn read_source(source: &str, max_bytes: u64, local_files: bool) -> Result<Vec<u8>, XtaskError> {
    if is_url(source) {
        return fetch(source, max_bytes, local_files).map_err(|failure| match failure {
            FetchFailure::Warn(detail) | FetchFailure::Fail(detail) => {
                XtaskError::Admission(detail)
            }
        });
    }
    read_input(Path::new(source), max_bytes)
}

/// Whether a named source is local, so entry archives and tree files may be
/// read from `file://` paths.
fn local_source(source: Option<&String>) -> bool {
    source.is_some_and(|source| !source.starts_with("https://"))
}

/// The verified index and its sequence.
struct IndexSnapshot {
    sequence: u64,
    entries: Vec<IndexEntry>,
}

/// Reads and verifies the signed index at `source`.
fn read_index(
    source: &str,
    trust: &Trust,
    local_files: bool,
    now: u64,
) -> Result<IndexSnapshot, XtaskError> {
    let bytes = read_source(
        source,
        u64::try_from(MAX_INDEX_BYTES).unwrap_or(u64::MAX),
        local_files,
    )?;
    let verified = verify_index(
        &bytes,
        &trust.endorser,
        IndexScope::Official,
        &trust.base_revoked,
        &IndexVerifierState::default(),
        now,
    )
    .map_err(XtaskError::Index)?;
    Ok(IndexSnapshot {
        sequence: verified.sequence(),
        entries: verified.entries().to_vec(),
    })
}

/// The entry-file path of `entry` below the entries tree the caller named.
///
/// A local `tree` is the tree root; a URL `tree` is the index repository base,
/// so the verified `index-<sequence>` tag is appended and the file is the raw
/// file of that tag.
fn entry_source(tree: &str, sequence: u64, package_id: &str, version: &str) -> String {
    let relative = format!("{OFFICIAL_DIR}/{package_id}/{version}.{ENTRY_EXTENSION}");
    if is_url(tree) {
        format!("{tree}/{INDEX_TAG_PREFIX}{sequence}/{relative}")
    } else {
        Path::new(tree).join(relative).display().to_string()
    }
}

/// Reads the entries-tree file of one index entry and checks it against the
/// signed entry.
fn tree_entry(
    tree: &str,
    sequence: u64,
    entry: &IndexEntry,
    local_files: bool,
) -> Result<EntryFile, XtaskError> {
    let source = entry_source(
        tree,
        sequence,
        entry.package_id.as_str(),
        entry.version.as_str(),
    );
    let bytes = read_source(&source, MAX_ENTRY_BYTES, local_files)?;
    let parsed = plugin_kit::entry::parse_entry(&bytes, &source).map_err(XtaskError::from)?;
    if parsed.package_id != entry.package_id
        || parsed.version != entry.version
        || parsed.runtime_id != entry.runtime_id
        || parsed.digest != entry.digest
        || parsed.url != entry.url
    {
        return Err(XtaskError::Admission(format!(
            "the entries tree of index {sequence} disagrees with the signed entry of `{}` `{}`: `{source}` is not the source of the signed entry",
            entry.package_id, entry.version
        )));
    }
    let mut tree_platforms = parsed.platforms.clone();
    let mut signed_platforms = entry.platforms.clone();
    tree_platforms.sort_unstable();
    signed_platforms.sort_unstable();
    if tree_platforms != signed_platforms {
        return Err(XtaskError::Admission(format!(
            "the entries tree of index {sequence} disagrees with the signed entry of `{}` `{}`: the platforms differ",
            entry.package_id, entry.version
        )));
    }
    Ok(parsed)
}

/// The `owner/name` and tag a signed release-asset URL names.
///
/// Only a GitHub release-asset URL is accepted, because that is the shape the
/// plugin release workflow publishes and the shape the dispatch proof can
/// download from the locked repository at the locked tag.
fn release_url_parts(url: &str) -> Result<(&str, &str, &str), XtaskError> {
    let malformed = || {
        XtaskError::Admission(format!(
            "the signed release URL `{url}` is not `https://github.com/<owner>/<name>/releases/download/<tag>/<asset>`"
        ))
    };
    let rest = url.strip_prefix(RELEASE_URL_PREFIX).ok_or_else(malformed)?;
    let (repo, rest) = rest.split_once(RELEASE_URL_PATH).ok_or_else(malformed)?;
    let (tag, asset) = rest.split_once('/').ok_or_else(malformed)?;
    if repo.split('/').count() != 2 || tag.is_empty() || asset.is_empty() || asset.contains('/') {
        return Err(malformed());
    }
    Ok((repo, tag, asset))
}

/// The lock entry of one signed index entry, cross-checked against its source.
fn lock_entry(
    entry: &IndexEntry,
    source: &EntryFile,
    sequence: u64,
) -> Result<LockEntry, XtaskError> {
    if entry.kind() != IndexEntryKind::Runtime {
        return Err(XtaskError::Admission(format!(
            "`{}` `{}` is not a runtime entry; the snapshot lists runtime packages only",
            entry.package_id, entry.version
        )));
    }
    let runtime_id = entry.runtime_id.as_ref().ok_or_else(|| {
        XtaskError::Admission(format!(
            "`{}` `{}` carries no runtime id",
            entry.package_id, entry.version
        ))
    })?;
    let (repo, tag, asset) = release_url_parts(entry.url.as_str())?;
    if repo != source.source.repo {
        return Err(XtaskError::Admission(format!(
            "`{}` `{}` is released from `{repo}` but its source names `{}`",
            entry.package_id, entry.version, source.source.repo
        )));
    }
    if tag != source.source.tag {
        return Err(XtaskError::Admission(format!(
            "`{}` `{}` is released at tag `{tag}` but its source names `{}`",
            entry.package_id, entry.version, source.source.tag
        )));
    }
    let package = entry.package_id.as_str();
    let expected_asset = format!("{package}-{}.tar.zst", entry.version);
    if asset != expected_asset {
        return Err(XtaskError::Admission(format!(
            "`{package}` `{}` is released as `{asset}`, not `{expected_asset}`",
            entry.version
        )));
    }
    let mut platforms = entry.platforms.clone();
    platforms.sort_unstable();
    Ok(LockEntry {
        repo: source.source.repo.clone(),
        repo_id: source.source.repo_id,
        tag: source.source.tag.clone(),
        package_id: package.to_owned(),
        runtime_id: runtime_id.to_string(),
        version: entry.version.to_string(),
        sha256: entry.digest.as_str().to_owned(),
        platforms,
        index_sequence: sequence,
    })
}

/// Whether `name` is a platform name the index admits.
fn valid_platform(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_PLATFORM_BYTES
        && name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"._-".contains(&byte)
        })
}

/// The newest runtime entry of each package id, in package-id order.
///
/// The snapshot lists runtime packages only: a context entry serves no runtime
/// and is no plugin a release bundles, so it stays out of the lock.
fn newest_entries(entries: &[IndexEntry]) -> Result<BTreeMap<String, &IndexEntry>, XtaskError> {
    let mut newest: BTreeMap<String, &IndexEntry> = BTreeMap::new();
    for entry in entries
        .iter()
        .filter(|entry| entry.kind() == IndexEntryKind::Runtime)
    {
        let version = Version::parse(entry.version.as_str()).map_err(|error| {
            XtaskError::Admission(format!(
                "the official index lists version `{}` of `{}`: {error}",
                entry.version, entry.package_id
            ))
        })?;
        match newest.get(entry.package_id.as_str()) {
            None => {
                newest.insert(entry.package_id.as_str().to_owned(), entry);
            }
            Some(previous) => {
                let admitted = Version::parse(previous.version.as_str()).map_err(|error| {
                    XtaskError::Admission(format!(
                        "the official index lists version `{}` of `{}`: {error}",
                        previous.version, previous.package_id
                    ))
                })?;
                if version > admitted {
                    newest.insert(entry.package_id.as_str().to_owned(), entry);
                }
            }
        }
    }
    Ok(newest)
}

/// Refuses an exclusion document the release cannot use.
fn validate_exclusions(entries: &[Exclusion], source: &str) -> Result<(), XtaskError> {
    let mut previous: Option<&str> = None;
    for entry in entries {
        if let Some(before) = previous {
            if before > entry.package_id.as_str() {
                return Err(XtaskError::Usage(format!(
                    "`{source}` is not sorted by package id"
                )));
            }
            if before == entry.package_id.as_str() {
                return Err(XtaskError::Usage(format!(
                    "`{source}` lists `{}` twice",
                    entry.package_id
                )));
            }
        }
        previous = Some(entry.package_id.as_str());
        if entry.package_id.is_empty() {
            return Err(XtaskError::Usage(format!(
                "`{source}` names an exclusion without a package id"
            )));
        }
        if entry.reason.trim().is_empty() {
            return Err(XtaskError::Usage(format!(
                "`{source}` excludes `{}` without a reason",
                entry.package_id
            )));
        }
        if entry.reason.len() > MAX_REASON_BYTES {
            return Err(XtaskError::Usage(format!(
                "`{source}` gives `{}` a reason over {MAX_REASON_BYTES} bytes",
                entry.package_id
            )));
        }
        match entry.action {
            ExclusionAction::Exclude => {
                if entry.version.is_some() {
                    return Err(XtaskError::Usage(format!(
                        "`{source}` excludes `{}` but names a version; use `pin` to hold a version",
                        entry.package_id
                    )));
                }
            }
            ExclusionAction::Pin => match entry.version.as_deref() {
                None => {
                    return Err(XtaskError::Usage(format!(
                        "`{source}` pins `{}` without a version",
                        entry.package_id
                    )));
                }
                Some(version) => {
                    Version::parse(version).map_err(|error| {
                        XtaskError::Usage(format!(
                            "`{source}` pins `{}` at `{version}`: {error}",
                            entry.package_id
                        ))
                    })?;
                }
            },
        }
    }
    Ok(())
}

/// Reads and validates the committed exclusion file.
fn load_exclusions(path: &Path) -> Result<Vec<Exclusion>, XtaskError> {
    if !path.exists() {
        return Err(XtaskError::Usage(format!(
            "the official plugin exclusion file `{}` is missing; commit it with an empty `entries` list to exclude nothing",
            path.display()
        )));
    }
    let bytes = read_input(path, MAX_EXCLUSIONS_BYTES)?;
    let file: ExclusionFile = serde_json::from_slice(&bytes).map_err(|_cause| {
        XtaskError::Usage(format!(
            "`{}` is not a schema {EXCLUSIONS_SCHEMA_VERSION} official plugin exclusion file",
            path.display()
        ))
    })?;
    if file.schema_version != EXCLUSIONS_SCHEMA_VERSION {
        return Err(XtaskError::Usage(format!(
            "`{}` is schema {}, not {EXCLUSIONS_SCHEMA_VERSION}",
            path.display(),
            file.schema_version
        )));
    }
    let source = path.display().to_string();
    validate_exclusions(&file.entries, &source)?;
    Ok(file.entries)
}

/// Refuses an exclusion that names no runtime package the release can see.
fn validate_exclusion_ids(
    exclusions: &[Exclusion],
    known: &BTreeSet<String>,
) -> Result<(), XtaskError> {
    for exclusion in exclusions {
        if !known.contains(&exclusion.package_id) {
            return Err(XtaskError::Admission(format!(
                "the official plugin exclusion names `{}`, which is not a runtime package in the official index or the committed lock",
                exclusion.package_id
            )));
        }
    }
    Ok(())
}

/// The entry a pin writes: the index entry of that exact version, provided the
/// previous lock records it with the same digest.
///
/// A pin says "hold this version", not "hold this archive". The index keeps
/// every superseded version, so an ordinary hold resolves against the current
/// index; a version the index dropped, or one whose digest it revoked and
/// replaced, is refused by name instead of being copied from the lock.
fn pinned_entry(
    package_id: &str,
    version: &str,
    previous: Option<&LockFile>,
    snapshot: &IndexSnapshot,
    tree: &str,
    local_files: bool,
) -> Result<LockEntry, XtaskError> {
    let index_entry = snapshot
        .entries
        .iter()
        .find(|entry| {
            entry.kind() == IndexEntryKind::Runtime
                && entry.package_id.as_str() == package_id
                && entry.version.as_str() == version
        })
        .ok_or_else(|| {
            XtaskError::Admission(format!(
                "the official plugin exclusion pins `{package_id}` `{version}`, which the official index does not list: the index revoked that version, so the pin cannot be honoured"
            ))
        })?;
    if let Some(locked) = previous.and_then(|lock| {
        lock.entries
            .iter()
            .find(|entry| entry.package_id.as_str() == package_id && entry.version == version)
    }) {
        if locked.sha256.as_str() != index_entry.digest.as_str() {
            return Err(XtaskError::Admission(format!(
                "the official plugin exclusion pins `{package_id}` `{version}`, but the official index lists it with digest `{}`, not the locked `{}`: the index revoked the pinned archive",
                index_entry.digest.as_str(),
                locked.sha256
            )));
        }
    }
    let source = tree_entry(tree, snapshot.sequence, index_entry, local_files)?;
    lock_entry(index_entry, &source, snapshot.sequence)
}

/// The pinned and excluded package ids of an exclusion list.
fn exclusion_sets(exclusions: &[Exclusion]) -> (BTreeMap<&str, &str>, BTreeSet<&str>) {
    let pinned = exclusions
        .iter()
        .filter_map(|exclusion| match exclusion.action {
            ExclusionAction::Pin => exclusion
                .version
                .as_deref()
                .map(|version| (exclusion.package_id.as_str(), version)),
            ExclusionAction::Exclude => None,
        })
        .collect();
    let excluded = exclusions
        .iter()
        .filter(|exclusion| exclusion.action == ExclusionAction::Exclude)
        .map(|exclusion| exclusion.package_id.as_str())
        .collect();
    (pinned, excluded)
}

/// Runs `plugin sync-lock`: verify the published index, read the source of
/// every runtime entry from the index release's entries tree, and rewrite the
/// lock file.
pub(crate) fn sync(args: &SyncLockArgs, root: &Path, now: u64) -> Result<Synced, XtaskError> {
    let exclusions = load_exclusions(&root.join(COMMITTED_EXCLUSIONS))?;
    let (anchor, channel) = trust_paths(root, args.anchor.as_deref(), args.channel.as_deref());
    let trust = load_trust(&anchor, &channel)?;
    let index_source = args
        .index
        .clone()
        .unwrap_or_else(|| OFFICIAL_INDEX_URL.to_owned());
    let local_files = local_source(args.index.as_ref()) || local_source(args.tree.as_ref());
    let snapshot = read_index(&index_source, &trust, local_files, now)?;
    let tree = args
        .tree
        .clone()
        .unwrap_or_else(|| INDEX_REPOSITORY.to_owned());
    let newest = newest_entries(&snapshot.entries)?;
    let output = args
        .output
        .as_deref()
        .map_or_else(|| root.join(COMMITTED_LOCK), Path::to_path_buf);
    // The previous lock is read for a second reason: an exclusion may name a
    // package the current index only lists in a newer version, and the id is
    // still a known runtime package there. A pin itself no longer comes from
    // this file. Read the lock this run rewrites; when it does not exist yet,
    // fall back to the committed one.
    let previous = if output.exists() {
        Some(read_lock(&output)?)
    } else {
        let committed = root.join(COMMITTED_LOCK);
        if committed.exists() {
            Some(read_lock(&committed)?)
        } else {
            None
        }
    };
    let mut known: BTreeSet<String> = newest.keys().cloned().collect();
    if let Some(previous) = &previous {
        known.extend(
            previous
                .entries
                .iter()
                .map(|entry| entry.package_id.clone()),
        );
    }
    validate_exclusion_ids(&exclusions, &known)?;
    let (pins, excluded) = exclusion_sets(&exclusions);

    let mut entries: BTreeMap<String, LockEntry> = BTreeMap::new();
    for (package_id, entry) in &newest {
        if excluded.contains(package_id.as_str()) || pins.contains_key(package_id.as_str()) {
            continue;
        }
        let source = tree_entry(&tree, snapshot.sequence, entry, local_files)?;
        entries.insert(
            package_id.clone(),
            lock_entry(entry, &source, snapshot.sequence)?,
        );
    }
    for (package_id, version) in &pins {
        let entry = pinned_entry(
            package_id,
            version,
            previous.as_ref(),
            &snapshot,
            &tree,
            local_files,
        )?;
        entries.insert((*package_id).to_owned(), entry);
    }
    let lock = LockFile {
        schema_version: LOCK_SCHEMA_VERSION,
        exclusions,
        entries: entries.into_values().collect(),
    };
    validate_lock(&lock)?;
    let bytes = document_bytes(&lock)?;
    let changed = write_lock(&output, &bytes)?;
    Ok(Synced {
        entries: lock.entries.len(),
        sequence: snapshot.sequence,
        changed,
    })
}

/// Writes `bytes` to the lock file atomically and reports whether the content
/// changed.
///
/// The file is written to a sibling and renamed into place, so a refused or
/// interrupted write never leaves a partial lock; an unchanged lock is not
/// rewritten, so a call that changes nothing also changes no timestamp.
fn write_lock(path: &Path, bytes: &[u8]) -> Result<bool, XtaskError> {
    match fs::read(path) {
        Ok(existing) if existing == bytes => return Ok(false),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(source) => return Err(io_error(path)(source)),
    }
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let mut file = tempfile::Builder::new()
        .prefix(".official-plugins-lock-")
        .tempfile_in(parent)
        .map_err(io_error(parent))?;
    file.write_all(bytes).map_err(io_error(path))?;
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(LOCK_FILE_MODE))
        .map_err(io_error(path))?;
    file.as_file().sync_all().map_err(io_error(path))?;
    file.persist(path).map_err(|error| XtaskError::Io {
        path: path.to_path_buf(),
        source: error.error,
    })?;
    Ok(true)
}

/// Reads the lock file at `path` and refuses a malformed document.
pub(crate) fn read_lock(path: &Path) -> Result<LockFile, XtaskError> {
    let bytes = read_input(path, MAX_LOCK_BYTES)?;
    let lock: LockFile = serde_json::from_slice(&bytes).map_err(|_cause| {
        XtaskError::Usage(format!(
            "`{}` is not a schema {LOCK_SCHEMA_VERSION} official plugin lock",
            path.display()
        ))
    })?;
    validate_lock(&lock)?;
    Ok(lock)
}

/// Refuses a lock document the release cannot use.
fn validate_lock(lock: &LockFile) -> Result<(), XtaskError> {
    if lock.schema_version != LOCK_SCHEMA_VERSION {
        return Err(XtaskError::Usage(format!(
            "the official plugin lock is schema {}, not {LOCK_SCHEMA_VERSION}",
            lock.schema_version
        )));
    }
    let mut seen = BTreeSet::new();
    let mut previous: Option<&str> = None;
    for entry in &lock.entries {
        if !seen.insert(entry.package_id.as_str()) {
            return Err(XtaskError::Usage(format!(
                "the official plugin lock lists `{}` twice",
                entry.package_id
            )));
        }
        if previous.is_some_and(|before| before >= entry.package_id.as_str()) {
            return Err(XtaskError::Usage(
                "the official plugin lock is not sorted by package id".into(),
            ));
        }
        previous = Some(entry.package_id.as_str());
        if entry.repo.split_once('/').is_none() || entry.repo.split('/').count() != 2 {
            return Err(XtaskError::Usage(format!(
                "the official plugin lock entry `{}` names no `owner/name` repository",
                entry.package_id
            )));
        }
        if entry.repo_id == 0 {
            return Err(XtaskError::Usage(format!(
                "the official plugin lock entry `{}` has no repository id",
                entry.package_id
            )));
        }
        if entry.tag != format!("v{}", entry.version) {
            return Err(XtaskError::Usage(format!(
                "the official plugin lock entry `{}` names tag `{}` for version `{}`",
                entry.package_id, entry.tag, entry.version
            )));
        }
        if PackageDigest::parse(&entry.sha256).is_err() {
            return Err(XtaskError::Usage(format!(
                "the official plugin lock entry `{}` names no `sha256:<64 hex>` digest",
                entry.package_id
            )));
        }
        if entry.platforms.is_empty() || !entry.platforms.iter().all(|name| valid_platform(name)) {
            return Err(XtaskError::Usage(format!(
                "the official plugin lock entry `{}` lists no valid platform",
                entry.package_id
            )));
        }
        if entry.index_sequence == 0 {
            return Err(XtaskError::Usage(format!(
                "the official plugin lock entry `{}` names no index sequence",
                entry.package_id
            )));
        }
    }

    validate_exclusions(&lock.exclusions, "the official plugin lock")?;
    let by_id: BTreeMap<&str, &LockEntry> = lock
        .entries
        .iter()
        .map(|entry| (entry.package_id.as_str(), entry))
        .collect();
    for exclusion in &lock.exclusions {
        match exclusion.action {
            ExclusionAction::Exclude => {
                if by_id.contains_key(exclusion.package_id.as_str()) {
                    return Err(XtaskError::Usage(format!(
                        "the official plugin lock lists `{}`, which the same document excludes",
                        exclusion.package_id
                    )));
                }
            }
            ExclusionAction::Pin => {
                let version = exclusion
                    .version
                    .as_deref()
                    .expect("a validated pin names a version");
                match by_id.get(exclusion.package_id.as_str()) {
                    Some(entry) if entry.version == version => {}
                    Some(entry) => {
                        return Err(XtaskError::Usage(format!(
                            "the official plugin lock pins `{}` at `{version}` but lists `{}`",
                            exclusion.package_id, entry.version
                        )));
                    }
                    None => {
                        return Err(XtaskError::Usage(format!(
                            "the official plugin lock pins `{}` at `{version}` but does not list it",
                            exclusion.package_id
                        )));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Refuses an empty lock that does not account for every runtime package the
/// index publishes.
///
/// An empty lock is the record of a reviewed all-package exclusion: `sync-lock`
/// writes no entry only for a package it either excluded or pinned, and a pin
/// always yields an entry. Anything else was truncated or emptied by hand, and
/// the proof gate would record a proof of nothing as the proof of the official
/// set.
fn check_empty_lock_coverage(
    lock: &LockFile,
    newest: &BTreeMap<String, &IndexEntry>,
    excluded: &BTreeSet<&str>,
) -> Result<(), XtaskError> {
    if !lock.entries.is_empty() {
        return Ok(());
    }
    let uncovered: Vec<String> = newest
        .iter()
        .filter(|(package_id, _)| !excluded.contains(package_id.as_str()))
        .map(|(package_id, entry)| format!("`{package_id}` `{}`", entry.version))
        .collect();
    if uncovered.is_empty() {
        return Ok(());
    }
    Err(XtaskError::Admission(format!(
        "the official plugin lock lists no entry, but the official index publishes {}: an empty lock must exclude every official runtime package, so this one is truncated and not a reviewed all-package exclusion",
        uncovered.join(", ")
    )))
}

/// Runs `plugin lock-check`: fail when the index no longer authorizes a locked
/// archive, and report the drift when it admits something newer.
pub(crate) fn check(args: &LockCheckArgs, root: &Path, now: u64) -> Result<Checked, XtaskError> {
    let lock_path = args
        .lock
        .as_deref()
        .map_or_else(|| root.join(COMMITTED_LOCK), Path::to_path_buf);
    let exclusions_path = root.join(COMMITTED_EXCLUSIONS);
    let exclusions = load_exclusions(&exclusions_path)?;
    let lock = read_lock(&lock_path)?;
    if lock.exclusions != exclusions {
        return Err(XtaskError::Usage(format!(
            "the official plugin lock does not record the exclusions of `{}`; run 'cargo xtask plugin sync-lock' and commit the result",
            exclusions_path.display()
        )));
    }
    let (anchor, channel) = trust_paths(root, args.anchor.as_deref(), args.channel.as_deref());
    let trust = load_trust(&anchor, &channel)?;
    let index_source = args
        .index
        .clone()
        .unwrap_or_else(|| OFFICIAL_INDEX_URL.to_owned());
    let local_files = local_source(args.index.as_ref());
    let snapshot = read_index(&index_source, &trust, local_files, now)?;

    // Every authorized digest of the live index, keyed by package id and
    // version: a locked entry must still be one of them.
    let mut authorized: BTreeMap<(&str, &str), &PackageDigest> = BTreeMap::new();
    for entry in &snapshot.entries {
        authorized.insert(
            (entry.package_id.as_str(), entry.version.as_str()),
            &entry.digest,
        );
    }
    let newest = newest_entries(&snapshot.entries)?;
    let (pinned, excluded) = exclusion_sets(&exclusions);
    check_empty_lock_coverage(&lock, &newest, &excluded)?;

    let mut revoked = Vec::new();
    let mut behind = Vec::new();
    for entry in &lock.entries {
        // Every locked archive keeps its revocation check, a pinned one
        // included: `sync-lock` refuses a pin the index revoked, so a pin that
        // reaches this loop is still authorized, and one that is not means the
        // index withdrew it after the lock was written.
        match authorized.get(&(entry.package_id.as_str(), entry.version.as_str())) {
            None => revoked.push(format!(
                "`{}` `{}` is no longer listed by the official index",
                entry.package_id, entry.version
            )),
            Some(digest) if digest.as_str() != entry.sha256 => revoked.push(format!(
                "`{}` `{}` is listed with digest `{}`, not the locked `{}`",
                entry.package_id,
                entry.version,
                digest.as_str(),
                entry.sha256
            )),
            Some(_digest) => {}
        }
        // Holding a version is the reason the pin exists, so the drift warning
        // stays out of it; every other entry still reports a newer admission.
        let deliberate_pin = pinned
            .get(entry.package_id.as_str())
            .is_some_and(|version| *version == entry.version.as_str());
        if !deliberate_pin {
            if let Some(admitted) = newest.get(entry.package_id.as_str()) {
                if admitted.version.as_str() != entry.version {
                    behind.push(format!(
                        "the official index admits `{}` `{}`, above the locked `{}`",
                        entry.package_id, admitted.version, entry.version
                    ));
                }
            }
        }
    }
    for package_id in newest.keys() {
        if excluded.contains(package_id.as_str()) {
            continue;
        }
        if !lock
            .entries
            .iter()
            .any(|entry| &entry.package_id == package_id)
        {
            let admitted = newest
                .get(package_id)
                .map_or("", |entry| entry.version.as_str());
            behind.push(format!(
                "the official index admits `{package_id}` `{admitted}`, which the lock does not list"
            ));
        }
    }
    if !revoked.is_empty() {
        return Err(XtaskError::Admission(format!(
            "the official plugin lock is not authorized by the current index: {}",
            revoked.join("; ")
        )));
    }
    Ok(Checked {
        entries: lock.entries.len(),
        sequence: snapshot.sequence,
        behind,
    })
}
