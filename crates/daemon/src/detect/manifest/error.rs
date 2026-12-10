use thiserror::Error;

#[derive(Debug, Error)]
pub enum ManifestError {
    #[error("failed to parse manifest TOML: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("manifest source is {size} bytes, max {max}")]
    SourceTooLarge { size: usize, max: usize },
    #[error("manifest contains {count} rules, max {max}")]
    TooManyRules { count: usize, max: usize },
    #[error("manifest contains {count} gates, max {max}")]
    TooManyGates { count: usize, max: usize },
    #[error("manifest contains {count} matchers, max {max}")]
    TooManyMatchers { count: usize, max: usize },
    #[error("manifest gate depth {depth} exceeds max {max}")]
    MaxDepthExceeded { depth: usize, max: usize },
    #[error("rule {rule_id:?} has invalid state {state:?}")]
    InvalidState { rule_id: String, state: String },
    #[error("rule {rule_id:?} has invalid region {region:?}")]
    InvalidRegion { rule_id: String, region: String },
    #[error("rule {rule_id:?} has no gate matchers")]
    MissingGate { rule_id: String },
    #[error("rule {rule_id:?} has invalid regex {pattern:?}: {source}")]
    InvalidRegex {
        rule_id: String,
        pattern: String,
        source: regex::Error,
    },
    #[error("rule {rule_id:?} has {kind:?} matcher of {len} bytes, max {max}")]
    MatcherTooLong {
        rule_id: String,
        kind: MatcherKind,
        len: usize,
        max: usize,
    },
    #[error("rule {rule_id:?} has empty {kind:?} matcher")]
    EmptyMatcher { rule_id: String, kind: MatcherKind },
    #[error("rule {rule_id:?} sets composer_absent to false; only true is accepted")]
    ComposerAbsentNotTrue { rule_id: String },
    #[error("[program_status] app {app:?} is not 1-32 characters of [A-Za-z0-9_.+-]")]
    InvalidProgramStatusApp { app: String },
    #[error("[program_status] authority_from {value:?} is not a MAJOR.MINOR.PATCH version")]
    InvalidProgramStatusAuthority { value: String },
    #[error("[program_status] stale_after_ms {value} is outside 1..=3600000 (milliseconds)")]
    InvalidProgramStatusStaleAfter { value: u64 },
    #[error("rule {rule_id:?} sets below_authority without [program_status] authority_from")]
    BelowAuthorityWithoutGate { rule_id: String },
    #[error("rule {rule_id:?} sets overrides_program_status without a [program_status] table")]
    OverrideWithoutProgramStatus { rule_id: String },
    #[error("rule {rule_id:?} sets {flag} together with {other}; a rule cannot both withhold and assert state")]
    ConflictingRuleFlags {
        rule_id: String,
        flag: &'static str,
        other: &'static str,
    },
}

impl ManifestError {
    /// A one-line description of the failure that quotes no manifest text.
    ///
    /// The variants' own `Display` quotes rule ids and patterns, and a TOML
    /// error quotes the offending source line, which can carry an owner secret
    /// such as an `[env]` entry. This names the kind of failure, its numbers
    /// and, for a TOML error, the line and column (the parser's message can quote a value or an unknown key). `source` is
    /// the text that failed to parse.
    #[must_use]
    pub(crate) fn diagnostic(&self, source: &str) -> String {
        match self {
            Self::Toml(error) => match error.span() {
                Some(span) => {
                    // The parser's own message can quote a value or an
                    // unknown key, so only the position is reported.
                    let head = source.get(..span.start).unwrap_or_default();
                    let line = head.matches('\n').count() + 1;
                    let column = head.rsplit('\n').next().map_or(0, |tail| tail.chars().count()) + 1;
                    format!("TOML error at line {line}, column {column}")
                }
                None => "TOML error at an unknown position".to_owned(),
            },
            Self::SourceTooLarge { .. }
            | Self::TooManyRules { .. }
            | Self::TooManyGates { .. }
            | Self::TooManyMatchers { .. }
            | Self::MaxDepthExceeded { .. }
            | Self::InvalidProgramStatusStaleAfter { .. } => self.to_string(),
            Self::InvalidState { .. } => "a rule has an invalid state".to_owned(),
            Self::InvalidRegion { .. } => "a rule has an invalid region".to_owned(),
            Self::MissingGate { .. } => "a rule has no gate matchers".to_owned(),
            Self::InvalidRegex { .. } => "a rule has an invalid regex".to_owned(),
            Self::MatcherTooLong { kind, len, max, .. } => {
                format!("a rule has a {kind:?} matcher of {len} bytes, max {max}")
            }
            Self::EmptyMatcher { kind, .. } => format!("a rule has an empty {kind:?} matcher"),
            Self::ComposerAbsentNotTrue { .. } => {
                "a rule sets composer_absent to false; only true is accepted".to_owned()
            }
            Self::InvalidProgramStatusApp { .. } => {
                "[program_status] app is not 1-32 characters of [A-Za-z0-9_.+-]".to_owned()
            }
            Self::InvalidProgramStatusAuthority { .. } => {
                "[program_status] authority_from is not a MAJOR.MINOR.PATCH version".to_owned()
            }
            Self::BelowAuthorityWithoutGate { .. } => {
                "a rule sets below_authority without [program_status] authority_from".to_owned()
            }
            Self::OverrideWithoutProgramStatus { .. } => {
                "a rule sets overrides_program_status without a [program_status] table".to_owned()
            }
            Self::ConflictingRuleFlags { flag, other, .. } => format!(
                "a rule sets {flag} together with {other}; a rule cannot both withhold and assert state"
            ),
        }
    }
}

/// Longest manifest parse diagnostic a refusal or a doctor check carries, in
/// bytes.
///
/// A manifest is host- or package-authored text and a TOML or regex error can
/// echo a source line, so the diagnostic is cut to keep one refusal or one
/// doctor line short.
pub(crate) const MAX_MANIFEST_DIAGNOSTIC_BYTES: usize = 512;

/// `text` cut to at most `max` bytes at a character boundary.
pub(crate) fn truncated(text: &str, max: usize) -> &str {
    let mut end = max.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// The diagnostic of a manifest parse failure, bounded for a refusal or a
/// doctor check.
pub(crate) fn bounded_diagnostic(text: &str) -> String {
    truncated(text, MAX_MANIFEST_DIAGNOSTIC_BYTES).to_owned()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatcherKind {
    Contains,
    Regex,
    LineRegex,
}
