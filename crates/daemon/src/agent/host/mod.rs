//! Data-driven agent runtime host: definitions, sources and the registry.
//!
//! A [`RuntimeRegistry`] resolves a protocol [`protocol::RuntimeId`] to an
//! immutable [`RuntimeDefinition`]. Definitions come from [`RuntimeSource`]s;
//! the [`BuiltinSource`] supplies the shell; local and third-party sources
//! cannot claim the reserved ids (the shell and the official aliases `codex`,
//! `claude` and `hermes`), while a catalog-authorized package is the only
//! source of an official alias.

mod agent_skill;
mod builtin;
mod checkout_trust;
mod claim;
mod commands;
mod config_home;
mod definition;
#[cfg(test)]
mod descriptor_keys;
mod features;
#[cfg(test)]
pub(crate) mod fixture;
mod folder_trust;
mod handle;
mod launch;
mod launch_env;
mod naming;
mod package;
mod placement;
mod registry;
mod sandbox;
mod setup;
mod source;
mod transcripts;
mod transfer;

pub use ::package::version_probe::{
    is_data_driven, LineTemplate, LineTemplateError, ProbeVersion, VersionAssessment,
    VersionProbePolicy, VersionRefusal, DATA_DRIVEN_PARSERS, MAX_PROBE_ARGS, SEMVER_LINE_PARSER_ID,
    SEMVER_PARSER_ID, SEMVER_PRERELEASE_LINE_PARSER_ID, SEMVER_REVISION_LINE_PARSER_ID,
};
pub use agent_skill::{AgentSkill, AgentSkillRoot};
pub use builtin::BuiltinSource;
pub use checkout_trust::{
    CheckoutTrust, MAX_CHECKOUT_TRUST_ARGS, MAX_CHECKOUT_TRUST_PATHS, MAX_CHECKOUT_TRUST_PATH_BYTES,
};
pub use claim::{decide_claim, is_reserved, Authority, ClaimRefusal, ServedBy};
pub use commands::{PackageDescriptor, MAX_PACKAGE_COMMANDS};
pub use config_home::{ConfigHome, HomeError};
pub use definition::{
    DefinitionError, DefinitionInvariant, DefinitionOrigin, DefinitionParts, HandlerId,
    InputReadiness, Integration, LaunchProgram, RuntimeDefinition, MAX_ARG_BYTES,
    MAX_DEFINITION_BYTES, MAX_LABEL_BYTES, MAX_LAUNCH_ARGS, SUPPORTED_RUNTIME_API,
    SUPPORTED_SCHEMA,
};
pub(crate) use features::runtime_feature_ids;
pub use folder_trust::{FolderTrust, TrustState, FOLDER_PLACEHOLDER};
pub use handle::{PackageReport, ReloadError, RuntimeHost};
#[cfg(test)]
pub(crate) use launch::check_pin;
pub(crate) use launch::{
    adopts, adopts_newer, honors_frozen_launch, launch_command, relaunch_pin,
    validate_launch_runtime, validate_launch_runtime_with_timeout_detailed, version_order,
    ProbeEnvironment, Spawn,
};
pub use launch_env::{
    DescriptorLaunchEnv, GLUED_ENDINGS, LAUNCH_ENV_VALUES, LOCATION_WORDS, MAX_LAUNCH_ENV_ENTRIES,
    REFUSED_NAMESPACES, SECRET_WORDS,
};
pub use naming::{NamingLaunchArgs, MAX_NAMING_TOKENS, SESSION_NAME_PLACEHOLDER};
pub(crate) use package::may_serve_reserved;
pub use package::{
    definition_from_archive, descriptor_from_archive, ContextDir, ContextError, PackageLoad,
    PackageRejection, PackageSource, PackageStore, RejectedPackage, RUNTIME_DESCRIPTOR_PATH,
};
pub use placement::{Placement, MAX_KEEP_LOCAL_TOKENS};
pub use pohunek_daemon_store::LaunchPin;
pub use pohunek_daemon_store::ProfileRevision;
pub use registry::{
    InventoryEntry, RegistryError, RuntimeRegistry, RuntimeSource, SourceTrust,
    RESERVED_RUNTIME_IDS,
};
pub use sandbox::{
    is_allowed_first_run_value, is_allowed_program_root, SandboxBase, SandboxFile, SandboxFirstRun,
    SandboxLoginRule, SandboxProgram, SandboxProposal, SandboxRecipe, SandboxRefused,
    ALLOWED_PLACEHOLDERS, HOME_TOOL_ROOTS, MAX_FIRST_RUN_VALUE_BYTES, MAX_SANDBOX_FILE_BYTES,
    PROGRAM_ROOTS, SANDBOX_RECIPE_FEATURE,
};
pub use source::LaunchSource;
pub(crate) use source::{ProfileInputs, RevisionKeys};
pub use transcripts::{
    HeadKeyPath, HeadPaths, TranscriptParser, Transcripts, CLINE_SESSION_PARSER_ID,
    JSONL_HEAD_V1_PARSER_ID, MAX_HEAD_PATH_KEYS, MAX_HEAD_PATH_KEY_BYTES, MAX_TRANSCRIPT_DEPTH,
    MAX_TRANSCRIPT_DIR_BYTES, MAX_TRANSCRIPT_DIR_COMPONENTS, MUSE_SESSION_PARSER_ID,
};
pub use transfer::{
    FolderLayout, Transfer, CWD_PLACEHOLDER, JSONL_FILE_V1_HANDLER_ID, REFERENCE_PLACEHOLDER,
    TIMESTAMP_PLACEHOLDER,
};

#[cfg(test)]
mod package_tests;
#[cfg(test)]
mod tests;
