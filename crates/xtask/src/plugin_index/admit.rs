//! `index check-entry`: the admission predicates of one added index entry.
//!
//! The index repository's admission workflow runs this command from the xtask
//! built at the pinned core tag, so the refused runtime ids, the package-id
//! binding and the core-range parser are the ones the daemon applies. Stage
//! `schema` covers step 1 of the admission (the entry builds like any entry of
//! a tree, binds its package id to its runtime id, claims no refused runtime id
//! or foreign identity, and is a new release version above every admitted one);
//! stage `core-range` covers step 7; stage `core-floor` proves the entry's
//! core floor against its archive. A refusal names its predicate as
//! `predicate=<name>`, so the workflow attributes the failure to one step. On
//! success the `schema` stage prints the validated entry fields as `key=value`
//! lines for `IFS== read -r`, never for `eval`: a shell never parses the TOML,
//! and the core range never leaves this process. Stage `core-floor` is the one
//! stage that reads the archive: it verifies the bytes against the entry's
//! digest before it parses the descriptor, and it prints only the two bounds,
//! never a descriptor value.
//!
//! The floor of a runtime entry is the highest of the first index core, the
//! `since` of every feature in the descriptor's `requires`, the first core
//! accepting the descriptor's `runtime_api` generation, and every row of
//! `fixtures/floor-rules.txt` whose condition the descriptor or its detection
//! manifest meets. The floor of a context entry is the higher of the first
//! context index core and the core minor of its `[source] built_with`, which
//! for a context entry states the core whose content the bundle describes;
//! its stage also refuses a package version whose major.minor differs from
//! `built_with` and a range that admits the next major after `built_with`.
//! Both snapshots are the daemon's, embedded with
//! `include_str!`, so the stage judges with the data of the core tag it was
//! built at. The check is necessary conditions recorded as data; it does not
//! run the floor core's loader. The pinned core's loader runs in the workflow's
//! prove step, which installs the package through the real daemon.

// Rust guideline compliant 2026-11-06

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use package::{
    check_index_body, parse_core_range, read_archive_with_digest, IndexBody, IndexEntry,
    IndexEntryKind, IndexScope, Limits, INDEX_REFUSED_RUNTIME_IDS, INDEX_SCHEMA_VERSION_2,
    MAX_COMPRESSED_BYTES, MAX_INDEX_BYTES, MAX_INDEX_ENTRIES, OFFICIAL_CONTEXT_PACKAGE_PREFIX,
    OFFICIAL_RUNTIME_PACKAGE_PREFIX,
};
use semver::{Comparator, Op, Version};

use super::build::read_tree;
use crate::catalog::{descriptor_package, read_input, unix_now, DESCRIPTOR_PATH};
use crate::XtaskError;
use plugin_kit::entry::EntryFile;

/// First core release that carries the index verifier. An entry's core range
/// must not admit anything below it.
const FIRST_INDEX_CORE: Version = Version::new(0, 40, 0);

/// First core release that reads schema 2 and so `context` entries. A context
/// entry's core range must not admit anything below it.
const FIRST_CONTEXT_INDEX_CORE: Version = Version::new(0, 42, 0);

/// First core release accepting each `runtime_api` generation, in ascending
/// generation order: generation `g` (1-based position) is accepted from the
/// release at that position. Generation 1 has been accepted since 0.40.0,
/// the first index core; a future core raising
/// `SUPPORTED_RUNTIME_API` in the daemon appends the release that first
/// accepts the new generation here, in the same change.
const RUNTIME_API_FIRST_CORES: &[Version] = &[Version::new(0, 40, 0)];

/// The feature registry snapshot of the daemon, embedded so the stage judges
/// with the data of the core tag it was built at: one `<id> <since>` row per
/// line, the same file the append-only guard compares `RUNTIME_FEATURES`
/// against.
const FEATURES_SNAPSHOT: &str =
    include_str!("../../../daemon/src/agent/host/fixtures/features.txt");

/// The floor-rules snapshot of the daemon, embedded with the same reason: one
/// `<since> <kind> <dotted path>` row per line for the descriptor schema
/// changes no feature gate expresses.
const FLOOR_RULES_SNAPSHOT: &str =
    include_str!("../../../daemon/src/agent/host/fixtures/floor-rules.txt");

/// Seconds the probe document used for the structural check stays valid. Any
/// positive value works: the document is never written.
const PROBE_LIFETIME_SECONDS: u64 = 60;

/// Admission stage of `index check-entry`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CheckStage {
    /// Step 1: schema, identity and version predicates.
    Schema,
    /// Step 7: the entry's core range.
    CoreRange,
    /// The entry's core floor, proved against its archive.
    CoreFloor,
}

/// The inputs of `index check-entry`.
pub(crate) struct CheckArgs {
    pub(crate) entries: PathBuf,
    pub(crate) existing: PathBuf,
    pub(crate) core_version: String,
    pub(crate) stage: CheckStage,
    /// The entry's archive; required by the `core-floor` stage and refused
    /// with every other stage.
    pub(crate) archive: Option<PathBuf>,
}

/// The name a refusal of `index check-entry` carries as `predicate=<name>`.
/// The index repository's admission workflow and the docs rely on these
/// names, so a rename is a contract change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Predicate {
    /// Refused when the entry does not build, or the tree or the merged index fails the daemon's structural rules.
    Schema,
    /// Refused when the admitted tree does not read, or holds a version that is not semver.
    ExistingTree,
    /// Refused when the package id is not `pohunek.runtime.` plus the runtime id
    /// (`runtime` entry) or not `pohunek.context.` plus a tail (`context` entry).
    PackageIdBinding,
    /// Refused when the runtime id is one the daemon refuses.
    RefusedRuntimeId,
    /// Refused when the url holds a character outside letters, digits and `:/._+-`.
    UrlCharset,
    /// Refused when the package id or the runtime id is already bound to another one.
    IdentityConflict,
    /// Refused when the digest is already admitted.
    DuplicateDigest,
    /// Refused when the version is not semver.
    VersionNotSemver,
    /// Refused when the version carries a pre-release or build part.
    VersionNotRelease,
    /// Refused when the version is already admitted for the package id.
    DuplicateVersion,
    /// Refused when the version is not above an admitted version of the package id.
    VersionNotGreater,
    /// Refused when the core range does not parse.
    CoreRangeUnparsed,
    /// Refused when the core range names a pre-release.
    CorePrerelease,
    /// Refused when the core range does not admit the pinned core.
    CoreExcludesCoreTag,
    /// Refused when the core range admits a core below the first index core.
    CoreLowerBound,
    /// Refused when the core range admits a core below the computed floor of
    /// the entry's archive, when a context entry's package version or core
    /// range does not track its `built_with` minor, or when the archive does
    /// not verify against the entry's digest.
    CoreFloor,
}

impl std::fmt::Display for Predicate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Schema => "schema",
            Self::ExistingTree => "existing-tree",
            Self::PackageIdBinding => "package-id-binding",
            Self::RefusedRuntimeId => "refused-runtime-id",
            Self::UrlCharset => "url-charset",
            Self::IdentityConflict => "identity-conflict",
            Self::DuplicateDigest => "duplicate-digest",
            Self::VersionNotSemver => "version-not-semver",
            Self::VersionNotRelease => "version-not-release",
            Self::DuplicateVersion => "duplicate-version",
            Self::VersionNotGreater => "version-not-greater",
            Self::CoreRangeUnparsed => "core-range-unparsed",
            Self::CorePrerelease => "core-prerelease",
            Self::CoreExcludesCoreTag => "core-excludes-core-tag",
            Self::CoreLowerBound => "core-lower-bound",
            Self::CoreFloor => "core-floor",
        })
    }
}

/// A refusal of `predicate`. The detail can quote names and keys of the pull
/// request, so control characters are escaped: a line of the log never starts
/// with text the pull request chose.
fn refuse(predicate: Predicate, detail: impl std::fmt::Display) -> XtaskError {
    let detail = detail.to_string();
    XtaskError::Admission(format!(
        "predicate={predicate}: {}",
        detail.escape_debug().to_string().replace("\\'", "'")
    ))
}

/// Parses `text` as a release version: no pre-release, no build metadata.
fn release_version(text: &str) -> Option<Version> {
    Version::parse(text)
        .ok()
        .filter(|version| version.pre.is_empty() && version.build.is_empty())
}

/// Whether `byte` may appear in a printed `url`: the characters of a release
/// asset URL, none of which a shell treats specially.
fn is_url_safe(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b':' | b'/' | b'.' | b'_' | b'+' | b'-')
}

/// The single entry of the tree `root`.
fn only_entry(root: &Path) -> Result<EntryFile, XtaskError> {
    let mut tree = read_tree(root).map_err(|error| refuse(Predicate::Schema, error))?;
    match (tree.pop(), tree.is_empty()) {
        (Some(entry), true) => Ok(entry),
        _ => Err(refuse(
            Predicate::Schema,
            "--entries must hold exactly one entry",
        )),
    }
}

/// Checks `index check-entry` and returns the lines to print.
pub(crate) fn check_entry(args: &CheckArgs) -> Result<String, XtaskError> {
    let core_version = release_version(&args.core_version).ok_or_else(|| {
        XtaskError::Usage("--core-version must be a release version `X.Y.Z`".into())
    })?;
    match (args.stage, &args.archive) {
        (CheckStage::CoreFloor, Some(_)) | (CheckStage::Schema | CheckStage::CoreRange, None) => {}
        (CheckStage::CoreFloor, None) => {
            return Err(XtaskError::Usage(
                "--archive is required with --stage core-floor".into(),
            ));
        }
        (CheckStage::Schema | CheckStage::CoreRange, Some(_)) => {
            return Err(XtaskError::Usage(
                "--archive is accepted only with --stage core-floor".into(),
            ));
        }
    }
    let added = only_entry(&args.entries)?;
    match args.stage {
        CheckStage::Schema => schema(&added, &args.existing),
        CheckStage::CoreRange => core_range(&added, &core_version),
        CheckStage::CoreFloor => core_floor(
            &added,
            &core_version,
            args.archive.as_deref().expect("checked above"),
        ),
    }
}

fn schema(added: &EntryFile, existing_root: &Path) -> Result<String, XtaskError> {
    let existing =
        read_tree(existing_root).map_err(|error| refuse(Predicate::ExistingTree, error))?;

    let entry = IndexEntry {
        package_id: added.package_id.clone(),
        kind: Some(added.kind()),
        runtime_id: added.runtime_id.clone(),
        version: added.version.clone(),
        digest: added.digest.clone(),
        url: added.url.clone(),
        platforms: added.platforms.clone(),
        core: added.core.clone(),
    };
    probe(std::slice::from_ref(&entry)).map_err(|error| refuse(Predicate::Schema, error))?;

    check_identity_binding(added)?;
    if !added.url.bytes().all(is_url_safe) {
        return Err(refuse(
            Predicate::UrlCharset,
            "url may hold only letters, digits and `:/._+-`",
        ));
    }
    check_identity_conflicts(added, &existing)?;
    if existing.iter().any(|other| other.digest == added.digest) {
        return Err(refuse(
            Predicate::DuplicateDigest,
            "digest is already admitted",
        ));
    }

    version_order(added, &existing)?;

    let merged: Vec<IndexEntry> = existing
        .into_iter()
        .map(|other| {
            other
                .signed_entry(INDEX_SCHEMA_VERSION_2)
                .map_err(XtaskError::from)
        })
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .chain(std::iter::once(entry))
        .collect();
    probe(&merged).map_err(|error| refuse(Predicate::Schema, error))?;

    let runtime_id = added
        .runtime_id
        .as_ref()
        .map_or_else(String::new, ToString::to_string);
    Ok(format!(
        "package_id={}\nruntime_id={runtime_id}\nversion={}\ndigest={}\nurl={}\nplatforms={}\n",
        added.package_id,
        added.version,
        added.digest,
        added.url,
        added.platforms.join(",")
    ))
}

/// Binds the package id to the entry kind and refuses reserved runtime ids.
fn check_identity_binding(added: &EntryFile) -> Result<(), XtaskError> {
    match (added.kind(), added.runtime_id.as_ref()) {
        (IndexEntryKind::Runtime, Some(runtime_id)) => {
            let expected_package = format!("{OFFICIAL_RUNTIME_PACKAGE_PREFIX}{runtime_id}");
            if added.package_id.as_str() != expected_package {
                return Err(refuse(
                    Predicate::PackageIdBinding,
                    format!(
                        "package_id `{}` must be `{expected_package}`",
                        added.package_id
                    ),
                ));
            }
            if INDEX_REFUSED_RUNTIME_IDS.contains(&runtime_id.as_str()) {
                return Err(refuse(
                    Predicate::RefusedRuntimeId,
                    format!("runtime id `{runtime_id}` cannot be claimed"),
                ));
            }
        }
        (IndexEntryKind::Context, None) => {
            let bound = added
                .package_id
                .as_str()
                .strip_prefix(OFFICIAL_CONTEXT_PACKAGE_PREFIX)
                .is_some_and(|tail| !tail.is_empty());
            if !bound {
                return Err(refuse(
                    Predicate::PackageIdBinding,
                    format!(
                        "package_id `{}` must be `{OFFICIAL_CONTEXT_PACKAGE_PREFIX}` plus a name",
                        added.package_id
                    ),
                ));
            }
        }
        _ => {
            return Err(refuse(
                Predicate::Schema,
                "the entry kind and its runtime_id do not fit",
            ));
        }
    }
    Ok(())
}

/// Refuses an entry whose package id or runtime id is already bound to another identity.
fn check_identity_conflicts(added: &EntryFile, existing: &[EntryFile]) -> Result<(), XtaskError> {
    for other in existing {
        let same_package = other.package_id == added.package_id;
        if other.kind() != added.kind() {
            if same_package {
                return Err(refuse(
                    Predicate::IdentityConflict,
                    format!(
                        "`{}` is already admitted as a {:?} entry",
                        added.package_id,
                        other.kind()
                    ),
                ));
            }
            continue;
        }
        let same_runtime = added.runtime_id.is_some() && other.runtime_id == added.runtime_id;
        if added.runtime_id.is_some() && same_package != same_runtime {
            return Err(refuse(
                Predicate::IdentityConflict,
                format!(
                    "`{}` and runtime id `{:?}` are already bound to `{}` and `{:?}`",
                    added.package_id, added.runtime_id, other.package_id, other.runtime_id
                ),
            ));
        }
    }
    Ok(())
}

/// Requires the added version to be a release semver above every admitted
/// version of the same package id.
fn version_order(added: &EntryFile, existing: &[EntryFile]) -> Result<(), XtaskError> {
    let version = Version::parse(added.version.as_str()).map_err(|error| {
        refuse(
            Predicate::VersionNotSemver,
            format!("version `{}`: {error}", added.version),
        )
    })?;
    if !version.pre.is_empty() || !version.build.is_empty() {
        return Err(refuse(
            Predicate::VersionNotRelease,
            format!(
                "version `{}` carries a pre-release or build part",
                added.version
            ),
        ));
    }
    for other in existing
        .iter()
        .filter(|other| other.package_id == added.package_id)
    {
        let admitted = Version::parse(other.version.as_str()).map_err(|error| {
            refuse(
                Predicate::ExistingTree,
                format!("admitted version `{}`: {error}", other.version),
            )
        })?;
        if admitted == version {
            return Err(refuse(
                Predicate::DuplicateVersion,
                format!("version `{version}` is already admitted"),
            ));
        }
        if admitted > version {
            return Err(refuse(
                Predicate::VersionNotGreater,
                format!("version `{version}` is not above admitted `{admitted}`"),
            ));
        }
    }
    Ok(())
}

/// Runs the daemon's structural entry rules over `entries`.
///
/// Admission admits official entries only, so the probe document is the official
/// tier.
fn probe(entries: &[IndexEntry]) -> Result<(), XtaskError> {
    if entries.len() > MAX_INDEX_ENTRIES {
        return Err(XtaskError::Usage(format!(
            "the index would hold {} entries, above the limit of {MAX_INDEX_ENTRIES}",
            entries.len()
        )));
    }
    let now = unix_now()?;
    let body = IndexBody {
        schema_version: INDEX_SCHEMA_VERSION_2,
        scope: IndexScope::Official.as_str().to_owned(),
        sequence: now,
        expires_at: now + PROBE_LIFETIME_SECONDS,
        entries: entries.to_vec(),
    };
    check_index_body(&body, IndexScope::Official, now).map_err(XtaskError::Index)?;
    let bytes = serde_json::to_vec(&body).map_err(XtaskError::Json)?;
    if bytes.len() > MAX_INDEX_BYTES {
        return Err(XtaskError::Index(package::IndexError::TooLarge));
    }
    Ok(())
}

/// The smallest version `comparator` admits, or `None` when it has no lower
/// bound.
fn lower_bound(comparator: &Comparator) -> Option<Version> {
    let (minor, patch) = (comparator.minor.unwrap_or(0), comparator.patch.unwrap_or(0));
    match comparator.op {
        Op::Exact | Op::GreaterEq | Op::Tilde | Op::Caret | Op::Wildcard => {
            Some(Version::new(comparator.major, minor, patch))
        }
        Op::Greater => greater_bound(comparator),
        _ => None,
    }
}

/// The smallest version a `>` comparator admits: the next patch, minor or
/// major of the named part, carrying into the next part when the component is
/// `u64::MAX`. `None` when nothing is above the comparator.
fn greater_bound(comparator: &Comparator) -> Option<Version> {
    let major = comparator.major;
    let next_major = || major.checked_add(1).map(|next| Version::new(next, 0, 0));
    match (comparator.minor, comparator.patch) {
        (Some(minor), Some(patch)) => patch
            .checked_add(1)
            .map(|next| Version::new(major, minor, next))
            .or_else(|| {
                minor
                    .checked_add(1)
                    .map(|next| Version::new(major, next, 0))
            })
            .or_else(next_major),
        (Some(minor), None) => minor
            .checked_add(1)
            .map(|next| Version::new(major, next, 0))
            .or_else(next_major),
        (None, _) => next_major(),
    }
}

fn core_range(added: &EntryFile, core_version: &Version) -> Result<String, XtaskError> {
    let requirement = parse_core_range(&added.core).ok_or_else(|| {
        refuse(
            Predicate::CoreRangeUnparsed,
            "core must be a semver range with at least one comparator",
        )
    })?;
    if requirement
        .comparators
        .iter()
        .any(|comparator| !comparator.pre.is_empty())
    {
        return Err(refuse(
            Predicate::CorePrerelease,
            "a core range must not name a pre-release",
        ));
    }
    if !requirement.matches(core_version) {
        return Err(refuse(
            Predicate::CoreExcludesCoreTag,
            format!("core range does not admit core {core_version}"),
        ));
    }
    let lowest = lower_bound_of(&requirement);
    let first = if added.kind() == IndexEntryKind::Context {
        FIRST_CONTEXT_INDEX_CORE
    } else {
        FIRST_INDEX_CORE
    };
    if lowest < first {
        return Err(refuse(
            Predicate::CoreLowerBound,
            format!("core range admits {lowest}, below the first index core {first}"),
        ));
    }
    Ok(format!("core range ok: lower_bound={lowest}\n"))
}

/// The smallest version a parsed core range admits, or 0.0.0 when it has no
/// lower bound.
fn lower_bound_of(requirement: &semver::VersionReq) -> Version {
    requirement
        .comparators
        .iter()
        .filter_map(lower_bound)
        .max()
        .unwrap_or_else(|| Version::new(0, 0, 0))
}

/// One row of `floor-rules.txt`: the release that first parses what the row
/// describes, the closed `kind` the evaluation switches on, and the dotted
/// path the condition inspects. The snapshot is embedded data of the core
/// tag this build comes from, so a malformed row is a defect of this build,
/// not of the pull request: it fails the stage as a usage error naming the
/// row, never as an admission refusal of the entry.
struct FloorRule {
    since: Version,
    kind: &'static str,
    path: String,
}

/// The floor rules of the embedded snapshot; a kind outside the closed set
/// is a defect of this build and fails as a usage error.
fn floor_rules() -> Result<Vec<FloorRule>, XtaskError> {
    let mut rules = Vec::new();
    for line in FLOOR_RULES_SNAPSHOT.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        let defective = || {
            XtaskError::Usage(format!(
                "the embedded floor-rules snapshot holds a malformed row `{line}`"
            ))
        };
        if parts.len() != 3 {
            return Err(defective());
        }
        let [since, kind, path] = [parts[0], parts[1], parts[2]];
        if !matches!(kind, "table-shape" | "value-type" | "manifest-key") {
            return Err(defective());
        }
        let since = release_version(since).ok_or_else(defective)?;
        let kind: &'static str = match kind {
            "table-shape" => "table-shape",
            "value-type" => "value-type",
            _ => "manifest-key",
        };
        rules.push(FloorRule {
            since,
            kind,
            path: path.to_owned(),
        });
    }
    Ok(rules)
}

/// The `since` of every feature in the embedded registry snapshot.
fn feature_since() -> Result<BTreeMap<String, Version>, XtaskError> {
    let mut since = BTreeMap::new();
    for line in FEATURES_SNAPSHOT.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let (Some(id), Some(version)) = (parts.next(), parts.next()) else {
            return Err(XtaskError::Usage(format!(
                "the embedded feature registry holds a malformed row `{line}`"
            )));
        };
        let version = release_version(version).ok_or_else(|| {
            XtaskError::Usage(format!(
                "the embedded feature registry holds a malformed row `{line}`"
            ))
        })?;
        since.insert(id.to_owned(), version);
    }
    Ok(since)
}

/// The value at a dotted `path` in `document`, walking tables only.
fn at_path<'a>(document: &'a toml::Table, path: &str) -> Option<&'a toml::Value> {
    let mut current = document.get(path.split('.').next()?)?;
    for segment in path.split('.').skip(1) {
        current = current.as_table()?.get(segment)?;
    }
    Some(current)
}

/// Whether `document` holds the key at a dotted manifest `path`, walking
/// tables and the `rules` array of tables.
fn manifest_has(document: &toml::Table, path: &str) -> bool {
    let mut segments = path.split('.');
    let Some(first) = segments.next() else {
        return false;
    };
    let rest: Vec<&str> = segments.collect();
    if first == "rules" {
        let Some(rules) = document.get("rules").and_then(toml::Value::as_array) else {
            return false;
        };
        return rules.iter().any(|rule| {
            rule.as_table()
                .is_some_and(|rule| rest.iter().all(|key| rule.contains_key(*key)))
        });
    }
    let Some(mut current) = document.get(first) else {
        return false;
    };
    for segment in rest {
        let Some(table) = current.as_table() else {
            return false;
        };
        let Some(next) = table.get(segment) else {
            return false;
        };
        current = next;
    }
    true
}

/// Whether `table` has the shape cores before a `table-shape` rule's release
/// required: the 0.40 `[fork]` table — `supported` a bool, `args` an array
/// of strings when present, and no other key, because the 0.40.x `RawFork`
/// was `#[serde(deny_unknown_fields)]`. Any other shape — an absent table,
/// a non-table, a missing or mistyped `supported`, a mistyped `args`, or an
/// unknown key — is the shape only the newer core accepts, so the rule
/// fires.
fn fork_needs_newer_core(document: &toml::Table) -> bool {
    let Some(fork) = document.get("fork").and_then(toml::Value::as_table) else {
        return true;
    };
    if fork.keys().any(|key| key != "supported" && key != "args") {
        return true;
    }
    if !fork.get("supported").is_some_and(toml::Value::is_bool) {
        return true;
    }
    match fork.get("args") {
        None => false,
        Some(args) => !args
            .as_array()
            .is_some_and(|args| args.iter().all(toml::Value::is_str)),
    }
}

/// The floor a floor rule raises the entry to when its condition holds: the
/// rule's `since`, or nothing when the descriptor or manifest does not meet
/// the condition. An unknown kind is a defect of this build and fails before
/// any entry is judged (see [`floor_rules`]).
fn rule_floor(
    rule: &FloorRule,
    descriptor: &toml::Table,
    manifest: Option<&toml::Table>,
) -> Option<Version> {
    let fires = match rule.kind {
        // The only `table-shape` row today is the 0.40 `[fork]` table; any
        // other table-shape path fires on absence alone, since no older
        // shape is recorded for it.
        "table-shape" if rule.path == "fork" => fork_needs_newer_core(descriptor),
        "table-shape" => at_path(descriptor, &rule.path).is_none(),
        "value-type" => at_path(descriptor, &rule.path).is_some_and(|value| !value.is_bool()),
        "manifest-key" => manifest.is_some_and(|manifest| manifest_has(manifest, &rule.path)),
        _ => false,
    };
    fires.then(|| rule.since.clone())
}

/// The `core-floor` stage (#2829): the entry's declared lower bound must not
/// admit a core below the floor the archive's descriptor computes to.
///
/// The archive verifies against the entry's digest before anything is
/// parsed, and a mismatch is refused with this stage's predicate. A context
/// entry has no runtime descriptor and its archive is not opened: its floor
/// is the higher of the first context index core and the core minor of its
/// `built_with`. The context branch also refuses a package version whose
/// major.minor differs from `built_with` and a range that admits the next
/// major after `built_with`, so the signed range states the core the
/// bundle's content describes and reaches no further than that major.
fn core_floor(
    added: &EntryFile,
    core_version: &Version,
    archive: &Path,
) -> Result<String, XtaskError> {
    let requirement = parse_core_range(&added.core).ok_or_else(|| {
        refuse(
            Predicate::CoreRangeUnparsed,
            "core must be a semver range with at least one comparator",
        )
    })?;
    if requirement
        .comparators
        .iter()
        .any(|comparator| !comparator.pre.is_empty())
    {
        return Err(refuse(
            Predicate::CorePrerelease,
            "a core range must not name a pre-release",
        ));
    }
    if !requirement.matches(core_version) {
        return Err(refuse(
            Predicate::CoreExcludesCoreTag,
            format!("core range does not admit core {core_version}"),
        ));
    }
    let lower = lower_bound_of(&requirement);
    // The range must not admit a core below the first core that reads the
    // entry's kind, or the stage would compare a computed floor against a
    // bound the `core-range` stage already refuses: a range with no lower
    // bound names no floor at all, so it must not pass as `lower_bound=0.0.0`.
    let first = if added.kind() == IndexEntryKind::Context {
        FIRST_CONTEXT_INDEX_CORE
    } else {
        FIRST_INDEX_CORE
    };
    if lower < first {
        return Err(refuse(
            Predicate::CoreLowerBound,
            format!("core range admits {lower}, below the first index core {first}"),
        ));
    }
    if added.kind() == IndexEntryKind::Context {
        return context_core_floor(added, &requirement, &lower);
    }
    let computed = computed_floor(added, archive)?;
    if lower < computed.floor {
        return Err(refuse(
            Predicate::CoreFloor,
            format!(
                "core range admits {lower}, below the computed floor {} ({})",
                computed.floor, computed.why
            ),
        ));
    }
    Ok(format!(
        "core floor ok: lower_bound={lower} computed_floor={}\n",
        computed.floor
    ))
}

/// The context branch of the `core-floor` stage: a context package has no
/// runtime descriptor, so its content floor is the core minor its
/// `built_with` names (never below the first context index core), its
/// package version's major.minor is that same minor, and its range excludes
/// the next major after `built_with`. `built_with` was validated as a
/// release tag `vX.Y.Z` when the entry file was read, but the validator
/// admits a leading zero and an over-long number, so an unparsable tag is
/// refused here under this stage's predicate instead of panicking.
fn context_core_floor(
    added: &EntryFile,
    requirement: &semver::VersionReq,
    lower: &Version,
) -> Result<String, XtaskError> {
    let built_with = added
        .source
        .built_with
        .strip_prefix('v')
        .and_then(release_version)
        .ok_or_else(|| {
            refuse(
                Predicate::CoreFloor,
                format!(
                    "built_with `{}` is not a release version and cannot state the content floor",
                    added.source.built_with
                ),
            )
        })?;
    let content_floor = Version::new(built_with.major, built_with.minor, 0);
    let computed = content_floor.max(FIRST_CONTEXT_INDEX_CORE);
    if lower < &computed {
        return Err(refuse(
            Predicate::CoreFloor,
            format!(
                "core range admits {lower}, below the computed floor {computed} (built_with {})",
                added.source.built_with
            ),
        ));
    }
    let version = release_version(added.version.as_str()).ok_or_else(|| {
        refuse(
            Predicate::CoreFloor,
            format!(
                "package version `{}` is not a release version and cannot track built_with {}",
                added.version, added.source.built_with
            ),
        )
    })?;
    if (version.major, version.minor) != (built_with.major, built_with.minor) {
        return Err(refuse(
            Predicate::CoreFloor,
            format!(
                "package version {} does not track built_with {}: the major.minor must match",
                added.version, added.source.built_with
            ),
        ));
    }
    // The ceiling is the exclusive upper bound of the range: no comparator
    // may admit the next major after `built_with`, which would serve the
    // bundle to a core major it was never built for.
    let next_major = Version::new(built_with.major.saturating_add(1), 0, 0);
    if requirement.matches(&next_major) {
        return Err(refuse(
            Predicate::CoreFloor,
            format!(
                "core range admits {next_major}, the next major after built_with {}; the range must exclude it",
                added.source.built_with
            ),
        ));
    }
    Ok(format!(
        "core floor ok: lower_bound={lower} computed_floor={computed} (no descriptor rules)\n"
    ))
}

/// The computed floor of a runtime entry's archive and the name of the fact
/// that set it, for the refusal line.
struct ComputedFloor {
    floor: Version,
    why: String,
}

/// Computes the floor of the archive `archive` authorizes for `added`:
/// verifies the bytes against the entry's digest, reads the descriptor and
/// its detection manifest as raw TOML, and takes the highest of the first
/// index core, the `since` of every required feature, the first core
/// accepting the descriptor's `runtime_api`, and every floor rule whose
/// condition the descriptor or manifest meets.
fn computed_floor(added: &EntryFile, archive: &Path) -> Result<ComputedFloor, XtaskError> {
    let bytes = read_input(archive, MAX_COMPRESSED_BYTES)?;
    let digest = package::archive_digest(&bytes).map_err(|error| {
        refuse(
            Predicate::CoreFloor,
            format!("the archive does not read: {error}"),
        )
    })?;
    if digest != added.digest {
        return Err(refuse(
            Predicate::CoreFloor,
            "the archive differs from the entry's digest",
        ));
    }
    let verified =
        read_archive_with_digest(&bytes, &added.digest, &Limits::DEFAULT).map_err(|error| {
            refuse(
                Predicate::CoreFloor,
                format!("the archive does not read: {error}"),
            )
        })?;
    let descriptor = verified
        .entries()
        .iter()
        .find(|entry| entry.path == DESCRIPTOR_PATH)
        .ok_or_else(|| {
            refuse(
                Predicate::CoreFloor,
                format!("the archive has no `{DESCRIPTOR_PATH}`"),
            )
        })?;
    let (declared_id, declared_version, document) = descriptor_package(&descriptor.contents)
        .map_err(|error| {
            refuse(
                Predicate::CoreFloor,
                format!("the descriptor does not read: {error}"),
            )
        })?;
    if declared_id != added.package_id || declared_version != added.version {
        return Err(refuse(
            Predicate::CoreFloor,
            "the descriptor names a package id or version the entry does not list",
        ));
    }
    let manifest = detection_manifest(&verified, &document)?;
    descriptor_floor(&document, manifest.as_ref())
}

/// Raises `floor` to `since` when it is higher, recording the fact that set
/// it for the refusal line.
fn raise(floor: &mut ComputedFloor, since: Version, why: String) {
    if since > floor.floor {
        floor.floor = since;
        floor.why = why;
    }
}

/// The computed floor of one descriptor document: the highest of the first
/// index core, the `since` of every required feature, the first core
/// accepting the `runtime_api`, and every floor rule whose condition the
/// descriptor or its detection manifest meets.
fn descriptor_floor(
    document: &toml::Table,
    manifest: Option<&toml::Table>,
) -> Result<ComputedFloor, XtaskError> {
    let registry = feature_since()?;
    let rules = floor_rules()?;
    let mut floor = ComputedFloor {
        floor: FIRST_INDEX_CORE,
        why: "the first index core".to_owned(),
    };
    if let Some(requires) = document.get("requires") {
        let requires = requires.as_array().ok_or_else(|| {
            refuse(
                Predicate::CoreFloor,
                "the descriptor has a `requires` that is not an array of strings",
            )
        })?;
        for entry in requires {
            let feature = entry.as_str().ok_or_else(|| {
                refuse(
                    Predicate::CoreFloor,
                    "the descriptor has a `requires` that is not an array of strings",
                )
            })?;
            let Some(since) = registry.get(feature) else {
                return Err(refuse(
                    Predicate::CoreFloor,
                    format!("the descriptor requires the unknown feature `{feature}`"),
                ));
            };
            raise(
                &mut floor,
                since.clone(),
                format!("feature `{feature}` since {since}"),
            );
        }
    }
    let runtime_api = document
        .get("runtime_api")
        .and_then(toml::Value::as_integer)
        .and_then(|value| u32::try_from(value).ok())
        .filter(|value| *value >= 1)
        .ok_or_else(|| {
            refuse(
                Predicate::CoreFloor,
                "the descriptor has no positive integer `runtime_api`",
            )
        })?;
    let accepted_from = RUNTIME_API_FIRST_CORES
        .get(usize::try_from(runtime_api).unwrap_or(usize::MAX) - 1)
        .ok_or_else(|| {
            refuse(
                Predicate::CoreFloor,
                format!("no core accepts `runtime_api` {runtime_api}"),
            )
        })?;
    raise(
        &mut floor,
        accepted_from.clone(),
        format!("`runtime_api` {runtime_api} accepted from {accepted_from}"),
    );
    for rule in &rules {
        if let Some(since) = rule_floor(rule, document, manifest) {
            raise(
                &mut floor,
                since.clone(),
                format!("floor rule {} {} since {since}", rule.kind, rule.path),
            );
        }
    }
    Ok(floor)
}

/// The detection manifest the descriptor names, read as raw TOML from the
/// verified archive. A descriptor without one has no manifest rules.
fn detection_manifest(
    verified: &package::VerifiedArchive,
    document: &toml::Table,
) -> Result<Option<toml::Table>, XtaskError> {
    let Some(runtime) = document.get("runtime").and_then(toml::Value::as_table) else {
        return Ok(None);
    };
    let Some(name) = runtime.get("detect_manifest").and_then(toml::Value::as_str) else {
        return Ok(None);
    };
    let entry = verified
        .entries()
        .iter()
        .find(|entry| entry.path == name)
        .ok_or_else(|| {
            refuse(
                Predicate::CoreFloor,
                "the descriptor names a detection manifest the archive does not hold",
            )
        })?;
    let text = std::str::from_utf8(&entry.contents)
        .map_err(|_cause| refuse(Predicate::CoreFloor, "the detection manifest is not UTF-8"))?;
    let table: toml::Table = text.parse().map_err(|_cause| {
        refuse(
            Predicate::CoreFloor,
            "the detection manifest is not valid TOML",
        )
    })?;
    Ok(Some(table))
}
