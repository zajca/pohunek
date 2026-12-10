//! Failures while loading, validating, writing, or verifying `service.toml`.

use std::io;
use std::path::PathBuf;

use pohunek_platform::filesystem::{AtomicReplaceError, FsError};

use crate::SCHEMA_VERSION;

// Rust guideline compliant 2026-10-12

/// A failure while handling the service configuration.
///
/// Validation variants name the TOML key (`section.key`) they reject so the
/// operator can fix the file without reading source code. They never store a
/// rejected string value: a hand-edited owner-private file may hold anything,
/// and both `Display` and `Debug` reach journald and error envelopes. The key,
/// the entry position, the reason, and the byte length locate the mistake.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ConfigError {
    /// The configuration file path is relative, unnormalized, or has no file name.
    #[error("service config path must be an absolute normalized file path: {}", path.display())]
    ConfigPath {
        /// The rejected path.
        path: PathBuf,
    },
    /// The file or its directory is not owner-private, not owned by the
    /// effective user, a symlink, or not a regular file.
    #[error("service config {} is not a trusted owner-private file: {source}", path.display())]
    Untrusted {
        /// The configuration file path.
        path: PathBuf,
        /// The trusted-filesystem check that failed.
        #[source]
        source: FsError,
    },
    /// The file exceeds [`MAX_CONFIG_BYTES`](crate::MAX_CONFIG_BYTES).
    #[error("service config {} exceeds the {max_bytes}-byte limit", path.display())]
    TooLarge {
        /// The configuration file path.
        path: PathBuf,
        /// The accepted maximum.
        max_bytes: usize,
    },
    /// The file or its directory could not be opened or read.
    #[error("failed to read service config {}: {source}", path.display())]
    Io {
        /// The configuration file path.
        path: PathBuf,
        /// The filesystem failure.
        #[source]
        source: FsError,
    },
    /// The file could not be atomically replaced.
    ///
    /// [`AtomicReplaceError::CommittedDurabilityUncertain`] means the new
    /// contents are already in place and only the directory sync failed.
    #[error("failed to write service config {}: {source}", path.display())]
    Write {
        /// The configuration file path.
        path: PathBuf,
        /// The replacement failure.
        #[source]
        source: AtomicReplaceError,
    },
    /// The file is not UTF-8 TOML matching the schema.
    ///
    /// `message` is a sanitized parser diagnostic: the parser's message text
    /// with any argument values it quoted replaced by a fixed placeholder,
    /// plus the error position as a line and column. It never quotes source
    /// text, so a hand-edited file cannot print its contents — such as an
    /// unknown `token = "…"` key's value — into journald or an error envelope.
    ///
    /// The schema holds identifiers, paths, versions, and numbers, so naming
    /// the rejected key remains safe.
    #[error("service config {} is invalid: {message}", path.display())]
    Parse {
        /// The configuration file path.
        path: PathBuf,
        /// The parser diagnostic, naming the missing, unknown, or mistyped key.
        message: String,
    },
    /// `schema_version` is not [`SCHEMA_VERSION`] for a normal service load.
    #[error(
        "service config schema_version {found} is unsupported; expected {SCHEMA_VERSION}; \
         use `pohunek service upgrade` for a supported previous installation, or \
         run `pohunek service uninstall` with the version that wrote it and \
         `pohunek service install` with this version"
    )]
    UnsupportedSchema {
        /// The recorded schema version.
        found: i64,
    },
    /// A path key is not an absolute normalized UTF-8 path.
    #[error(
        "service config key {key} must be an absolute normalized UTF-8 path without NUL bytes \
         of at most {max_bytes} bytes; the recorded {length}-byte value {reason}"
    )]
    InvalidPath {
        /// The rejected key.
        key: &'static str,
        /// Byte length of the rejected path.
        length: usize,
        /// Why the path was rejected.
        reason: &'static str,
        /// The accepted maximum path length.
        max_bytes: usize,
    },
    /// `active_version` is not a safe install version directory name.
    #[error(
        "service config key active_version must be one path component of ASCII letters, digits, \
         `.`, `+`, or `-`, other than `.` and `..`, of at most {max_bytes} bytes; \
         the recorded value has {length} bytes"
    )]
    InvalidVersion {
        /// Byte length of the rejected version.
        length: usize,
        /// The accepted maximum version length.
        max_bytes: usize,
    },
    /// `namespace.uid` is the reserved `(uid_t)-1` value.
    #[error("service config key namespace.uid {uid} is not a valid user id")]
    InvalidUid {
        /// The rejected user id.
        uid: u32,
    },
    /// A numeric key is outside its accepted range.
    #[error("service config key {key} = {value} is outside {min}..={max}")]
    OutOfRange {
        /// The rejected key.
        key: &'static str,
        /// The rejected value, saturated to `u64::MAX`.
        value: u64,
        /// The smallest accepted value.
        min: u64,
        /// The largest accepted value.
        max: u64,
    },
    /// `waits.turn_default_ms` exceeds the `waits.turn_max_ms` ceiling.
    #[error(
        "service config key waits.turn_default_ms = {default_ms} exceeds \
         waits.turn_max_ms = {max_ms}; the default turn wait must not exceed its ceiling"
    )]
    WaitDefaultAboveMax {
        /// The recorded default in milliseconds.
        default_ms: u64,
        /// The recorded ceiling in milliseconds.
        max_ms: u64,
    },
    /// A `[memory_bounds]` value is not a byte count or a percentage of RAM.
    ///
    /// The value is not echoed: a hand-edited file may hold a secret there.
    #[error(
        "service config key {key} must be a byte count with an optional K, M, G or T suffix \
         (base 1024) or a percentage of physical memory from 1% to 100%: {reason}"
    )]
    InvalidMemoryBound {
        /// The rejected key.
        key: &'static str,
        /// Why the value was rejected.
        reason: &'static str,
    },
    /// A `[memory_bounds]` value is below the smallest bound a session can run in.
    #[error("service config key {key} is below the {min_bytes}-byte minimum memory bound")]
    MemoryBoundTooSmall {
        /// The rejected key.
        key: &'static str,
        /// The smallest accepted byte count.
        min_bytes: u64,
    },
    /// Two related `[memory_bounds]` or `[memory_watch]` values contradict each other.
    #[error("service config key {key} conflicts with {limit}; see the documented ordering")]
    InconsistentMemorySettings {
        /// The key that breaks the ordering.
        key: &'static str,
        /// The key it is ordered against.
        limit: &'static str,
    },
    /// A duration cannot be recorded as whole milliseconds.
    #[error("service config key {key} must be a whole number of milliseconds")]
    Precision {
        /// The rejected key.
        key: &'static str,
    },
    /// A duration is not a whole number of seconds, the kernel's granularity.
    #[error("service config key {key} must be a whole number of seconds")]
    WholeSeconds {
        /// The rejected key.
        key: &'static str,
    },
    /// The environment allowlist is empty or too long.
    #[error("service config key environment.allowlist has {count} entries; expected 1..={max}")]
    AllowlistSize {
        /// The recorded entry count.
        count: usize,
        /// The accepted maximum.
        max: usize,
    },
    /// An environment allowlist entry is not a name or a trailing-`*` prefix.
    #[error(
        "service config key environment.allowlist entry {index} ({length} bytes) is invalid: \
         {reason}"
    )]
    InvalidPattern {
        /// Zero-based position of the rejected entry.
        index: usize,
        /// Byte length of the rejected entry.
        length: usize,
        /// Why the pattern was rejected.
        reason: &'static str,
    },
    /// An environment allowlist entry appears more than once.
    #[error(
        "service config key environment.allowlist entry {index} repeats entry {first}; \
         list each pattern once"
    )]
    DuplicatePattern {
        /// Zero-based position of the repeated entry.
        index: usize,
        /// Zero-based position of its first occurrence.
        first: usize,
    },
    /// `hooks.required` names a string that is not a lifecycle hook event.
    ///
    /// The entry is not echoed: a hand-edited file may hold a secret there.
    #[error(
        "service config key hooks.required entry {index} is not a hook event; \
         the events are pre-create, post-create, pre-remove, post-remove, \
         session-start, session-stop and agent-state"
    )]
    InvalidHookEvent {
        /// Zero-based position of the rejected entry.
        index: usize,
    },
    /// `hooks.required` names a hook event this release cannot require.
    #[error(
        "service config key hooks.required entry {index} ({event}) cannot be required in \
         this release; only post-create can"
    )]
    UnsupportedRequiredHook {
        /// Zero-based position of the rejected entry.
        index: usize,
        /// The known event the entry names.
        event: &'static str,
    },
    /// A hook event appears more than once in `hooks.required`.
    #[error(
        "service config key hooks.required entry {index} repeats entry {first}; \
         list each event once"
    )]
    DuplicateRequiredHook {
        /// Zero-based position of the repeated entry.
        index: usize,
        /// Zero-based position of its first occurrence.
        first: usize,
    },
    /// A `checkout_trust.trusted_repositories` entry is not a GitHub `owner/repo`.
    #[error(
        "service config key checkout_trust.trusted_repositories entry {index} is not a GitHub \
         owner/repo name"
    )]
    InvalidTrustedRepository {
        /// Zero-based position of the rejected entry.
        index: usize,
    },
    /// `checkout_trust.trusted_repositories` lists a repository twice.
    #[error(
        "service config key checkout_trust.trusted_repositories entry {index} repeats entry \
         {first}; list each repository once"
    )]
    DuplicateTrustedRepository {
        /// Zero-based position of the repeated entry.
        index: usize,
        /// Zero-based position of its first occurrence.
        first: usize,
    },
    /// `checkout_trust.trusted_repositories` lists more than the allowed entries.
    #[error(
        "service config key checkout_trust.trusted_repositories lists more than {max} entries"
    )]
    TooManyTrustedRepositories {
        /// The most entries the list may hold.
        max: usize,
    },
    /// `environment.search_path` holds an entry or value the job `PATH` cannot carry.
    #[error("service config key environment.search_path is invalid: {detail}")]
    InvalidSearchPath {
        /// The validation failure; never contains a recorded path.
        detail: String,
    },
    /// An installation root could not be canonicalized for verification.
    #[error("failed to canonicalize {key} {}: {source}", path.display())]
    Canonicalize {
        /// The namespace key the root is compared with.
        key: &'static str,
        /// The root that could not be resolved.
        path: PathBuf,
        /// The operating-system failure.
        #[source]
        source: io::Error,
    },
    /// The running installation differs from the recorded namespace inputs.
    #[error(
        "service config records {key} = {recorded}, but this process runs with {actual}; \
         it belongs to a different installation"
    )]
    NamespaceMismatch {
        /// The mismatching namespace key.
        key: &'static str,
        /// The recorded value.
        recorded: String,
        /// The value of the running installation.
        actual: String,
    },
}
