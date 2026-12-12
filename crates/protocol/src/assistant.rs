//! Typed payloads for assistant-specific protocol methods.

use serde::{Deserialize, Serialize};

/// Parameters for `assistant.materialize`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "AssistantMaterializeParams.ts")
)]
pub struct AssistantMaterializeParams {
    /// Launch-metadata snapshot JSON to persist beside the materialized bundle.
    pub snapshot: String,
    /// Caller-chosen idempotency key: a repeat under the same key keeps the
    /// first snapshot and returns the same snapshot path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub request_id: Option<String>,
}

/// Result returned by `assistant.materialize`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "AssistantMaterializeResult.ts")
)]
pub struct AssistantMaterializeResult {
    /// Host-local path to the materialized assistant knowledge bundle.
    pub bundle_path: String,
    /// Host-local path to the persisted launch-metadata snapshot.
    pub snapshot_path: String,
    /// Version of the assistant context package that holds the bundle.
    pub version: String,
    /// Archive digest of the assistant context package.
    pub content_hash: String,
    /// Allowlisted concept metadata used by callers to build the assistant TOC.
    pub concepts: Vec<ConceptMeta>,
    /// Text of the assistant prompt contract (`assistant/system.md`) read from
    /// the bundle. Empty from a daemon that predates the package-based bundle.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub prompt_contract: String,
    /// The assistant package version the daemon's verified stored plugin
    /// index lists for this daemon's own core version and platform, so the
    /// launch note is answered from the host that serves the launch. Absent
    /// from a daemon that predates the listing; an older client ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub listed: Option<AssistantListing>,
}

/// What the serving daemon's verified stored plugin index lists for the
/// assistant package on its own core version and platform.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "AssistantListing.ts"))]
#[serde(untagged)]
pub enum AssistantListing {
    /// The listed version: the highest admitted entry for this core and
    /// platform.
    Version {
        /// The listed package version.
        version: String,
    },
    /// No listing could be produced; the cause says why, so a caller never
    /// has to guess whether a missing note means "current" or "unknown".
    Unavailable {
        /// Why no version is listed.
        unavailable: AssistantListingUnavailable,
    },
}

impl AssistantListing {
    /// The listed version, when the daemon could list one.
    #[must_use]
    pub fn version(&self) -> Option<&str> {
        match self {
            Self::Version { version } => Some(version),
            Self::Unavailable { .. } => None,
        }
    }
}

/// Why the serving daemon produced no [`AssistantListing::Version`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "AssistantListingUnavailable.ts")
)]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum AssistantListingUnavailable {
    /// The daemon holds no stored schema 2 plugin index document.
    NoStoredIndex,
    /// The stored index document has expired (`expires_at` has passed).
    Expired,
    /// The stored index document does not verify (signature, revocations,
    /// freshness window, channel or persisted state).
    Unverified,
    /// The verified index lists no assistant entry at all.
    NotListed,
    /// The verified index lists assistant entries, but none this core
    /// version can use.
    NotListedForCore,
    /// Entries admit this core version but none lists this platform.
    NotListedForPlatform,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(AssistantListingUnavailable);

/// Package id of the assistant context package that `assistant.materialize`
/// resolves on the daemon host.
pub const ASSISTANT_CONTEXT_PACKAGE_ID: &str = "pohunek.context.assistant";

/// Public-safe concept metadata exposed through the protocol.
///
/// This mirrors the allowlisted knowledge bundle index fields without depending
/// on the knowledge crate, keeping the protocol contract self-contained.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ConceptMeta.ts"))]
pub struct ConceptMeta {
    /// Concept type from the knowledge frontmatter.
    #[serde(rename = "type")]
    pub r#type: ConceptType,
    /// Stable concept id.
    pub id: String,
    /// Human-readable concept title.
    pub title: String,
    /// Short concept description.
    pub description: String,
    /// Assistant intents this concept can support.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_known_intents"
    )]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub intents: Option<Vec<ConceptIntent>>,
    /// First Pohunek version this concept applies to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub since: Option<String>,
    /// Last Pohunek version where this concept changed materially.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub changed_in: Option<Vec<String>>,
    /// Whether the concept is deprecated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub deprecated: Option<ConceptDeprecation>,
}

/// Decodes `intents`, dropping every intent a newer daemon sent that this build
/// does not know.
fn deserialize_known_intents<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<ConceptIntent>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let intents = Option::<Vec<ConceptIntent>>::deserialize(deserializer)?;
    Ok(intents.map(|intents| {
        intents
            .into_iter()
            .filter(|intent| *intent != ConceptIntent::Unknown)
            .collect()
    }))
}

/// Protocol-local copy of the knowledge concept type enum.
///
/// Mirrors `knowledge::ConceptType`; the two are bridged in the knowledge
/// crate's `protocol_conversions.rs` and guarded by a parity test.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ConceptType.ts"))]
#[serde(rename_all = "PascalCase", remote = "Self")]
pub enum ConceptType {
    /// General explanatory concept.
    Concept,
    /// Step-by-step how-to guide.
    Guide,
    /// Operational runbook.
    Runbook,
    /// Troubleshooting reference.
    Troubleshooting,
    /// Safety policy the assistant must enforce.
    SafetyPolicy,
    /// Documentation for a CLI command.
    CliCommand,
    /// Documentation for a configuration option.
    ConfigReference,
    /// Documentation for a protocol method.
    ProtocolMethod,
    /// Documentation for a protocol event.
    ProtocolEvent,
    /// Asset used during environment setup.
    SetupAsset,
    /// Reusable prompt template.
    PromptTemplate,
    /// Mapping from concepts to their source material.
    SourceMap,
    /// Template for live snapshot content.
    SnapshotTemplate,
    /// Release note entry.
    ReleaseNote,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(ConceptType);

/// Protocol-local copy of assistant intent names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ConceptIntent.ts"))]
#[serde(rename_all = "kebab-case", remote = "Self")]
pub enum ConceptIntent {
    Setup,
    Project,
    Update,
    Debug,
    Help,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(ConceptIntent);

/// Deprecation metadata exposed for concepts that describe retired behavior.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ConceptDeprecation.ts"))]
#[serde(untagged)]
pub enum ConceptDeprecation {
    Version(String),
    Details {
        version: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        successor: Option<String>,
    },
}
