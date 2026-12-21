//! Supported-version policy of the data-driven version probe.
//!
//! The daemon's launch gate and the CLI's Hermes integration gate read a
//! runtime's version output through this one grammar, from the `version_probe`
//! declaration of the runtime package descriptor ([`VersionProbeDeclaration`]).
//!
//! A runtime descriptor that names the [`SEMVER_PARSER_ID`],
//! [`SEMVER_LINE_PARSER_ID`], [`SEMVER_REVISION_LINE_PARSER_ID`] or
//! [`SEMVER_PRERELEASE_LINE_PARSER_ID`] parser declares the probe arguments and
//! the release range the runtime is supported for, so a package update can move
//! the range without a daemon release. The range is half-open, `[min, below)`,
//! or open-ended, `[min, ..)`, when the descriptor omits `below` (runtime
//! feature `version-probe-open-range-v1`).
//!
//! `semver-v1` reads a first output line that is exactly one release,
//! `MAJOR.MINOR.PATCH`. `semver-line-v1` reads a first output line of the shape
//! the descriptor's `line` template declares (see [`LineTemplate`]), which
//! covers the official runtimes: `codex-cli 0.160.0`, `2.1.289 (Claude Code)`
//! and `Hermes Agent v0.20.0 (2026.8.3)`. Both grammars take the release as a
//! bare numeric triple: a build suffix is not a release, and a pre-release is
//! only read by the parser that declares it, so a line carrying one is an
//! unsupported runtime.
//! `semver-revision-line-v1` reads the same templates but its release token is
//! `MAJOR.MINOR.PATCH-R<n>[.<m>]`, a numeric revision that orders after the
//! triple (an absent revision part is 0, so `1.4.13` equals `1.4.13-R0`), and
//! its `min` and `below` accept both forms. `semver-prerelease-line-v1` reads
//! the same templates with a semver pre-release token,
//! `MAJOR.MINOR.PATCH-<prerelease>` (`codex-cli 0.171.0-alpha.13.2`), ordered
//! the way semver orders it: a pre-release precedes the release it leads to.
//! Its `min` and `below` are releases, so `0.164.0-alpha.1` is below
//! `min = "0.164.0"` while `0.171.0-alpha.13.2` is inside `[0.164.0, 1.0.0)`
//! and `1.0.0-alpha.1` is not, because it leads to the first unsupported
//! release. Anything unreadable is an unsupported runtime.
//!
//! `below` means the highest tested release, not the highest allowed one: a
//! bounded range admits one forward-compatible class beyond it (see
//! [`VersionProbePolicy::assess`]): a release at or beyond `below` in the same
//! major as `min` launches untested, so a newer agent CLI minor never strands
//! a host until its runtime package is republished (#2917). Below `min`, a
//! different major than `min`, and a pre-release of `below` stay refused, as
//! does an exact release the descriptor denies (`deny`).

// Rust guideline compliant 2026-12-12

use std::fmt;

use serde::Deserialize;

/// Parser id of the data-driven version probe.
pub const SEMVER_PARSER_ID: &str = "semver-v1";

/// Parser id of the data-driven version probe whose first output line follows
/// a declared [`LineTemplate`].
pub const SEMVER_LINE_PARSER_ID: &str = "semver-line-v1";

/// Parser id of the data-driven version probe whose first output line follows
/// a declared [`LineTemplate`] and whose release carries a numeric revision,
/// `MAJOR.MINOR.PATCH-R<n>[.<m>]`.
pub const SEMVER_REVISION_LINE_PARSER_ID: &str = "semver-revision-line-v1";

/// Parser id of the data-driven version probe whose first output line follows
/// a declared [`LineTemplate`] and whose release carries a semver pre-release
/// suffix, `MAJOR.MINOR.PATCH-<prerelease>`.
pub const SEMVER_PRERELEASE_LINE_PARSER_ID: &str = "semver-prerelease-line-v1";

/// Every data-driven version-probe parser id this build compiles in: the one
/// source of truth the descriptor validator, the probe runner and the
/// descriptor key-set guard all read, so the compiled domain cannot drift
/// from the validated domain (#2840).
pub const DATA_DRIVEN_PARSERS: [&str; 4] = [
    SEMVER_PARSER_ID,
    SEMVER_LINE_PARSER_ID,
    SEMVER_REVISION_LINE_PARSER_ID,
    SEMVER_PRERELEASE_LINE_PARSER_ID,
];

/// Whether `parser` names one of the [`DATA_DRIVEN_PARSERS`]: a parser whose
/// probe a descriptor drives with its own arguments and version range.
#[must_use]
pub fn is_data_driven(parser: &str) -> bool {
    DATA_DRIVEN_PARSERS.contains(&parser)
}

/// Marker between the release triple and its revision.
const REVISION_MARKER: &str = "-R";

/// Marker between the release triple and its pre-release suffix.
const PRERELEASE_MARKER: char = '-';

/// Maximum size of one probe argument, in bytes.
///
/// The same bound the daemon applies to every launch argument; a probe
/// argument is passed to the runtime program like one.
pub const MAX_PROBE_ARG_BYTES: usize = 1024;

/// Why a `version_probe` declaration is not a valid policy.
///
/// `field` is the descriptor field path, `reason` a static description; neither
/// reflects descriptor text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{field} {reason}")]
pub struct VersionProbeError {
    /// The offending descriptor field, such as `runtime.version_probe.min`.
    pub field: &'static str,
    /// Why the field is invalid.
    pub reason: &'static str,
}

/// The `[runtime] version_probe` table of a runtime package descriptor.
///
/// Presence rules between the parser and the policy fields are the
/// descriptor validator's concern; [`Self::policy`] only builds the policy the
/// fields declare.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VersionProbeDeclaration {
    /// Parser id, such as [`SEMVER_LINE_PARSER_ID`].
    pub parser: String,
    /// Probe argv; the data-driven parsers only.
    #[serde(default)]
    pub args: Option<Vec<String>>,
    /// Lowest supported release, inclusive; the data-driven parsers only.
    #[serde(default)]
    pub min: Option<String>,
    /// Highest tested release; the data-driven parsers only. Absent means
    /// the range has no upper bound and every release at or above `min` is
    /// supported. A bounded range's forward-compatible class is defined by
    /// `min`'s major (see [`VersionProbePolicy::assess`]).
    #[serde(default)]
    pub below: Option<String>,
    /// Exact releases known to be broken; the data-driven parsers only. An
    /// exact-version refusal, never an upper bound: it refuses the named
    /// releases only. Absent means nothing is denied. Requires the runtime
    /// feature `version-probe-deny-list-v1`.
    #[serde(default)]
    pub deny: Option<Vec<String>>,
    /// Output template; the data-driven parsers without a bare first line.
    #[serde(default)]
    pub line: Option<String>,
}

impl VersionProbeDeclaration {
    /// The declared policy, `None` when the declaration carries no policy
    /// fields.
    ///
    /// # Errors
    ///
    /// Returns a [`VersionProbeError`] when `args` and `min` are not declared
    /// together or `below`/`deny` is declared without them, or when the
    /// [`VersionProbePolicy`] constructors reject the fields.
    pub fn policy(&self) -> Result<Option<VersionProbePolicy>, VersionProbeError> {
        let suffix = TokenSuffix::of(&self.parser);
        match (&self.args, &self.min, &self.below, &self.deny, &self.line) {
            (None, None, None, None, None) => Ok(None),
            (Some(args), Some(min), below, deny, line) => {
                VersionProbePolicy::build(args.clone(), min, below.as_deref(), suffix)
                    .and_then(|policy| {
                        let entries: Vec<&str> = deny
                            .as_deref()
                            .unwrap_or(&[])
                            .iter()
                            .map(String::as_str)
                            .collect();
                        policy.with_deny(&entries, suffix)
                    })
                    .and_then(|policy| match line {
                        Some(line) => policy.with_template(line, suffix),
                        None => Ok(policy),
                    })
                    .map(Some)
            }
            _ => Err(VersionProbeError {
                field: "runtime.version_probe",
                reason: "args and min are declared together",
            }),
        }
    }
}

/// Shape a `min` or `below` bound of the bare and pre-release grammars must
/// have.
const BARE_SHAPE: &str = "must be MAJOR.MINOR.PATCH";

/// Shape a `min` or `below` bound of the revision grammar must have.
const REVISION_SHAPE: &str = "must be MAJOR.MINOR.PATCH or MAJOR.MINOR.PATCH-R<n>[.<m>]";

/// Shape a `min` or `below` bound of the pre-release grammar must have: the
/// bounds are releases, so the range never starts or ends inside one release's
/// pre-release line.
const PRERELEASE_SHAPE: &str = "must be MAJOR.MINOR.PATCH, not a pre-release";

/// Which suffix a release token of a parser may carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenSuffix {
    /// None: the token is a bare `MAJOR.MINOR.PATCH` release.
    Release,
    /// A numeric `-R<n>[.<m>]` revision.
    Revision,
    /// A semver `-<prerelease>` suffix.
    Prerelease,
}

impl TokenSuffix {
    /// The suffix the parser id declares; an id outside [`DATA_DRIVEN_PARSERS`]
    /// reads a bare release, which the descriptor validator refuses.
    fn of(parser: &str) -> Self {
        match parser {
            SEMVER_REVISION_LINE_PARSER_ID => Self::Revision,
            SEMVER_PRERELEASE_LINE_PARSER_ID => Self::Prerelease,
            _ => Self::Release,
        }
    }

    /// Parses one `min` or `below` bound.
    ///
    /// The pre-release grammar's bounds are releases: the range never starts or
    /// ends inside one release's pre-release line, so `0.164.0-alpha.1` is not a
    /// lower bound.
    fn parse_bound(self, value: &str) -> Option<ProbeVersion> {
        match self {
            Self::Release | Self::Prerelease => ProbeVersion::parse(value),
            Self::Revision => ProbeVersion::parse_revision(value),
        }
    }

    /// The `min` and `below` shape this grammar accepts.
    fn shape(self) -> &'static str {
        match self {
            Self::Release => BARE_SHAPE,
            Self::Revision => REVISION_SHAPE,
            Self::Prerelease => PRERELEASE_SHAPE,
        }
    }

    /// The output grammar whose single release token carries this suffix.
    fn grammar(self, template: LineTemplate) -> OutputGrammar {
        match self {
            Self::Release => OutputGrammar::Line(template),
            Self::Revision => OutputGrammar::RevisionLine(template),
            Self::Prerelease => OutputGrammar::PrereleaseLine(template),
        }
    }
}

/// Maximum number of probe arguments.
///
/// A probe asks for a version (`--version`, or a subcommand and a flag); a
/// longer argv is a descriptor that does something else.
pub const MAX_PROBE_ARGS: usize = 4;

/// Maximum number of exact releases a `deny` list may name.
///
/// A deny list marks known-broken releases; a longer list is a range in
/// disguise, which `below` already expresses as "highest tested".
const MAX_DENY_ENTRIES: usize = 16;

/// Maximum accepted length of a version string, in bytes.
///
/// Probe output is untrusted; the bound keeps parsing work and the reported
/// inventory string small. Real releases are under 16 bytes.
const MAX_VERSION_BYTES: usize = 64;

/// Maximum length of a `line` template, in bytes.
///
/// A template is a short literal frame around one release; a longer one is a
/// descriptor that matches something other than a version banner.
const MAX_LINE_TEMPLATE_BYTES: usize = 128;

/// Maximum length of the first output line a [`LineTemplate`] reads, in bytes.
///
/// Real banners are under 64 bytes. The bound keeps the match work and the
/// annotation a runtime can smuggle into the inventory small.
const MAX_OUTPUT_LINE_BYTES: usize = 256;

/// Placeholder of a `line` template that stands for the release.
const VERSION_PLACEHOLDER: &str = "{version}";

/// Trailing placeholder of a `line` template that stands for the rest of the
/// line after one separating space.
const ANNOTATION_PLACEHOLDER: &str = "{annotation}";

/// A `MAJOR.MINOR.PATCH` release, optionally followed by a numeric
/// `-R<n>[.<m>]` revision or a semver `-<prerelease>` suffix.
///
/// Components compare numerically, so `1.10.0` is newer than `1.9.0`. An absent
/// revision part compares as 0, so `1.4.13` equals `1.4.13-R0` and `1.4.13-R2`
/// equals `1.4.13-R2.0`; a revision orders after the release it follows, and a
/// pre-release before the release it leads to, the way semver orders it. A
/// version carries at most one suffix; [`fmt::Display`] prints the form that
/// was parsed.
#[derive(Debug, Clone)]
pub struct ProbeVersion {
    major: u64,
    minor: u64,
    patch: u64,
    suffix: Suffix,
}

/// The part of a [`ProbeVersion`] that follows its patch number.
#[derive(Debug, Clone)]
enum Suffix {
    /// Nothing: the version is a release.
    Release,
    /// `-R<n>` or `-R<n>.<m>`: a numeric revision of the release.
    Revision(Revision),
    /// `-<prerelease>`: semver pre-release identifiers.
    Prerelease(String),
}

/// The `-R<n>[.<m>]` part of a [`ProbeVersion`].
///
/// Both numbers are `u32`, which keeps a [`VersionRefusal`] small enough to
/// return by value; a real revision counts releases of one version.
#[derive(Debug, Clone, Copy)]
struct Revision {
    number: u32,
    sub: Option<u32>,
}

impl ProbeVersion {
    /// Parses exactly `MAJOR.MINOR.PATCH`: ASCII digits only, no leading
    /// zeros, no sign, no pre-release or build suffix.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        if value.is_empty() || value.len() > MAX_VERSION_BYTES {
            return None;
        }
        let mut parts = value.split('.');
        let version = Self {
            major: canonical_component(parts.next()?)?,
            minor: canonical_component(parts.next()?)?,
            patch: canonical_component(parts.next()?)?,
            suffix: Suffix::Release,
        };
        parts.next().is_none().then_some(version)
    }

    /// Parses `MAJOR.MINOR.PATCH` optionally followed by `-R<n>` or
    /// `-R<n>.<m>`, with the digit rules of [`Self::parse`] for every number.
    #[must_use]
    pub fn parse_revision(value: &str) -> Option<Self> {
        let Some((release, revision)) = value.split_once(REVISION_MARKER) else {
            return Self::parse(value);
        };
        if value.len() > MAX_VERSION_BYTES {
            return None;
        }
        let mut numbers = revision.split('.');
        let number = u32::try_from(canonical_component(numbers.next()?)?).ok()?;
        let sub = match numbers.next() {
            Some(text) => Some(u32::try_from(canonical_component(text)?).ok()?),
            None => None,
        };
        if numbers.next().is_some() {
            return None;
        }
        Some(Self {
            suffix: Suffix::Revision(Revision { number, sub }),
            ..Self::parse(release)?
        })
    }

    /// Parses `MAJOR.MINOR.PATCH` optionally followed by `-<prerelease>`, the
    /// suffix a build channel carries.
    ///
    /// The pre-release is dot-separated identifiers of ASCII alphanumerics and
    /// `-`, none empty, and a numeric identifier without a leading zero;
    /// `0.171.0-alpha.13.2` is valid, `0.171.0-alpha..2` and
    /// `0.171.0-alpha.02` are not. Build metadata (`0.171.0+build`) is not a
    /// release and is refused.
    #[must_use]
    pub fn parse_prerelease(value: &str) -> Option<Self> {
        if value.is_empty() || value.len() > MAX_VERSION_BYTES {
            return None;
        }
        let Some((release, prerelease)) = value.split_once(PRERELEASE_MARKER) else {
            return Self::parse(value);
        };
        let version = Self::parse(release)?;
        prerelease_valid(prerelease).then(|| Self {
            suffix: Suffix::Prerelease(prerelease.to_owned()),
            ..version
        })
    }

    /// This release without its revision or pre-release suffix.
    #[must_use]
    pub fn release(&self) -> Self {
        Self {
            major: self.major,
            minor: self.minor,
            patch: self.patch,
            suffix: Suffix::Release,
        }
    }

    /// The major component of this release.
    #[must_use]
    pub const fn major(&self) -> u64 {
        self.major
    }

    /// The semver pre-release suffix, without its `-` marker.
    #[must_use]
    pub fn prerelease(&self) -> Option<&str> {
        match &self.suffix {
            Suffix::Prerelease(prerelease) => Some(prerelease),
            Suffix::Release | Suffix::Revision(_) => None,
        }
    }
}

/// Length of the pre-release text at the start of `text`: the bytes an
/// identifier may hold, plus the `.` and `-` bytes between and inside them, up
/// to the first byte that ends the token.
fn prerelease_end(text: &str) -> usize {
    text.bytes()
        .position(|byte| !(byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-'))
        .unwrap_or(text.len())
}

/// Whether `text` is a semver pre-release: dot-separated identifiers of ASCII
/// alphanumerics and `-`, none empty, a numeric one without a leading zero.
fn prerelease_valid(text: &str) -> bool {
    !text.is_empty()
        && text.split('.').all(|identifier| {
            !identifier.is_empty()
                && identifier
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                && !(is_numeric(identifier) && identifier.len() > 1 && identifier.starts_with('0'))
        })
}

/// Whether `identifier` holds only ASCII digits.
///
/// A semver numeric identifier has no leading zero, so no identifier this
/// module accepts is empty; the empty string answering `true` is unused.
fn is_numeric(identifier: &str) -> bool {
    identifier.bytes().all(|byte| byte.is_ascii_digit())
}

/// Semver pre-release order: identifier by identifier, a numeric identifier
/// below an alphanumeric one, and a prefix below what extends it.
fn prerelease_order(left: &str, right: &str) -> std::cmp::Ordering {
    let mut left = left.split('.');
    let mut right = right.split('.');
    loop {
        match (left.next(), right.next()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(left), Some(right)) => match identifier_order(left, right) {
                std::cmp::Ordering::Equal => {}
                order => return order,
            },
        }
    }
}

/// Order of one pre-release identifier: numeric identifiers compare as
/// numbers, alphanumeric ones as ASCII text, and a number is below text.
fn identifier_order(left: &str, right: &str) -> std::cmp::Ordering {
    match (is_numeric(left), is_numeric(right)) {
        // No leading zeros, so the length decides first and the comparison
        // never parses a number that may not fit.
        (true, true) => (left.len(), left).cmp(&(right.len(), right)),
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        (false, false) => left.cmp(right),
    }
}

/// Order of two suffixes of the same release: a pre-release precedes the
/// release, a revision follows it, and a release equals `-R0`.
fn suffix_order(left: &Suffix, right: &Suffix) -> std::cmp::Ordering {
    match (left, right) {
        (Suffix::Prerelease(left), Suffix::Prerelease(right)) => prerelease_order(left, right),
        (Suffix::Prerelease(_), _) => std::cmp::Ordering::Less,
        (_, Suffix::Prerelease(_)) => std::cmp::Ordering::Greater,
        (left, right) => revision_key(left).cmp(&revision_key(right)),
    }
}

/// The revision numbers of a suffix with absent parts as 0, so a release and
/// `-R0` share a key.
fn revision_key(suffix: &Suffix) -> (u64, u64) {
    match suffix {
        Suffix::Revision(revision) => (
            u64::from(revision.number),
            u64::from(revision.sub.unwrap_or(0)),
        ),
        Suffix::Release | Suffix::Prerelease(_) => (0, 0),
    }
}

/// One canonical decimal component: ASCII digits, no leading zero.
fn canonical_component(part: &str) -> Option<u64> {
    let canonical = !part.is_empty()
        && (part == "0" || !part.starts_with('0'))
        && part.bytes().all(|byte| byte.is_ascii_digit());
    if canonical {
        part.parse::<u64>().ok()
    } else {
        None
    }
}

impl PartialEq for ProbeVersion {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl Eq for ProbeVersion {}

impl PartialOrd for ProbeVersion {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ProbeVersion {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| suffix_order(&self.suffix, &other.suffix))
    }
}

impl fmt::Display for ProbeVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        match &self.suffix {
            Suffix::Release => Ok(()),
            Suffix::Revision(revision) => {
                write!(f, "{REVISION_MARKER}{}", revision.number)?;
                if let Some(sub) = revision.sub {
                    write!(f, ".{sub}")?;
                }
                Ok(())
            }
            Suffix::Prerelease(prerelease) => write!(f, "{PRERELEASE_MARKER}{prerelease}"),
        }
    }
}

/// Why a `line` template is not a valid output grammar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LineTemplateError {
    /// The template is empty or longer than the bound.
    #[error("must be 1..=128 bytes")]
    Length,
    /// The template holds a byte outside printable ASCII.
    #[error("must be printable ASCII")]
    NotPrintable,
    /// `{version}` is absent or repeated.
    #[error("must hold {{version}} exactly once")]
    Version,
    /// A brace that is not `{version}` or the trailing ` {annotation}`.
    #[error("only {{version}} and a trailing ` {{annotation}}` are placeholders")]
    Placeholder,
    /// The template starts or ends with a space; the output line is trimmed.
    #[error("must not start or end with a space")]
    EdgeSpace,
    /// The literal text before `{version}` ends in a digit or dot.
    #[error("the text before {{version}} must not end in a digit or `.`")]
    PrefixBoundary,
    /// The literal text after `{version}` starts with an ASCII letter, a digit,
    /// `.`, `-` or `+`.
    ///
    /// A leading letter is part of the pre-release token, whose scan is greedy:
    /// `v{version}x` reads `v1.0.0x` as `1.0.0` but cannot read
    /// `v1.0.0-rc.1x`, because the token then swallows the suffix's letter.
    #[error("the text after {{version}} must not start with a letter, a digit, `.`, `-` or `+`")]
    SuffixBoundary,
    /// No literal text surrounds the release, so any line would match.
    #[error("must hold literal text next to {{version}}")]
    Unanchored,
}

impl LineTemplateError {
    /// A static description for [`VersionProbeError::reason`].
    #[must_use]
    pub fn reason(self) -> &'static str {
        match self {
            Self::Length => "must be 1..=128 bytes",
            Self::NotPrintable => "must be printable ASCII",
            Self::Version => "must hold {version} exactly once",
            Self::Placeholder => "only {version} and a trailing ' {annotation}' are placeholders",
            Self::EdgeSpace => "must not start or end with a space",
            Self::PrefixBoundary => "the text before {version} must not end in a digit or '.'",
            Self::SuffixBoundary => {
                "the text after {version} must not start with a letter, a digit, '.', '-' or '+'"
            }
            Self::Unanchored => "must hold literal text next to {version}",
        }
    }
}

/// A closed one-line output grammar: literal prefix, one release, literal
/// suffix and an optional free-form annotation.
///
/// The template is `PREFIX{version}SUFFIX`, optionally followed by
/// ` {annotation}`. `{version}` is a bare `MAJOR.MINOR.PATCH` (see
/// [`ProbeVersion::parse`]), one that may carry a `-R<n>[.<m>]` revision with
/// [`Self::read_revision`], or one that may carry a semver pre-release with
/// [`Self::read_prerelease`]; the annotation, when declared, is a space and at
/// least one more character on the same line. The match is anchored at both
/// ends of the trimmed line and linear: it compares literals and scans the
/// release token once, with no backtracking.
///
/// ```text
/// codex-cli {version}                  codex-cli 0.160.0
/// {version} (Claude Code)              2.1.289 (Claude Code)
/// Hermes Agent v{version} {annotation} Hermes Agent v0.20.0 (2026.8.3)
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineTemplate {
    prefix: String,
    suffix: String,
    annotation: bool,
}

impl LineTemplate {
    /// Parses and validates a `line` template.
    ///
    /// # Errors
    ///
    /// Returns the [`LineTemplateError`] naming the first violated rule.
    pub fn parse(template: &str) -> Result<Self, LineTemplateError> {
        if template.is_empty() || template.len() > MAX_LINE_TEMPLATE_BYTES {
            return Err(LineTemplateError::Length);
        }
        if !template.bytes().all(|byte| (0x20..=0x7e).contains(&byte)) {
            return Err(LineTemplateError::NotPrintable);
        }
        if template.starts_with(' ') || template.ends_with(' ') {
            return Err(LineTemplateError::EdgeSpace);
        }
        if template.matches(VERSION_PLACEHOLDER).count() != 1 {
            return Err(LineTemplateError::Version);
        }
        let (prefix, rest) = template
            .split_once(VERSION_PLACEHOLDER)
            .ok_or(LineTemplateError::Version)?;
        let (suffix, annotation) = match rest.strip_suffix(ANNOTATION_PLACEHOLDER) {
            Some(before) => (
                before
                    .strip_suffix(' ')
                    .ok_or(LineTemplateError::Placeholder)?,
                true,
            ),
            None => (rest, false),
        };
        if [prefix, suffix]
            .iter()
            .any(|literal| literal.contains(['{', '}']))
        {
            return Err(LineTemplateError::Placeholder);
        }
        if suffix.ends_with(' ') {
            return Err(LineTemplateError::EdgeSpace);
        }
        if prefix.ends_with(|c: char| c.is_ascii_digit() || c == '.') {
            return Err(LineTemplateError::PrefixBoundary);
        }
        if suffix.starts_with(|c: char| {
            c.is_ascii_alphabetic() || c.is_ascii_digit() || matches!(c, '.' | '-' | '+')
        }) {
            return Err(LineTemplateError::SuffixBoundary);
        }
        if prefix.is_empty() && suffix.is_empty() {
            return Err(LineTemplateError::Unanchored);
        }
        Ok(Self {
            prefix: prefix.to_owned(),
            suffix: suffix.to_owned(),
            annotation,
        })
    }

    /// Reads the release from one trimmed output line, or `None` when the line
    /// does not have exactly the declared shape.
    #[must_use]
    pub fn read(&self, line: &str) -> Option<ProbeVersion> {
        self.read_with(line, ProbeVersion::parse, TokenSuffix::Release)
    }

    /// Like [`Self::read`], with a release token that may carry the
    /// `-R<n>[.<m>]` revision of [`ProbeVersion::parse_revision`].
    #[must_use]
    pub fn read_revision(&self, line: &str) -> Option<ProbeVersion> {
        self.read_with(line, ProbeVersion::parse_revision, TokenSuffix::Revision)
    }

    /// Like [`Self::read`], with a release token that may carry the semver
    /// pre-release of [`ProbeVersion::parse_prerelease`].
    #[must_use]
    pub fn read_prerelease(&self, line: &str) -> Option<ProbeVersion> {
        self.read_with(
            line,
            ProbeVersion::parse_prerelease,
            TokenSuffix::Prerelease,
        )
    }

    fn read_with(
        &self,
        line: &str,
        parse: fn(&str) -> Option<ProbeVersion>,
        suffix: TokenSuffix,
    ) -> Option<ProbeVersion> {
        let rest = line.strip_prefix(self.prefix.as_str())?;
        let numeric_end = |text: &str| {
            text.find(|c: char| !(c.is_ascii_digit() || c == '.'))
                .unwrap_or(text.len())
        };
        // The release token is the numeric triple plus, when the grammar
        // declares one, the suffix marker and its identifiers; the scan is
        // greedy, and `parse` decides whether the token is valid.
        let mut end = numeric_end(rest);
        match suffix {
            TokenSuffix::Revision if rest[end..].starts_with(REVISION_MARKER) => {
                end += REVISION_MARKER.len();
                end += numeric_end(&rest[end..]);
            }
            TokenSuffix::Prerelease if rest[end..].starts_with(PRERELEASE_MARKER) => {
                end += PRERELEASE_MARKER.len_utf8();
                end += prerelease_end(&rest[end..]);
            }
            TokenSuffix::Release | TokenSuffix::Revision | TokenSuffix::Prerelease => {}
        }
        let (token, tail) = rest.split_at(end);
        let version = parse(token)?;
        let tail = tail.strip_prefix(self.suffix.as_str())?;
        let tail_matches = if self.annotation {
            tail.strip_prefix(' ')
                .is_some_and(|text| !text.is_empty() && !text.chars().any(char::is_control))
        } else {
            tail.is_empty()
        };
        tail_matches.then_some(version)
    }
}

/// Why a probe's output is not a supported release.
///
/// No variant carries probe output: a refusal holds only normalized releases
/// and the declared range, so it is safe to report. The payload is boxed so a
/// refused launch stays a small error value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionRefusal {
    /// The first output line does not follow the declared grammar.
    Unparseable,
    /// The output names a release outside the declared range.
    OutOfRange(Box<RefusalRange>),
    /// The output names a pre-release of a release the range supports, and the
    /// pre-release itself sorts before `min`.
    ///
    /// This is the refusal of a runtime that ships only a build channel: the
    /// release it leads to is supported, so the suffix alone decides the
    /// refusal and the message can say so.
    PrereleaseBelowMin(Box<RefusalRange>),
    /// The output names an exact release the runtime package denies as
    /// known broken (`version_probe.deny`).
    Denied(Box<DeniedRange>),
}

/// The version a probe reported and the range it was measured against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusalRange {
    /// The version the output names.
    pub version: ProbeVersion,
    /// Lowest supported release, inclusive.
    pub min: ProbeVersion,
    /// First release that is no longer supported; `None` for a range without
    /// an upper bound.
    pub below: Option<ProbeVersion>,
}

impl fmt::Display for VersionRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unparseable => {
                f.write_str("the version output does not match the declared format")
            }
            Self::OutOfRange(range) => match &range.below {
                Some(below) => write!(
                    f,
                    "version {} is outside the supported range [{}, {below})",
                    range.version, range.min
                ),
                None => write!(
                    f,
                    "version {} is below the supported minimum {}",
                    range.version, range.min
                ),
            },
            Self::PrereleaseBelowMin(range) => write!(
                f,
                "version {} is a pre-release of {}, which is below the supported minimum {}",
                range.version,
                range.version.release(),
                range.min
            ),
            Self::Denied(range) => match &range.below {
                Some(below) => write!(
                    f,
                    "version {} is denied by the runtime package's deny list within its supported range [{}, {below})",
                    range.version, range.min
                ),
                None => write!(
                    f,
                    "version {} is denied by the runtime package's deny list above its supported minimum {}",
                    range.version, range.min
                ),
            },
        }
    }
}

/// The evidence of a [`VersionRefusal::Denied`]: the release the probe read
/// and the declared range it was measured against.
///
/// The denied release is the matched deny entry, so the list needs no copy
/// here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeniedRange {
    /// The denied release the probe read.
    pub version: ProbeVersion,
    /// Lowest supported release, inclusive.
    pub min: ProbeVersion,
    /// Highest tested release; `None` is the open-ended range.
    pub below: Option<ProbeVersion>,
}

/// How a policy reads the probe output.
#[derive(Debug, Clone, PartialEq, Eq)]
enum OutputGrammar {
    /// The first line is exactly one release.
    Bare,
    /// The first line follows a declared template.
    Line(LineTemplate),
    /// The first line follows a declared template and its release may carry a
    /// numeric revision.
    RevisionLine(LineTemplate),
    /// The first line follows a declared template and its release may carry a
    /// semver pre-release.
    PrereleaseLine(LineTemplate),
}

/// How a probed release stands to a [`VersionProbePolicy`]'s declared range.
///
/// `supports` keeps its strict meaning (inside `[min, below)`); a release
/// at or beyond `below` in the same major as `min` is forward-compatible:
/// it launches untested, so a newer minor of an agent CLI never strands a
/// host until its runtime package is republished (#2917). An exact release
/// on the descriptor's deny list is refused first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionAssessment {
    /// The release lies inside the declared range (or the range is open-ended
    /// and the release is at or above `min`).
    Supported(ProbeVersion),
    /// The release is at or beyond `below` in `min`'s major: outside the
    /// declared range, so untested, but accepted for launch.
    Untested {
        /// The probed release.
        version: ProbeVersion,
        /// Lowest supported release, inclusive.
        min: ProbeVersion,
        /// First release outside the declared range.
        below: ProbeVersion,
    },
    /// The release is refused: below `min`, a different major than `min`,
    /// a pre-release of `below` (its release is the boundary itself), or
    /// denied by exact version.
    Refused(VersionRefusal),
}

impl VersionAssessment {
    /// The probed release, when one was read.
    #[must_use]
    pub fn version(&self) -> Option<&ProbeVersion> {
        match self {
            Self::Supported(version) | Self::Untested { version, .. } => Some(version),
            Self::Refused(_) => None,
        }
    }

    /// Whether the policy accepts the release for launch (supported or
    /// forward-compatible).
    #[must_use]
    pub const fn accepts(&self) -> bool {
        matches!(self, Self::Supported(_) | Self::Untested { .. })
    }
}

/// The probe arguments and supported release range a descriptor declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionProbePolicy {
    args: Vec<String>,
    min: ProbeVersion,
    below: Option<ProbeVersion>,
    deny: Vec<ProbeVersion>,
    grammar: OutputGrammar,
}

impl VersionProbePolicy {
    /// Validates a policy: 1..=[`MAX_PROBE_ARGS`] argument tokens, a `min`
    /// release and a strictly greater `below` release.
    ///
    /// # Errors
    ///
    /// Returns a [`VersionProbeError`] naming the offending field.
    pub fn new(args: Vec<String>, min: &str, below: &str) -> Result<Self, VersionProbeError> {
        Self::build(args, min, Some(below), TokenSuffix::Release)
    }

    fn build(
        args: Vec<String>,
        min: &str,
        below: Option<&str>,
        suffix: TokenSuffix,
    ) -> Result<Self, VersionProbeError> {
        const ARGS: &str = "runtime.version_probe.args";
        if args.is_empty() || args.len() > MAX_PROBE_ARGS {
            return Err(VersionProbeError {
                field: ARGS,
                reason: "must hold 1..=4 arguments",
            });
        }
        let valid_token = |arg: &String| {
            !arg.is_empty()
                && arg.len() <= MAX_PROBE_ARG_BYTES
                && !arg.chars().any(char::is_control)
        };
        if !args.iter().all(valid_token) {
            return Err(VersionProbeError {
                field: ARGS,
                reason: "must be 1..=1024 bytes without control characters",
            });
        }
        let min = suffix.parse_bound(min).ok_or(VersionProbeError {
            field: "runtime.version_probe.min",
            reason: suffix.shape(),
        })?;
        let below = below
            .map(|text| {
                suffix.parse_bound(text).ok_or(VersionProbeError {
                    field: "runtime.version_probe.below",
                    reason: suffix.shape(),
                })
            })
            .transpose()?;
        if below.as_ref().is_some_and(|below| min >= *below) {
            return Err(VersionProbeError {
                field: "runtime.version_probe.below",
                reason: "must be greater than min",
            });
        }
        Ok(Self {
            args,
            min,
            below,
            deny: Vec::new(),
            grammar: OutputGrammar::Bare,
        })
    }

    /// Validates a policy whose output is read through a `line` template; the
    /// other fields follow [`Self::new`].
    ///
    /// # Errors
    ///
    /// Returns a [`VersionProbeError`] naming the offending field.
    pub fn with_line_template(
        args: Vec<String>,
        min: &str,
        below: &str,
        line: &str,
    ) -> Result<Self, VersionProbeError> {
        Self::new(args, min, below)?.with_template(line, TokenSuffix::Release)
    }

    /// Denies the exact releases `deny` names, each parsed under the grammar
    /// `suffix` declares; duplicates are rejected.
    ///
    /// # Errors
    ///
    /// Returns a [`VersionProbeError`] naming `runtime.version_probe.deny`
    /// when an entry does not parse under `suffix` or repeats an earlier one.
    fn with_deny(mut self, deny: &[&str], suffix: TokenSuffix) -> Result<Self, VersionProbeError> {
        if deny.len() > MAX_DENY_ENTRIES {
            return Err(VersionProbeError {
                field: "runtime.version_probe.deny",
                reason: "must hold at most 16 entries",
            });
        }
        let mut denied = Vec::with_capacity(deny.len());
        for text in deny {
            let version = suffix.parse_bound(text).ok_or(VersionProbeError {
                field: "runtime.version_probe.deny",
                reason: suffix.shape(),
            })?;
            if denied.contains(&version) {
                return Err(VersionProbeError {
                    field: "runtime.version_probe.deny",
                    reason: "must not repeat an entry",
                });
            }
            denied.push(version);
        }
        self.deny = denied;
        Ok(self)
    }

    /// Reads the output through the `line` template; `suffix` is the suffix
    /// the template's release token may carry.
    fn with_template(mut self, line: &str, suffix: TokenSuffix) -> Result<Self, VersionProbeError> {
        let template = LineTemplate::parse(line).map_err(|error| VersionProbeError {
            field: "runtime.version_probe.line",
            reason: error.reason(),
        })?;
        self.grammar = suffix.grammar(template);
        Ok(self)
    }

    /// Like [`Self::with_line_template`], for a release that may carry a
    /// numeric `-R<n>[.<m>]` revision; `min` and `below` accept both forms.
    ///
    /// # Errors
    ///
    /// Returns a [`VersionProbeError`] naming the offending field.
    pub fn with_revision_line_template(
        args: Vec<String>,
        min: &str,
        below: &str,
        line: &str,
    ) -> Result<Self, VersionProbeError> {
        Self::build(args, min, Some(below), TokenSuffix::Revision)?
            .with_template(line, TokenSuffix::Revision)
    }

    /// Like [`Self::with_line_template`], for a release that may carry a semver
    /// `-<prerelease>` suffix; `min` and `below` are releases, so the range
    /// never starts or ends inside one release's pre-release line.
    ///
    /// # Errors
    ///
    /// Returns a [`VersionProbeError`] naming the offending field.
    pub fn with_prerelease_line_template(
        args: Vec<String>,
        min: &str,
        below: &str,
        line: &str,
    ) -> Result<Self, VersionProbeError> {
        Self::build(args, min, Some(below), TokenSuffix::Prerelease)?
            .with_template(line, TokenSuffix::Prerelease)
    }

    /// Whether the output is read through a `line` template.
    #[must_use]
    pub fn has_line_template(&self) -> bool {
        !matches!(self.grammar, OutputGrammar::Bare)
    }

    /// Whether the release may carry a numeric `-R<n>[.<m>]` revision.
    #[must_use]
    pub fn reads_revisions(&self) -> bool {
        matches!(self.grammar, OutputGrammar::RevisionLine(_))
    }

    /// Whether the release may carry a semver `-<prerelease>` suffix.
    #[must_use]
    pub fn reads_prereleases(&self) -> bool {
        matches!(self.grammar, OutputGrammar::PrereleaseLine(_))
    }

    /// The suffix this policy's release token carries.
    fn suffix(&self) -> TokenSuffix {
        match self.grammar {
            OutputGrammar::Bare | OutputGrammar::Line(_) => TokenSuffix::Release,
            OutputGrammar::RevisionLine(_) => TokenSuffix::Revision,
            OutputGrammar::PrereleaseLine(_) => TokenSuffix::Prerelease,
        }
    }

    /// The arguments the probe passes to the runtime program.
    #[must_use]
    pub fn args(&self) -> &[String] {
        &self.args
    }

    /// Lowest supported release, inclusive.
    #[must_use]
    pub fn min(&self) -> ProbeVersion {
        self.min.clone()
    }

    /// Highest tested release, or `None` for a range without an upper bound.
    #[must_use]
    pub fn below(&self) -> Option<ProbeVersion> {
        self.below.clone()
    }

    /// The exact releases this policy denies as known broken.
    #[must_use]
    pub fn deny(&self) -> &[ProbeVersion] {
        &self.deny
    }

    /// Whether `version` is listed in this policy's deny list, by exact
    /// release (`1.6.1` denies `1.6.1`, never `1.6.2`).
    #[must_use]
    pub fn denies(&self, version: &ProbeVersion) -> bool {
        self.deny.contains(version)
    }

    /// Whether `version` lies in `[min, below)`, or at or above `min` when the
    /// range has no upper bound, and is not on this policy's deny list.
    ///
    /// A pre-release sorts before the release it leads to, so
    /// `0.164.0-alpha.1` is below `min = "0.164.0"`, while
    /// `0.171.0-alpha.13.2` lies in `[0.164.0, 1.0.0)`. `below` is the highest
    /// tested release and a pre-release precedes its release, so the whole
    /// pre-release line of `below` is outside the declared range:
    /// `1.0.0-alpha.1` is outside `[0.164.0, 1.0.0)`. A denied release is not
    /// supported even inside the range: the deny list is the one refusal
    /// that beats being in range (#2917).
    #[must_use]
    pub fn supports(&self, version: &ProbeVersion) -> bool {
        if self.denies(version) || self.min > *version {
            return false;
        }
        match &self.below {
            None => true,
            Some(below) if version.prerelease().is_some() => version.release() < *below,
            Some(below) => version < below,
        }
    }

    /// Whether `version` is forward-compatible with this range: at or beyond
    /// `below` in the same major as `min`, so a newer minor or patch of the
    /// same major launches untested instead of being refused (#2917).
    ///
    /// The comparison uses the full version, revision included, so a
    /// revision boundary works: with `below = 1.4.13-R2.1` the release
    /// `1.4.13-R2.1` itself is forward-compatible, and with
    /// `below = 1.4.13-R3` a release such as `1.4.13-R5` is too. A
    /// pre-release of `below` sorts below `below`, so it stays refused, as
    /// `supports` already excludes it. A release in a different major than
    /// `min` is refused, as is every release below `min` (the caller checks
    /// `supports` first; an in-range release of a bounded range already
    /// fails the `version >= below` test). A denied release is never
    /// forward-compatible. For a range whose `min` major is 0 (codex,
    /// hermes), `below = 1.0.0` has no forward-compatible class: `1.0.0`
    /// itself is a different major than `min` and stays refused.
    #[must_use]
    pub fn is_forward_compatible(&self, version: &ProbeVersion) -> bool {
        if self.denies(version) {
            return false;
        }
        let Some(below) = &self.below else {
            return false;
        };
        version.major() == self.min.major() && *version >= *below
    }

    /// Classifies a parsed release against this policy: supported inside the
    /// declared range, untested when forward-compatible, refused otherwise.
    #[must_use]
    pub fn assess(&self, version: ProbeVersion) -> VersionAssessment {
        if self.supports(&version) {
            return VersionAssessment::Supported(version);
        }
        if self.is_forward_compatible(&version) {
            return VersionAssessment::Untested {
                version,
                min: self.min.clone(),
                below: self
                    .below
                    .clone()
                    .expect("forward-compatible needs a bound"),
            };
        }
        VersionAssessment::Refused(self.refusal(version))
    }

    /// Classifies probe output under this policy's grammar.
    #[must_use]
    pub fn assess_output(&self, output: &str) -> VersionAssessment {
        match self.read_output(output) {
            Some(version) => self.assess(version),
            None => VersionAssessment::Refused(VersionRefusal::Unparseable),
        }
    }

    /// Reads the release from probe output: the trimmed first line must be
    /// exactly one release.
    #[must_use]
    pub fn parse_output(output: &str) -> Option<ProbeVersion> {
        ProbeVersion::parse(output.lines().next()?.trim())
    }

    /// Classifies probe output: the release when it is supported, otherwise
    /// why it is not. A forward-compatible release is a refusal here: this
    /// entry point keeps the strict "inside the declared range" meaning;
    /// callers that launch forward-compatible releases use
    /// [`Self::assess_output`].
    ///
    /// # Errors
    ///
    /// Returns [`VersionRefusal::Unparseable`] when the first line does not
    /// follow this policy's grammar, [`VersionRefusal::PrereleaseBelowMin`]
    /// when a pre-release of a supported release sorts below `min`,
    /// [`VersionRefusal::Denied`] for a deny-listed release, and
    /// [`VersionRefusal::OutOfRange`] otherwise.
    #[allow(
        clippy::result_large_err,
        reason = "one refusal per probe, matched by value at both call sites"
    )]
    pub fn check_output(&self, output: &str) -> Result<ProbeVersion, VersionRefusal> {
        let version = self
            .read_output(output)
            .ok_or(VersionRefusal::Unparseable)?;
        if self.supports(&version) {
            return Ok(version);
        }
        Err(self.refusal(version))
    }

    /// Why a version outside the range is refused: a pre-release of a supported
    /// release is refused by its suffix alone, which the message can say; a
    /// denied release is refused by the deny list, checked first so it wins
    /// over every other classification.
    fn refusal(&self, version: ProbeVersion) -> VersionRefusal {
        if self.denies(&version) {
            return VersionRefusal::Denied(Box::new(DeniedRange {
                version,
                min: self.min.clone(),
                below: self.below.clone(),
            }));
        }
        let range = Box::new(RefusalRange {
            version,
            min: self.min.clone(),
            below: self.below.clone(),
        });
        if range.version.prerelease().is_some() && self.supports(&range.version.release()) {
            return VersionRefusal::PrereleaseBelowMin(range);
        }
        VersionRefusal::OutOfRange(range)
    }

    /// Reads the release from probe output under this policy's grammar. Only
    /// the trimmed first line is read; later lines are ignored.
    #[must_use]
    pub fn read_output(&self, output: &str) -> Option<ProbeVersion> {
        let template = match &self.grammar {
            OutputGrammar::Bare => return Self::parse_output(output),
            OutputGrammar::Line(template)
            | OutputGrammar::RevisionLine(template)
            | OutputGrammar::PrereleaseLine(template) => template,
        };
        let line = output.lines().next()?.trim();
        if line.len() > MAX_OUTPUT_LINE_BYTES {
            return None;
        }
        match self.suffix() {
            TokenSuffix::Release => template.read(line),
            TokenSuffix::Revision => template.read_revision(line),
            TokenSuffix::Prerelease => template.read_prerelease(line),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> VersionProbePolicy {
        VersionProbePolicy::new(vec!["--version".to_owned()], "1.0.0", "1.1.0").expect("policy")
    }

    #[test]
    fn a_newer_release_in_the_minimums_major_is_forward_compatible() {
        // The declared range of the motivating case (#2917): agy 1.6.1 must
        // launch untested against [1.5.13, 1.6.0), while 2.0.0 and anything
        // below the minimum stay refused.
        let agy = VersionProbePolicy::new(vec!["--version".to_owned()], "1.5.13", "1.6.0")
            .expect("policy");
        let assess = |text: &str| agy.assess(ProbeVersion::parse(text).expect("version"));
        assert!(matches!(assess("1.5.13"), VersionAssessment::Supported(_)));
        assert!(matches!(assess("1.5.99"), VersionAssessment::Supported(_)));
        let untested = assess("1.6.1");
        assert!(
            matches!(&untested, VersionAssessment::Untested { version, min, below } if version.to_string() == "1.6.1" && min.to_string() == "1.5.13" && below.to_string() == "1.6.0"),
            "{untested:?}"
        );
        assert!(untested.accepts());
        assert_eq!(
            untested.version().map(ToString::to_string),
            Some("1.6.1".to_owned())
        );
        for refused in ["1.5.12", "0.9.9", "2.0.0"] {
            let assessment = assess(refused);
            assert!(
                matches!(
                    assessment,
                    VersionAssessment::Refused(VersionRefusal::OutOfRange(_))
                ),
                "{refused}: {assessment:?}"
            );
            assert!(!assessment.accepts(), "{refused}");
        }
        // `supports` keeps its strict meaning: the forward-compatible release
        // is outside the declared range.
        assert!(!agy.supports(&ProbeVersion::parse("1.6.1").expect("version")));
        // A pre-release of the bound stays refused: its release is the boundary.
        let codex = VersionProbePolicy::with_prerelease_line_template(
            vec!["--version".to_owned()],
            "0.164.0",
            "1.0.0",
            "codex-cli {version}",
        )
        .expect("policy");
        let pre = codex.assess_output("codex-cli 1.0.0-alpha.1");
        assert!(
            matches!(
                pre,
                VersionAssessment::Refused(VersionRefusal::OutOfRange(_))
            ),
            "{pre:?}"
        );
        // Codex's `min` major is 0, so `1.0.0` is a different major than
        // `min` and stays refused (#2917): the forward-compatible class of
        // `[0.164.0, 1.0.0)` is empty.
        for text in ["codex-cli 1.0.0", "codex-cli 1.2.3"] {
            let forward = codex.assess_output(text);
            assert!(
                matches!(
                    forward,
                    VersionAssessment::Refused(VersionRefusal::OutOfRange(_))
                ),
                "{text}: {forward:?}"
            );
            assert!(!forward.accepts(), "{text}");
        }
        // An open-ended range has no forward-compatible class: everything at
        // or above `min` is supported, below is refused.
        let open = VersionProbePolicy::build(
            vec!["--version".to_owned()],
            "1.0.0",
            None,
            TokenSuffix::Release,
        )
        .expect("policy");
        assert!(matches!(
            open.assess(ProbeVersion::parse("99.0.0").expect("version")),
            VersionAssessment::Supported(_)
        ));
        assert!(matches!(
            open.assess(ProbeVersion::parse("0.9.9").expect("version")),
            VersionAssessment::Refused(_)
        ));
    }

    #[test]
    fn a_revision_at_or_past_the_bound_is_forward_compatible() {
        // A revision bound compares the full version, revision included: a
        // release at or past `below` only by its revision is forward-
        // compatible, never refused (#2917 review round 2).
        let revision = VersionProbePolicy::with_revision_line_template(
            vec!["--version".to_owned()],
            "1.4.13-R2",
            "1.4.13-R2.1",
            "fixture {version}",
        )
        .expect("policy");
        for text in ["1.4.13-R2.1", "1.4.13-R3"] {
            let assessment = revision.assess_output(&format!("fixture {text}"));
            assert!(
                matches!(assessment, VersionAssessment::Untested { .. }),
                "{text}: {assessment:?}"
            );
            assert!(assessment.accepts(), "{text}");
        }
        assert!(matches!(
            revision.assess_output("fixture 1.4.13-R2.0"),
            VersionAssessment::Supported(_)
        ));
        let revision_r3 = VersionProbePolicy::with_revision_line_template(
            vec!["--version".to_owned()],
            "1.4.13",
            "1.4.13-R3",
            "fixture {version}",
        )
        .expect("policy");
        assert!(matches!(
            revision_r3.assess_output("fixture 1.4.13-R5"),
            VersionAssessment::Untested { .. }
        ));
        assert!(matches!(
            revision_r3.assess_output("fixture 1.4.13-R2"),
            VersionAssessment::Supported(_)
        ));
    }

    #[test]
    fn the_deny_list_refuses_exact_releases_only() {
        let agy = VersionProbePolicy::new(vec!["--version".to_owned()], "1.5.13", "1.6.0")
            .expect("policy");
        // The deny list refuses an exact release wherever it stands, and
        // only that release.
        let denied = agy
            .clone()
            .with_deny(&["1.5.13", "1.6.1"], TokenSuffix::Release)
            .expect("deny list");
        for text in ["1.5.13", "1.6.1"] {
            let version = ProbeVersion::parse(text).expect("version");
            let assessment = denied.assess(version.clone());
            assert!(
                matches!(
                    assessment,
                    VersionAssessment::Refused(VersionRefusal::Denied(_))
                ),
                "{text}: {assessment:?}"
            );
            assert!(!assessment.accepts(), "{text}");
            assert!(!denied.supports(&version), "{text}");
            assert!(!denied.is_forward_compatible(&version), "{text}");
            assert!(denied.denies(&version), "{text}");
        }
        assert!(matches!(
            denied.assess(ProbeVersion::parse("1.6.2").expect("version")),
            VersionAssessment::Untested { .. }
        ));
        assert!(matches!(
            denied.assess(ProbeVersion::parse("1.5.14").expect("version")),
            VersionAssessment::Supported(_)
        ));
        // A duplicate or unparseable deny entry is a descriptor error.
        for deny in [&["1.6.1", "1.6.1"][..], &["bogus"][..]] {
            let error = agy
                .clone()
                .with_deny(deny, TokenSuffix::Release)
                .expect_err("deny list");
            assert_eq!(error.field, "runtime.version_probe.deny", "{deny:?}");
        }
    }

    #[test]
    fn versions_parse_strictly() {
        for valid in ["0.0.0", "1.0.2", "10.20.30"] {
            assert_eq!(
                ProbeVersion::parse(valid).map(|version| version.to_string()),
                Some(valid.to_owned())
            );
        }
        for invalid in [
            "",
            "1",
            "1.0",
            "1.0.0.0",
            "01.0.0",
            "1.0.0-rc.1",
            "1.0.0+b",
            "v1.0.0",
            "1.0.x",
            "+1.0.0",
            "1. 0.0",
            " 1.0.0",
            "1.0.0\n",
        ] {
            assert_eq!(ProbeVersion::parse(invalid), None, "{invalid:?}");
        }
        assert_eq!(
            ProbeVersion::parse(&format!("1.0.{}", "9".repeat(80))),
            None
        );
        assert_eq!(ProbeVersion::parse("1.0.99999999999999999999"), None);
    }

    #[test]
    fn the_range_is_half_open_and_numeric() {
        let policy = policy();
        let supports = |text: &str| policy.supports(&ProbeVersion::parse(text).expect("version"));
        assert!(supports("1.0.0"));
        assert!(supports("1.0.2"));
        assert!(supports("1.0.99"));
        assert!(!supports("0.99.99"));
        assert!(!supports("1.1.0"));
        assert!(!supports("2.0.0"));
        let wide = VersionProbePolicy::new(vec!["-V".to_owned()], "1.9.0", "1.10.0").expect("wide");
        assert!(wide.supports(&ProbeVersion::parse("1.9.5").expect("version")));
        assert!(!wide.supports(&ProbeVersion::parse("1.10.0").expect("version")));
    }

    #[test]
    fn invalid_policies_name_the_field() {
        let field = |args: Vec<&str>, min: &str, below: &str| match VersionProbePolicy::new(
            args.into_iter().map(str::to_owned).collect(),
            min,
            below,
        ) {
            Err(VersionProbeError { field, .. }) => field,
            other => panic!("expected a field error, got {other:?}"),
        };
        assert_eq!(
            field(vec![], "1.0.0", "1.1.0"),
            "runtime.version_probe.args"
        );
        assert_eq!(
            field(vec!["a", "b", "c", "d", "e"], "1.0.0", "1.1.0"),
            "runtime.version_probe.args"
        );
        assert_eq!(
            field(vec![""], "1.0.0", "1.1.0"),
            "runtime.version_probe.args"
        );
        assert_eq!(
            field(vec!["--ver\nsion"], "1.0.0", "1.1.0"),
            "runtime.version_probe.args"
        );
        assert_eq!(
            field(vec!["-V"], "1.0", "1.1.0"),
            "runtime.version_probe.min"
        );
        assert_eq!(
            field(vec!["-V"], "1.0.0", "x"),
            "runtime.version_probe.below"
        );
        assert_eq!(
            field(vec!["-V"], "1.1.0", "1.1.0"),
            "runtime.version_probe.below"
        );
        assert_eq!(
            field(vec!["-V"], "2.0.0", "1.1.0"),
            "runtime.version_probe.below"
        );
    }

    const CODEX_LINE: &str = "codex-cli {version}";
    const CLAUDE_LINE: &str = "{version} (Claude Code)";
    const HERMES_LINE: &str = "Hermes Agent v{version} {annotation}";

    fn line_policy(line: &str) -> VersionProbePolicy {
        VersionProbePolicy::with_line_template(vec!["--version".to_owned()], "0.1.0", "3.0.0", line)
            .expect("line policy")
    }

    fn line_release(line: &str, output: &str) -> Option<String> {
        line_policy(line)
            .read_output(output)
            .map(|version| version.to_string())
    }

    #[test]
    fn the_real_official_outputs_read_through_their_templates() {
        assert_eq!(
            line_release(CODEX_LINE, "codex-cli 0.160.0\n"),
            Some("0.160.0".to_owned())
        );
        assert_eq!(
            line_release(CLAUDE_LINE, "2.1.289 (Claude Code)\n"),
            Some("2.1.289".to_owned())
        );
        assert_eq!(
            line_release(HERMES_LINE, "Hermes Agent v0.20.0 (2026.8.3)\n"),
            Some("0.20.0".to_owned())
        );
        assert_eq!(
            line_release(
                HERMES_LINE,
                "Hermes Agent v0.20.0 (2026.8.3)\nProject: /x\nPython: 3.12\n"
            ),
            Some("0.20.0".to_owned()),
            "lines after the first are ignored"
        );
        assert_eq!(
            line_release(CODEX_LINE, "  codex-cli 0.160.0  \r\n"),
            Some("0.160.0".to_owned()),
            "the line is trimmed"
        );
    }

    #[test]
    fn malformed_outputs_are_not_a_release() {
        for (line, output) in [
            (CODEX_LINE, ""),
            (CODEX_LINE, "\ncodex-cli 0.160.0\n"),
            (CODEX_LINE, "0.160.0"),
            (CODEX_LINE, "codex 0.160.0"),
            (CODEX_LINE, "codex-cli  0.160.0"),
            (CODEX_LINE, "codex-cli 0.160"),
            (CODEX_LINE, "codex-cli 0.160.0.1"),
            (CODEX_LINE, "codex-cli 00.160.0"),
            (CODEX_LINE, "codex-cli v0.160.0"),
            (CODEX_LINE, "codex-cli 0.160.0-alpha.1"),
            (CODEX_LINE, "codex-cli 0.160.0+build"),
            (CODEX_LINE, "codex-cli 0.160.0 extra"),
            (CODEX_LINE, "codex-cli 0.160.99999999999999999999"),
            (CODEX_LINE, "prefix codex-cli 0.160.0"),
            (CLAUDE_LINE, "2.1.289"),
            (CLAUDE_LINE, "2.1.289 (Claude Code) extra"),
            (CLAUDE_LINE, "2.1.289-beta (Claude Code)"),
            (CLAUDE_LINE, "2.1.289  (Claude Code)"),
            (CLAUDE_LINE, "(Claude Code) 2.1.289"),
            (HERMES_LINE, "Hermes Agent v0.20.0"),
            (HERMES_LINE, "Hermes Agent v0.20.0 "),
            (HERMES_LINE, "Hermes Agent v0.20.0-rc.1 (2026.8.3)"),
            (HERMES_LINE, "Hermes Agent 0.20.0 (2026.8.3)"),
            (HERMES_LINE, "Hermes Agent v0.20.0\t(2026.8.3)"),
            (HERMES_LINE, "Hermes Agent v0.20.0 (2026\t.8.3)"),
        ] {
            assert_eq!(line_release(line, output), None, "{line:?} / {output:?}");
        }
    }

    #[test]
    fn a_huge_output_is_bounded_not_scanned_into_a_release() {
        let policy = line_policy(HERMES_LINE);
        let annotation = "x".repeat(MAX_OUTPUT_LINE_BYTES);
        assert_eq!(
            policy.read_output(&format!("Hermes Agent v0.20.0 {annotation}\n")),
            None
        );
        let digits = "9".repeat(1 << 20);
        assert_eq!(
            policy.read_output(&format!("Hermes Agent v0.20.{digits}")),
            None
        );
        assert_eq!(
            policy.read_output(&format!(
                "{}\nHermes Agent v0.20.0 (x)",
                " ".repeat(1 << 20)
            )),
            None
        );
        let at_limit = format!(
            "Hermes Agent v0.20.0 {}",
            "x".repeat(MAX_OUTPUT_LINE_BYTES - 21)
        );
        assert_eq!(at_limit.len(), MAX_OUTPUT_LINE_BYTES);
        assert!(policy.read_output(&at_limit).is_some());
    }

    #[test]
    fn valid_templates_compile_and_invalid_ones_name_their_rule() {
        for valid in [
            CODEX_LINE,
            CLAUDE_LINE,
            HERMES_LINE,
            "v{version}",
            "{version} cli",
            "{version}!",
        ] {
            assert!(LineTemplate::parse(valid).is_ok(), "{valid:?}");
        }
        let long = format!("{}{{version}}", "a".repeat(MAX_LINE_TEMPLATE_BYTES));
        for (invalid, error) in [
            ("", LineTemplateError::Length),
            (long.as_str(), LineTemplateError::Length),
            ("tool \u{e9}{version}", LineTemplateError::NotPrintable),
            ("tool\t{version}", LineTemplateError::NotPrintable),
            ("tool\n{version}", LineTemplateError::NotPrintable),
            ("tool", LineTemplateError::Version),
            ("{version} {version}", LineTemplateError::Version),
            (" tool {version}", LineTemplateError::EdgeSpace),
            ("tool {version} ", LineTemplateError::EdgeSpace),
            ("tool {version}  {annotation}", LineTemplateError::EdgeSpace),
            ("tool {version}{annotation}", LineTemplateError::Placeholder),
            (
                "{annotation} tool {version}",
                LineTemplateError::Placeholder,
            ),
            (
                "tool {version} {annotation} {annotation}",
                LineTemplateError::Placeholder,
            ),
            ("tool {version} {other}", LineTemplateError::Placeholder),
            ("tool 1{version}", LineTemplateError::PrefixBoundary),
            ("tool.{version}", LineTemplateError::PrefixBoundary),
            ("{version}1", LineTemplateError::SuffixBoundary),
            ("{version}.x", LineTemplateError::SuffixBoundary),
            ("{version}-rc", LineTemplateError::SuffixBoundary),
            ("{version}+x", LineTemplateError::SuffixBoundary),
            ("{version}", LineTemplateError::Unanchored),
            ("{version} {annotation}", LineTemplateError::Unanchored),
        ] {
            assert_eq!(LineTemplate::parse(invalid), Err(error), "{invalid:?}");
        }
    }

    #[test]
    fn an_invalid_template_is_a_field_error_at_policy_construction() {
        for line in ["", "{version}", "tool {version} {other}", "tool"] {
            match VersionProbePolicy::with_line_template(
                vec!["--version".to_owned()],
                "1.0.0",
                "2.0.0",
                line,
            ) {
                Err(VersionProbeError { field, .. }) => {
                    assert_eq!(field, "runtime.version_probe.line", "{line:?}");
                }
                other => panic!("expected a field error for {line:?}, got {other:?}"),
            }
        }
    }

    #[test]
    fn the_bare_grammar_is_unchanged_by_the_template_grammar() {
        let bare = policy();
        assert!(!bare.has_line_template());
        for (output, expected) in [
            ("1.0.2\n", Some("1.0.2")),
            ("  1.0.2  \r\nignored\n", Some("1.0.2")),
            ("\n1.0.2\n", None),
            ("codex-cli 0.160.0", None),
            ("pi 1.0.2\n", None),
            ("1.0.2-beta", None),
            ("", None),
        ] {
            assert_eq!(
                bare.read_output(output).map(|version| version.to_string()),
                expected.map(str::to_owned),
                "{output:?}"
            );
            assert_eq!(
                VersionProbePolicy::parse_output(output).map(|version| version.to_string()),
                expected.map(str::to_owned),
                "{output:?}"
            );
        }
    }

    #[test]
    fn templates_are_literal_text_not_patterns() {
        assert_eq!(line_release(".*{version}", "banana 1.0.0"), None);
        assert_eq!(
            line_release(".*{version}", ".*1.0.0"),
            Some("1.0.0".to_owned())
        );
        assert_eq!(line_release("a|b {version}", "a 1.0.0"), None);
    }

    const BUNDLED_CODEX_LINE: &str = "codex-cli {version}";

    fn prerelease_policy(line: &str) -> VersionProbePolicy {
        VersionProbePolicy::with_prerelease_line_template(
            vec!["--version".to_owned()],
            "0.164.0",
            "1.0.0",
            line,
        )
        .expect("pre-release policy")
    }

    fn prerelease_release(line: &str, output: &str) -> Option<String> {
        prerelease_policy(line)
            .read_output(output)
            .map(|version| version.to_string())
    }

    #[test]
    fn prereleases_parse_by_the_semver_rules() {
        for valid in [
            "0.171.0",
            "0.171.0-alpha",
            "0.171.0-alpha.13.2",
            "0.171.0-0",
            "0.171.0-x.7.z.92",
            "0.171.0-alpha--1",
        ] {
            assert_eq!(
                ProbeVersion::parse_prerelease(valid).map(|version| version.to_string()),
                Some(valid.to_owned()),
                "{valid:?}"
            );
        }
        for invalid in [
            "",
            "0.171",
            "0.171.0-",
            "0.171.0-.alpha",
            "0.171.0-alpha.",
            "0.171.0-alpha..2",
            "0.171.0-alpha_1",
            "0.171.0-alpha 1",
            "0.171.0-alpha+1",
            "0.171.0-alpha.02",
            "0.171.0+build",
            "v0.171.0-alpha.1",
        ] {
            assert_eq!(ProbeVersion::parse_prerelease(invalid), None, "{invalid:?}");
        }
        assert_eq!(ProbeVersion::parse("0.171.0-alpha.13.2"), None);
        assert_eq!(
            ProbeVersion::parse_prerelease("0.171.0")
                .and_then(|version| version.prerelease().map(str::to_owned)),
            None,
            "a bare release carries no pre-release"
        );
    }

    #[test]
    fn prereleases_order_before_their_release() {
        let version = |text: &str| ProbeVersion::parse_prerelease(text).expect(text);
        let ascending = [
            "0.171.0-alpha",
            "0.171.0-alpha.1",
            "0.171.0-alpha.13.2",
            "0.171.0-alpha.13.10",
            "0.171.0-alpha.beta",
            "0.171.0-beta",
            "0.171.0-beta.2",
            "0.171.0-beta.11",
            "0.171.0-rc.1",
            "0.171.0",
        ];
        for (index, text) in ascending.iter().enumerate() {
            for later in &ascending[index + 1..] {
                assert!(version(text) < version(later), "{text} < {later}");
                assert!(version(later) > version(text), "{later} > {text}");
            }
        }
        assert_eq!(version("0.171.0-alpha.13.2"), version("0.171.0-alpha.13.2"));
        assert!(version("0.164.0-alpha.1") < version("0.164.0"));
        assert!(version("1.0.0-alpha.1") < version("1.0.0"));
    }

    #[test]
    fn the_prerelease_grammar_reads_the_bundled_codex_banner() {
        assert_eq!(
            prerelease_release(BUNDLED_CODEX_LINE, "codex-cli 0.171.0-alpha.13.2\n"),
            Some("0.171.0-alpha.13.2".to_owned())
        );
        assert_eq!(
            prerelease_release(BUNDLED_CODEX_LINE, "codex-cli 0.164.0\n"),
            Some("0.164.0".to_owned()),
            "a bare release is still a release"
        );
        assert_eq!(
            prerelease_release(CLAUDE_LINE, "2.1.289-beta (Claude Code)\n"),
            Some("2.1.289-beta".to_owned()),
            "every declared template is read"
        );
        assert_eq!(
            prerelease_release(CODEX_LINE, "codex-cli 0.171.0-alpha.13.2\n"),
            Some("0.171.0-alpha.13.2".to_owned()),
            "the pre-release grammar is what the template is paired with"
        );
        assert_eq!(
            line_release(CODEX_LINE, "codex-cli 0.171.0-alpha.13.2\n"),
            None,
            "the bare template grammar reads no suffix"
        );
        for (line, output) in [
            (BUNDLED_CODEX_LINE, "codex-cli 0.171.0-alpha.13.2+build\n"),
            (BUNDLED_CODEX_LINE, "codex-cli 0.171.0-alpha..2\n"),
            (BUNDLED_CODEX_LINE, "codex-cli 0.171.0-alpha 13\n"),
            (BUNDLED_CODEX_LINE, "codex-cli 00.171.0-alpha\n"),
            (BUNDLED_CODEX_LINE, "codex-cli 0.171.0-\n"),
            (BUNDLED_CODEX_LINE, "codex-cli 0.171.0-beta extra\n"),
        ] {
            assert_eq!(prerelease_release(line, output), None, "{output:?}");
        }
    }

    #[test]
    fn the_prerelease_range_keeps_the_supported_line_and_refuses_the_next_release() {
        let policy = prerelease_policy(BUNDLED_CODEX_LINE);
        let check = |output: &str| {
            policy
                .check_output(output)
                .map(|version| version.to_string())
                .map_err(|refusal| refusal.to_string())
        };
        assert_eq!(
            check("codex-cli 0.171.0-alpha.13.2\n"),
            Ok("0.171.0-alpha.13.2".to_owned()),
            "the CLI the ChatGPT desktop app bundles"
        );
        assert_eq!(check("codex-cli 0.164.0\n"), Ok("0.164.0".to_owned()));
        assert_eq!(
            check("codex-cli 0.164.0-alpha.1\n"),
            Err(
                "version 0.164.0-alpha.1 is a pre-release of 0.164.0, which is below the supported minimum 0.164.0"
                    .to_owned()
            ),
            "a pre-release of the minimum is refused by its suffix alone"
        );
        assert_eq!(
            check("codex-cli 1.0.0-alpha.1\n"),
            Err("version 1.0.0-alpha.1 is outside the supported range [0.164.0, 1.0.0)".to_owned()),
            "a pre-release of the first unsupported release is unsupported"
        );
        assert_eq!(
            check("codex-cli 0.163.0-alpha.1\n"),
            Err(
                "version 0.163.0-alpha.1 is outside the supported range [0.164.0, 1.0.0)"
                    .to_owned()
            )
        );
        for (min, below, field) in [
            ("0.164.0-alpha.1", "1.0.0", "runtime.version_probe.min"),
            ("0.164.0", "1.0.0-rc.1", "runtime.version_probe.below"),
        ] {
            match VersionProbePolicy::with_prerelease_line_template(
                vec!["--version".to_owned()],
                min,
                below,
                BUNDLED_CODEX_LINE,
            ) {
                Err(VersionProbeError {
                    field: reported,
                    reason,
                }) => {
                    assert_eq!(reported, field, "{min:?}..{below:?}");
                    assert_eq!(reason, PRERELEASE_SHAPE);
                }
                other => panic!("expected a field error for {min:?}..{below:?}, got {other:?}"),
            }
        }
    }

    #[test]
    fn the_parser_id_selects_the_release_token() {
        let declaration = |parser: &str| VersionProbeDeclaration {
            parser: parser.to_owned(),
            args: Some(vec!["--version".to_owned()]),
            min: Some("0.164.0".to_owned()),
            below: Some("1.0.0".to_owned()),
            deny: Some(vec!["0.170.0".to_owned()]),
            line: Some(BUNDLED_CODEX_LINE.to_owned()),
        };
        let reads = |parser: &str, output: &str| {
            declaration(parser)
                .policy()
                .expect("policy")
                .expect("a declaration with policy fields")
                .read_output(output)
                .map(|version| version.to_string())
        };
        assert_eq!(
            reads(
                SEMVER_PRERELEASE_LINE_PARSER_ID,
                "codex-cli 0.171.0-alpha.13.2"
            ),
            Some("0.171.0-alpha.13.2".to_owned())
        );
        assert_eq!(
            reads(SEMVER_LINE_PARSER_ID, "codex-cli 0.171.0-alpha.13.2"),
            None
        );
        assert_eq!(
            reads(
                SEMVER_REVISION_LINE_PARSER_ID,
                "codex-cli 0.171.0-alpha.13.2"
            ),
            None
        );
        assert_eq!(
            reads(SEMVER_LINE_PARSER_ID, "codex-cli 0.171.0"),
            Some("0.171.0".to_owned())
        );
    }
}
