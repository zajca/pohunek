//! Runtime features: the append-only registry of named core capabilities a
//! runtime descriptor can require.
//!
//! A descriptor lists the features it needs in `requires`. The core refuses a
//! descriptor that names a feature it does not know, and refuses a descriptor
//! key or compiled id that belongs to a feature the descriptor does not
//! require. A feature is added by the change that implements it, as one row
//! of [`RUNTIME_FEATURES`] plus its rows of [`FEATURE_GATES`], and the row is
//! never removed or renamed: a published descriptor may require it.

// Rust guideline compliant 2026-10-26

use package::version_probe::{SEMVER_PRERELEASE_LINE_PARSER_ID, SEMVER_REVISION_LINE_PARSER_ID};
use toml::{Table, Value};

use std::sync::Arc;

use crate::detect::Manifest;

use super::definition::{DefinitionError, MAX_LABEL_BYTES};
use super::transcripts::{CLINE_SESSION_PARSER_ID, MUSE_SESSION_PARSER_ID};

/// Maximum number of entries in a descriptor's `requires`.
pub(super) const MAX_REQUIRES: usize = 16;

/// Separator between the feature name and its version number.
const VERSION_MARKER: &str = "-v";

/// The feature that owns the detection manifest matcher `composer_absent`.
///
/// The matcher lives in the detection manifest, which the descriptor gate
/// rows cannot see; [`manifest_covered`] enforces it.
pub(super) const COMPOSER_ABSENT_FEATURE: &str = "detect-composer-absent-v1";

/// The feature that owns the detection manifest key `[program_status]
/// stale_after_ms`.
///
/// The key lives in the detection manifest, which the descriptor gate rows
/// cannot see; [`manifest_covered`] enforces it.
pub(super) const PROGRAM_STATUS_STALENESS_FEATURE: &str = "program-status-staleness-v1";

/// The feature that owns the detection manifest key `[program_status]
/// authority_from` and a rule's `below_authority = true`.
///
/// The keys live in the detection manifest, which the descriptor gate rows
/// cannot see; [`manifest_covered`] enforces it.
pub(super) const PROGRAM_STATUS_GATE_FEATURE: &str = "program-status-gate-v1";

/// The feature that owns the detection manifest rule key `skip_state_update`.
///
/// The key lives in the detection manifest, which the descriptor gate rows
/// cannot see; [`manifest_covered`] enforces it.
pub(super) const SKIP_STATE_FEATURE: &str = "detect-skip-state-v1";

/// One runtime feature this core implements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RuntimeFeature {
    /// Feature id, shaped `[a-z0-9-]+-v<N>`.
    pub(super) id: &'static str,
    /// Core version that first implemented the feature.
    pub(super) since: &'static str,
}

/// What in a descriptor belongs to a feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GateRule {
    /// A descriptor key at this dotted path is present.
    Key(&'static str),
    /// The descriptor key at this dotted path names this compiled parser or
    /// handler id.
    Value(&'static str, &'static str),
    /// The descriptor key at `present` exists and the key at `absent` does
    /// not: the feature owns the omission, such as a range without a bound.
    Missing {
        /// Dotted path of the key that has to be declared.
        present: &'static str,
        /// Dotted path of the key whose omission the feature owns.
        absent: &'static str,
    },
}

impl GateRule {
    /// The key path a refusal names: the declared key, or for an omission the
    /// omitted one.
    fn path(self) -> &'static str {
        match self {
            Self::Key(path) | Self::Value(path, _) => path,
            Self::Missing { absent, .. } => absent,
        }
    }

    fn matches(self, descriptor: &Table) -> bool {
        match self {
            Self::Key(path) => lookup(descriptor, path).is_some(),
            Self::Value(path, value) => {
                lookup(descriptor, path).is_some_and(|found| found.as_str() == Some(value))
            }
            Self::Missing { present, absent } => {
                lookup(descriptor, present).is_some() && lookup(descriptor, absent).is_none()
            }
        }
    }
}

/// A descriptor rule that is accepted only when `feature` is required.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FeatureGate {
    /// Feature id the rule belongs to.
    pub(super) feature: &'static str,
    /// What in the descriptor the feature owns.
    pub(super) rule: GateRule,
}

/// The feature rows and gate rows one descriptor parse checks against.
#[derive(Debug, Clone, Copy)]
pub(super) struct FeatureTables<'a> {
    /// Features the core implements.
    pub(super) features: &'a [RuntimeFeature],
    /// Descriptor rules owned by those features.
    pub(super) gates: &'a [FeatureGate],
}

/// Features this core implements, in the order they were added.
///
/// `fixtures/features.txt` snapshots this table; a removal or rename fails the
/// guard test.
pub(super) const RUNTIME_FEATURES: &[RuntimeFeature] = &[
    RuntimeFeature {
        id: "config-home-subdir-v1",
        since: "0.38.0",
    },
    RuntimeFeature {
        id: "version-probe-revision-v1",
        since: "0.38.0",
    },
    RuntimeFeature {
        id: "launch-env-v1",
        since: "0.38.0",
    },
    RuntimeFeature {
        id: "transcripts-data-root-v1",
        since: "0.38.0",
    },
    RuntimeFeature {
        id: "integration-muse-hook-v1",
        since: "0.38.0",
    },
    RuntimeFeature {
        id: "package-commands-v1",
        since: "0.38.0",
    },
    RuntimeFeature {
        id: "input-refuse-while-blocked-v1",
        since: "0.39.0",
    },
    RuntimeFeature {
        id: "transcripts-head-paths-v1",
        since: "0.39.0",
    },
    RuntimeFeature {
        id: "naming-launch-args-v1",
        since: "0.39.0",
    },
    RuntimeFeature {
        id: "placement-v1",
        since: "0.40.0",
    },
    RuntimeFeature {
        id: "checkout-trust-args-v1",
        since: "0.40.0",
    },
    RuntimeFeature {
        id: "integration-cline-hook-v1",
        since: "0.40.0",
    },
    RuntimeFeature {
        id: PROGRAM_STATUS_GATE_FEATURE,
        since: "0.41.0",
    },
    RuntimeFeature {
        id: "package-context-v1",
        since: "0.41.0",
    },
    RuntimeFeature {
        id: "version-probe-open-range-v1",
        since: "0.42.0",
    },
    RuntimeFeature {
        id: COMPOSER_ABSENT_FEATURE,
        since: "0.42.0",
    },
    RuntimeFeature {
        id: "agent-skill-v1",
        since: "0.42.0",
    },
    RuntimeFeature {
        id: PROGRAM_STATUS_STALENESS_FEATURE,
        since: "0.43.0",
    },
    RuntimeFeature {
        id: "prompt-arg-dash-paste-v1",
        since: "0.44.0",
    },
    RuntimeFeature {
        id: "prompt-arg-word-paste-v1",
        since: "0.44.0",
    },
    RuntimeFeature {
        id: "package-setup-v1",
        since: "0.45.0",
    },
    RuntimeFeature {
        id: "transcripts-cline-session-v1",
        since: "0.45.0",
    },
    RuntimeFeature {
        id: "integration-claude-launch-hook-v1",
        since: "0.46.0",
    },
    RuntimeFeature {
        id: "placement-owned-helper-v1",
        since: "0.46.0",
    },
    RuntimeFeature {
        id: "assigned-reference-prefix-v1",
        since: "0.46.0",
    },
    RuntimeFeature {
        id: "integration-pi-launch-hook-v1",
        since: "0.46.0",
    },
    RuntimeFeature {
        id: "version-probe-prerelease-v1",
        since: "0.46.0",
    },
    RuntimeFeature {
        id: "integration-codex-launch-hook-v1",
        since: "0.46.0",
    },
    RuntimeFeature {
        id: "detect-skip-state-v1",
        since: "0.47.0",
    },
    RuntimeFeature {
        id: "version-probe-deny-list-v1",
        since: "0.48.0",
    },
    RuntimeFeature {
        id: "transfer-v1",
        since: "0.50.0",
    },
    RuntimeFeature {
        id: "sandbox-recipe-v1",
        since: "0.50.0",
    },
];

/// The ids of [`RUNTIME_FEATURES`], in registry order: what `host.inspect`
/// reports as `runtime_features`.
pub(crate) fn runtime_feature_ids() -> impl Iterator<Item = &'static str> {
    RUNTIME_FEATURES.iter().map(|feature| feature.id)
}

/// Descriptor rules owned by [`RUNTIME_FEATURES`].
pub(super) const FEATURE_GATES: &[FeatureGate] = &[
    FeatureGate {
        feature: "config-home-subdir-v1",
        rule: GateRule::Key("config_home.subdir"),
    },
    FeatureGate {
        feature: "version-probe-revision-v1",
        rule: GateRule::Value(
            "runtime.version_probe.parser",
            SEMVER_REVISION_LINE_PARSER_ID,
        ),
    },
    FeatureGate {
        feature: "version-probe-prerelease-v1",
        rule: GateRule::Value(
            "runtime.version_probe.parser",
            SEMVER_PRERELEASE_LINE_PARSER_ID,
        ),
    },
    FeatureGate {
        feature: "launch-env-v1",
        rule: GateRule::Key("launch_env"),
    },
    FeatureGate {
        feature: "transcripts-data-root-v1",
        rule: GateRule::Key("transcripts.root_env"),
    },
    FeatureGate {
        feature: "transcripts-data-root-v1",
        rule: GateRule::Key("transcripts.root_home"),
    },
    FeatureGate {
        feature: "transcripts-data-root-v1",
        rule: GateRule::Key("transcripts.max_depth"),
    },
    FeatureGate {
        feature: "transcripts-data-root-v1",
        rule: GateRule::Value("transcripts.parser", MUSE_SESSION_PARSER_ID),
    },
    FeatureGate {
        feature: "transcripts-data-root-v1",
        rule: GateRule::Key("native_reference.existence.dir_name"),
    },
    FeatureGate {
        feature: "transcripts-head-paths-v1",
        rule: GateRule::Key("transcripts.id_path"),
    },
    FeatureGate {
        feature: "transcripts-head-paths-v1",
        rule: GateRule::Key("transcripts.cwd_path"),
    },
    FeatureGate {
        feature: "integration-muse-hook-v1",
        rule: GateRule::Value("integration.handler", "muse-hook-v1"),
    },
    FeatureGate {
        feature: "package-commands-v1",
        rule: GateRule::Key("commands"),
    },
    FeatureGate {
        feature: "package-context-v1",
        rule: GateRule::Key("context"),
    },
    FeatureGate {
        feature: "package-setup-v1",
        rule: GateRule::Key("setup"),
    },
    FeatureGate {
        feature: "input-refuse-while-blocked-v1",
        rule: GateRule::Key("input.refuse_while_blocked"),
    },
    FeatureGate {
        feature: "naming-launch-args-v1",
        rule: GateRule::Key("naming"),
    },
    FeatureGate {
        feature: "placement-v1",
        rule: GateRule::Key("placement"),
    },
    FeatureGate {
        feature: "placement-owned-helper-v1",
        rule: GateRule::Key("placement.owned_helpers"),
    },
    FeatureGate {
        feature: "assigned-reference-prefix-v1",
        rule: GateRule::Key("native_reference.assigned_prefix"),
    },
    FeatureGate {
        feature: "checkout-trust-args-v1",
        rule: GateRule::Key("runtime.trusted_checkout_args"),
    },
    FeatureGate {
        feature: "checkout-trust-args-v1",
        rule: GateRule::Key("runtime.trusted_checkout_paths"),
    },
    FeatureGate {
        feature: "integration-cline-hook-v1",
        rule: GateRule::Value("integration.handler", "cline-hook-v1"),
    },
    FeatureGate {
        feature: "integration-claude-launch-hook-v1",
        rule: GateRule::Value("integration.handler", "claude-launch-hook-v1"),
    },
    FeatureGate {
        feature: "integration-codex-launch-hook-v1",
        rule: GateRule::Value("integration.handler", "codex-launch-hook-v1"),
    },
    FeatureGate {
        feature: "integration-pi-launch-hook-v1",
        rule: GateRule::Value("integration.handler", "pi-launch-hook-v1"),
    },
    FeatureGate {
        feature: "version-probe-open-range-v1",
        rule: GateRule::Missing {
            present: "runtime.version_probe.min",
            absent: "runtime.version_probe.below",
        },
    },
    FeatureGate {
        feature: "agent-skill-v1",
        rule: GateRule::Key("agent_skill"),
    },
    FeatureGate {
        feature: "transcripts-cline-session-v1",
        rule: GateRule::Value("transcripts.parser", CLINE_SESSION_PARSER_ID),
    },
    FeatureGate {
        feature: "version-probe-deny-list-v1",
        rule: GateRule::Key("runtime.version_probe.deny"),
    },
    FeatureGate {
        feature: "transfer-v1",
        rule: GateRule::Key("transfer"),
    },
    FeatureGate {
        feature: "sandbox-recipe-v1",
        rule: GateRule::Key("sandbox"),
    },
];

/// The detection-manifest keys [`manifest_covered`] enforces, as
/// `(feature, dotted path)` with `[]` for a rule item.
///
/// This is the mirror the descriptor key-set guard (`descriptor_keys`)
/// reads; keep it in step with [`manifest_covered`]. `composer_absent`
/// occurs at every path where it occurs: at rule level, inside `all`/
/// `any` gates and under `not`/`gates`, which the guard's recursive-row
/// spelling collapses to the two prefixes below.
#[cfg(test)]
pub(super) const MANIFEST_COVERED_KEYS: &[(&str, &str)] = &[
    (COMPOSER_ABSENT_FEATURE, "rules[].composer_absent"),
    (COMPOSER_ABSENT_FEATURE, "rules[].all[].composer_absent"),
    (COMPOSER_ABSENT_FEATURE, "rules[].any[].composer_absent"),
    (COMPOSER_ABSENT_FEATURE, "rules[].not.composer_absent"),
    (COMPOSER_ABSENT_FEATURE, "rules[].gates.composer_absent"),
    (
        PROGRAM_STATUS_STALENESS_FEATURE,
        "program_status.stale_after_ms",
    ),
    (PROGRAM_STATUS_GATE_FEATURE, "program_status.authority_from"),
    (PROGRAM_STATUS_GATE_FEATURE, "rules[].below_authority"),
    (SKIP_STATE_FEATURE, "rules[].skip_state_update"),
];

/// Descriptor keys a feature makes mandatory once `requires` lists it:
/// `(feature, dotted key path)`.
///
/// A feature listed here is additive until a descriptor opts in by listing it;
/// from then on the descriptor must declare what the feature governs.
pub(super) const FEATURE_REQUIRED_KEYS: &[(&str, &str)] = &[("placement-v1", "placement")];

impl FeatureTables<'static> {
    /// The tables a production descriptor parse uses.
    pub(super) const PRODUCTION: Self = Self {
        features: RUNTIME_FEATURES,
        gates: FEATURE_GATES,
    };
}

/// Whether `id` is shaped `[a-z0-9-]+-v<N>` and fits [`MAX_LABEL_BYTES`].
#[must_use]
pub(super) fn is_feature_id(id: &str) -> bool {
    if id.len() > MAX_LABEL_BYTES {
        return false;
    }
    let Some((name, number)) = id.rsplit_once(VERSION_MARKER) else {
        return false;
    };
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && !number.is_empty()
        && number.bytes().all(|byte| byte.is_ascii_digit())
}

/// Checks the descriptor's `requires` list before the typed parse.
///
/// A `requires` of another TOML type is left for the typed parse to report.
/// Running first lets an unknown feature win over the `Malformed` error of a
/// key only that feature's core can parse.
///
/// # Errors
///
/// [`DefinitionError::Field`] for too many entries, a duplicate or an entry
/// that is not a feature id, and [`DefinitionError::FeatureUnsupported`] for
/// the first well-formed entry the core does not implement.
pub(super) fn check_requires(
    descriptor: &Table,
    tables: &FeatureTables<'_>,
) -> Result<(), DefinitionError> {
    let Some(requires) = declared_requires(descriptor) else {
        return Ok(());
    };
    let field = |reason| DefinitionError::Field {
        field: "requires",
        reason,
    };
    if requires.len() > MAX_REQUIRES {
        return Err(field("has too many entries"));
    }
    for (index, entry) in requires.iter().enumerate() {
        if !is_feature_id(entry) {
            return Err(field("entry is not a feature id"));
        }
        if requires[..index].contains(entry) {
            return Err(field("entry is listed twice"));
        }
    }
    match requires
        .iter()
        .find(|entry| !tables.features.iter().any(|feature| feature.id == **entry))
    {
        Some(unknown) => Err(DefinitionError::FeatureUnsupported {
            feature: (*unknown).to_owned(),
            core: crate::DAEMON_VERSION,
        }),
        None => Ok(()),
    }
}

/// Checks that every feature-owned rule the descriptor uses is covered by its
/// `requires`.
///
/// # Errors
///
/// [`DefinitionError::FeatureNotRequired`] naming the key path of the first
/// rule whose feature the descriptor does not require.
pub(super) fn check_gates(
    descriptor: &Table,
    tables: &FeatureTables<'_>,
) -> Result<(), DefinitionError> {
    let requires = declared_requires(descriptor).unwrap_or_default();
    match tables
        .gates
        .iter()
        .find(|gate| gate.rule.matches(descriptor) && !requires.contains(&gate.feature))
    {
        Some(gate) => Err(DefinitionError::FeatureNotRequired {
            key: gate.rule.path(),
            feature: gate.feature,
        }),
        None => Ok(()),
    }
}

/// Returns `manifest` when the descriptor's `requires` covers the features
/// the detection manifest uses.
///
/// # Errors
///
/// [`DefinitionError::FeatureNotRequired`] naming `detect_manifest` when the
/// manifest uses `composer_absent` and `requires` lacks its feature, or when
/// the manifest declares `[program_status] stale_after_ms` and `requires`
/// lacks the staleness feature, or when the manifest declares
/// `[program_status] authority_from` or a rule sets `below_authority = true` and
/// `requires` lacks the program-status gate feature, or when a rule sets
/// `skip_state_update` and `requires` lacks the skip-state feature.
pub(super) fn manifest_covered(
    descriptor: &Table,
    manifest: Arc<Manifest>,
) -> Result<Arc<Manifest>, DefinitionError> {
    let requires = declared_requires(descriptor).unwrap_or_default();
    if manifest.uses_composer_fact() && !requires.contains(&COMPOSER_ABSENT_FEATURE) {
        return Err(DefinitionError::FeatureNotRequired {
            key: "detect_manifest",
            feature: COMPOSER_ABSENT_FEATURE,
        });
    }
    if manifest
        .program_status()
        .is_some_and(|program_status| program_status.stale_after().is_some())
        && !requires.contains(&PROGRAM_STATUS_STALENESS_FEATURE)
    {
        return Err(DefinitionError::FeatureNotRequired {
            key: "detect_manifest",
            feature: PROGRAM_STATUS_STALENESS_FEATURE,
        });
    }
    let uses_authority_gate = manifest.uses_below_authority()
        || manifest
            .program_status()
            .is_some_and(|program_status| program_status.authority_from().is_some());
    if uses_authority_gate && !requires.contains(&PROGRAM_STATUS_GATE_FEATURE) {
        return Err(DefinitionError::FeatureNotRequired {
            key: "detect_manifest",
            feature: PROGRAM_STATUS_GATE_FEATURE,
        });
    }
    if manifest.uses_skip_state() && !requires.contains(&SKIP_STATE_FEATURE) {
        return Err(DefinitionError::FeatureNotRequired {
            key: "detect_manifest",
            feature: SKIP_STATE_FEATURE,
        });
    }
    Ok(manifest)
}

/// Checks that every key a required feature makes mandatory is declared.
///
/// # Errors
///
/// [`DefinitionError::FeatureKeyMissing`] for the first listed feature whose
/// mandatory key the descriptor lacks.
pub(super) fn check_required_keys(descriptor: &Table) -> Result<(), DefinitionError> {
    let requires = declared_requires(descriptor).unwrap_or_default();
    match FEATURE_REQUIRED_KEYS
        .iter()
        .find(|(feature, key)| requires.contains(feature) && lookup(descriptor, key).is_none())
    {
        Some((feature, key)) => Err(DefinitionError::FeatureKeyMissing { key, feature }),
        None => Ok(()),
    }
}

/// The `requires` entries when the key is an array of strings.
fn declared_requires(descriptor: &Table) -> Option<Vec<&str>> {
    descriptor
        .get("requires")?
        .as_array()?
        .iter()
        .map(Value::as_str)
        .collect()
}

fn lookup<'a>(descriptor: &'a Table, path: &str) -> Option<&'a Value> {
    let mut parts = path.split('.');
    let mut current = descriptor.get(parts.next()?)?;
    for part in parts {
        current = current.as_table()?.get(part)?;
    }
    Some(current)
}

/// Why `table` is not an append-only continuation of `snapshot`, or `None`.
///
/// `snapshot` holds one `<id> <since>` row per line in table order. Every
/// snapshot row must still be present unchanged at the same position, and the
/// table must not hold a row the snapshot lacks, so each addition is a
/// deliberate edit of the snapshot.
#[cfg(test)]
fn snapshot_violation(table: &[RuntimeFeature], snapshot: &str) -> Option<String> {
    let rows: Vec<String> = table
        .iter()
        .map(|feature| format!("{} {}", feature.id, feature.since))
        .collect();
    let recorded: Vec<&str> = snapshot.lines().collect();
    for (index, line) in recorded.iter().enumerate() {
        if rows.get(index).map(String::as_str) != Some(*line) {
            return Some(format!(
                "snapshot row {index} `{line}` is removed or changed"
            ));
        }
    }
    rows.get(recorded.len())
        .map(|row| format!("table row `{row}` is not in the snapshot"))
}

/// Why `features` and `gates` are not a well-formed table, or `None`.
///
/// Ids must be feature ids and unique, `since` must be a semver version that
/// never decreases down the table, and every gate must name a listed feature.
/// `since` has no upper bound: a feature is recorded with the release that
/// ships it, which is later than the version of the tree that adds it.
#[cfg(test)]
fn table_violation(features: &[RuntimeFeature], gates: &[FeatureGate]) -> Option<String> {
    let mut previous: Option<semver::Version> = None;
    for (index, feature) in features.iter().enumerate() {
        if !is_feature_id(feature.id) {
            return Some(format!("row {index} `{}` is not a feature id", feature.id));
        }
        if features[..index]
            .iter()
            .any(|earlier| earlier.id == feature.id)
        {
            return Some(format!("row {index} `{}` is listed twice", feature.id));
        }
        let Ok(since) = semver::Version::parse(feature.since) else {
            return Some(format!("row {index} `{}` has no semver since", feature.id));
        };
        if previous.as_ref().is_some_and(|earlier| *earlier > since) {
            return Some(format!("row {index} `{}` has an earlier since", feature.id));
        }
        previous = Some(since);
    }
    gates
        .iter()
        .find(|gate| !features.iter().any(|feature| feature.id == gate.feature))
        .map(|gate| format!("gate for unlisted feature `{}`", gate.feature))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_table_is_well_formed() {
        assert_eq!(table_violation(RUNTIME_FEATURES, FEATURE_GATES), None);
    }

    #[test]
    fn table_guard_catches_malformed_duplicate_and_unordered_rows() {
        let row = |id, since| RuntimeFeature { id, since };
        let gate = |feature| FeatureGate {
            feature,
            rule: GateRule::Key("config_home"),
        };
        let ok = [row("a-v1", "0.38.0"), row("b-v1", "0.38.0")];
        assert_eq!(table_violation(&ok, &[gate("b-v1")]), None);
        assert!(table_violation(&[row("A-v1", "0.38.0")], &[]).is_some());
        assert!(table_violation(&[row("a", "0.38.0")], &[]).is_some());
        assert!(table_violation(&[row("a-v1", "0.38.0"), row("a-v1", "0.39.0")], &[]).is_some());
        assert!(table_violation(&[row("a-v1", "next")], &[]).is_some());
        assert!(table_violation(&[row("a-v1", "0.39.0"), row("b-v1", "0.38.0")], &[]).is_some());
        assert!(table_violation(&ok, &[gate("c-v1")]).is_some());
        // A feature of the unreleased next version is valid in this tree.
        assert_eq!(table_violation(&[row("a-v1", "99.0.0")], &[]), None);
    }

    #[test]
    fn production_table_equals_the_snapshot() {
        let snapshot = include_str!("fixtures/features.txt");
        assert_eq!(
            snapshot_violation(RUNTIME_FEATURES, snapshot),
            None,
            "edit fixtures/features.txt only to append a row"
        );
    }

    #[test]
    fn snapshot_guard_catches_removal_rename_and_unrecorded_rows() {
        let table = [
            RuntimeFeature {
                id: "a-v1",
                since: "0.38.0",
            },
            RuntimeFeature {
                id: "b-v1",
                since: "0.39.0",
            },
        ];
        assert_eq!(
            snapshot_violation(&table, "a-v1 0.38.0\nb-v1 0.39.0\n"),
            None
        );
        assert!(snapshot_violation(&table[..1], "a-v1 0.38.0\nb-v1 0.39.0\n").is_some());
        assert!(snapshot_violation(&table[1..], "a-v1 0.38.0\nb-v1 0.39.0\n").is_some());
        assert!(snapshot_violation(&table, "a-v1 0.38.0\nc-v1 0.39.0\n").is_some());
        assert!(snapshot_violation(&table, "a-v1 0.38.1\nb-v1 0.39.0\n").is_some());
        assert!(snapshot_violation(&table, "a-v1 0.38.0\n").is_some());
    }
}
