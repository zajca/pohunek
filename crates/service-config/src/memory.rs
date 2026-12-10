//! The optional `[memory_bounds]` and `[memory_watch]` tables of `service.toml`.
//!
//! `[memory_bounds]` limits the memory of each worker generation unit and of the
//! sessions slice on systemd hosts. Every key is optional and an absent key means
//! no bound. A bound is a byte count with an optional `K`, `M`, `G` or `T` suffix
//! (base 1024) or `<1..=100>%` of physical memory, as in `systemd.resource-control(5)`;
//! the writer records it in that canonical form.
//!
//! `[memory_watch]` configures the daemon's host memory pressure watcher. Every
//! key is optional and a value equal to its default is not written.
//!
//! Both tables are additive: they need no schema bump, and a release that does
//! not know them reports them as unknown tables and keeps them in place.

use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::ConfigError;

// Rust guideline compliant 2026-12-10

/// Smallest accepted byte count of a `[memory_bounds]` value.
///
/// Below 256 MiB a worker and the agent it supervises cannot start, so the bound
/// would only produce kills.
pub const MIN_MEMORY_BOUND_BYTES: u64 = 256 * BYTES_PER_MIB;

const BYTES_PER_KIB: u64 = 1024;
const BYTES_PER_MIB: u64 = BYTES_PER_KIB * 1024;
const BYTES_PER_GIB: u64 = BYTES_PER_MIB * 1024;
const BYTES_PER_TIB: u64 = BYTES_PER_GIB * 1024;

/// Largest accepted `<N>%` of a memory bound.
const MAX_BOUND_PERCENT: u8 = 100;

/// Smallest accepted `memory_watch.sample_interval_ms`.
///
/// Five seconds keeps the sampling cost (a few small file reads per live
/// session) negligible and still reacts within one human-visible window.
pub const MIN_MEMORY_SAMPLE_INTERVAL_MS: u64 = 5_000;

/// Largest accepted `memory_watch.sample_interval_ms`: ten minutes, beyond which
/// a pressure episode could start and end unseen.
pub const MAX_MEMORY_SAMPLE_INTERVAL_MS: u64 = 600_000;

/// Smallest accepted `memory_watch.confirm_samples` and `memory_watch.top_sessions`.
pub const MIN_MEMORY_WATCH_COUNT: u32 = 1;

/// Largest accepted `memory_watch.confirm_samples` and `memory_watch.top_sessions`.
pub const MAX_MEMORY_WATCH_COUNT: u32 = 10;

/// Smallest accepted `memory_watch` percentage threshold.
pub const MIN_MEMORY_WATCH_PERCENT: u8 = 1;

/// Largest accepted `memory_watch` percentage threshold.
pub const MAX_MEMORY_WATCH_PERCENT: u8 = 100;

/// Largest accepted `memory_watch.clear_margin_percent`.
pub const MAX_MEMORY_CLEAR_MARGIN_PERCENT: u8 = 50;

/// Pressure watcher settings used when `[memory_watch]` names none.
///
/// The watcher is on by default: a warning before the host runs out of memory is
/// the point of the feature. A sample every 30 s with two confirming samples
/// notices a sustained squeeze within a minute and ignores a single allocation
/// spike. 15% available memory or 25% free swap is the warning line, 5% or 10%
/// the critical one. Pressure stall information of 20% (some) or 10% (full) over
/// 60 s means tasks are already waiting for memory. A level clears only 5
/// percentage points past its threshold, so a value hovering at a line does not
/// flap. The three heaviest sessions fit a notification body.
pub const DEFAULT_MEMORY_WATCH: MemoryWatch = MemoryWatch {
    enabled: true,
    sample_interval: Duration::from_secs(30),
    available_warn_percent: 15,
    available_critical_percent: 5,
    swap_free_warn_percent: 25,
    swap_free_critical_percent: 10,
    psi_some_avg60_warn_percent: 20,
    psi_full_avg60_critical_percent: 10,
    clear_margin_percent: 5,
    confirm_samples: 2,
    top_sessions: 3,
};

/// One memory bound: bytes, or a percentage of physical memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MemoryBound {
    /// An absolute byte count.
    Bytes(u64),
    /// A percentage of physical memory, `1..=100`.
    Percent(u8),
}

impl MemoryBound {
    /// Parses a bound recorded under `key`.
    ///
    /// # Errors
    ///
    /// Fails with [`ConfigError::InvalidMemoryBound`] when the text is not a
    /// byte count or a percentage, and with [`ConfigError::MemoryBoundTooSmall`]
    /// when a byte count is below [`MIN_MEMORY_BOUND_BYTES`]. The text is never
    /// echoed.
    pub fn parse(key: &'static str, text: &str) -> Result<Self, ConfigError> {
        let invalid = |reason: &'static str| ConfigError::InvalidMemoryBound { key, reason };
        if let Some(digits) = text.strip_suffix('%') {
            let percent = parse_digits(digits).ok_or_else(|| invalid("not a number"))?;
            return match u8::try_from(percent) {
                Ok(value) if (1..=MAX_BOUND_PERCENT).contains(&value) => Ok(Self::Percent(value)),
                _ => Err(invalid("percentage outside 1..=100")),
            };
        }
        let (digits, unit) = match text.chars().last() {
            Some('K') => (&text[..text.len() - 1], BYTES_PER_KIB),
            Some('M') => (&text[..text.len() - 1], BYTES_PER_MIB),
            Some('G') => (&text[..text.len() - 1], BYTES_PER_GIB),
            Some('T') => (&text[..text.len() - 1], BYTES_PER_TIB),
            _ => (text, 1),
        };
        let count = parse_digits(digits).ok_or_else(|| invalid("not a number"))?;
        let bytes = count
            .checked_mul(unit)
            .ok_or_else(|| invalid("byte count overflows"))?;
        // A swap bound may be zero, which forbids swap; every other bound must
        // leave room for a worker and its agent.
        let minimum = if key.ends_with("swap_max") {
            0
        } else {
            MIN_MEMORY_BOUND_BYTES
        };
        if bytes < minimum {
            return Err(ConfigError::MemoryBoundTooSmall {
                key,
                min_bytes: MIN_MEMORY_BOUND_BYTES,
            });
        }
        Ok(Self::Bytes(bytes))
    }

    /// Resolves the bound to bytes against `total_memory_bytes` of physical memory.
    ///
    /// A percentage rounds down; a result of zero never occurs for a total of at
    /// least 100 bytes.
    #[must_use]
    pub fn resolve(self, total_memory_bytes: u64) -> u64 {
        match self {
            Self::Bytes(bytes) => bytes,
            Self::Percent(percent) => {
                let scaled = u128::from(total_memory_bytes) * u128::from(percent) / 100;
                u64::try_from(scaled).unwrap_or(u64::MAX)
            }
        }
    }

    /// Whether `self` is at most `other`, or `None` when the two are not
    /// comparable without knowing the physical memory (bytes against a percentage).
    #[must_use]
    pub fn at_most(self, other: Self) -> Option<bool> {
        match (self, other) {
            (Self::Bytes(left), Self::Bytes(right)) => Some(left <= right),
            (Self::Percent(left), Self::Percent(right)) => Some(left <= right),
            _ => None,
        }
    }
}

impl fmt::Display for MemoryBound {
    /// Writes the canonical form: the largest unit that divides the byte count.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Percent(percent) => write!(f, "{percent}%"),
            Self::Bytes(bytes) => {
                for (unit, suffix) in [
                    (BYTES_PER_TIB, 'T'),
                    (BYTES_PER_GIB, 'G'),
                    (BYTES_PER_MIB, 'M'),
                    (BYTES_PER_KIB, 'K'),
                ] {
                    if bytes.is_multiple_of(unit) {
                        return write!(f, "{}{suffix}", bytes / unit);
                    }
                }
                write!(f, "{bytes}")
            }
        }
    }
}

/// Parses a non-empty run of ASCII digits.
fn parse_digits(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// The `[memory_bounds]` table: bounds of each worker generation unit
/// (`session_*`) and of the sessions slice (`slice_*`). `None` means no bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct MemoryBounds {
    /// `MemoryHigh` of each worker generation unit.
    pub session_high: Option<MemoryBound>,
    /// `MemoryMax` of each worker generation unit.
    pub session_max: Option<MemoryBound>,
    /// `MemorySwapMax` of each worker generation unit.
    pub session_swap_max: Option<MemoryBound>,
    /// `MemoryHigh` of the sessions slice.
    pub slice_high: Option<MemoryBound>,
    /// `MemoryMax` of the sessions slice.
    pub slice_max: Option<MemoryBound>,
    /// `MemorySwapMax` of the sessions slice.
    pub slice_swap_max: Option<MemoryBound>,
}

impl MemoryBounds {
    /// Whether no bound is configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Checks the ordering of related bounds; each value was validated when parsed.
    pub(crate) fn validate(&self) -> Result<(), ConfigError> {
        let pairs = [
            (
                self.session_high,
                "memory_bounds.session_high",
                self.session_max,
                "memory_bounds.session_max",
            ),
            (
                self.slice_high,
                "memory_bounds.slice_high",
                self.slice_max,
                "memory_bounds.slice_max",
            ),
            (
                self.session_max,
                "memory_bounds.session_max",
                self.slice_max,
                "memory_bounds.slice_max",
            ),
            (
                self.session_swap_max,
                "memory_bounds.session_swap_max",
                self.slice_swap_max,
                "memory_bounds.slice_swap_max",
            ),
        ];
        for (smaller, key, larger, limit) in pairs {
            if let (Some(smaller), Some(larger)) = (smaller, larger) {
                if smaller.at_most(larger) == Some(false) {
                    return Err(ConfigError::InconsistentMemorySettings { key, limit });
                }
            }
        }
        Ok(())
    }
}

/// The `[memory_watch]` table: thresholds of the host memory pressure watcher.
///
/// [`ServiceConfig::new`](crate::ServiceConfig::new) keeps every value within the
/// documented bounds and each critical threshold on the safe side of its warning
/// threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MemoryWatch {
    /// Whether the daemon samples memory at all.
    pub enabled: bool,
    /// Time between two samples; a whole number of milliseconds within
    /// [`MIN_MEMORY_SAMPLE_INTERVAL_MS`]`..=`[`MAX_MEMORY_SAMPLE_INTERVAL_MS`].
    pub sample_interval: Duration,
    /// `MemAvailable / MemTotal` at or below this percentage is a warning.
    pub available_warn_percent: u8,
    /// `MemAvailable / MemTotal` at or below this percentage is critical.
    pub available_critical_percent: u8,
    /// `SwapFree / SwapTotal` at or below this percentage is a warning; ignored
    /// without swap.
    pub swap_free_warn_percent: u8,
    /// `SwapFree / SwapTotal` at or below this percentage is critical.
    pub swap_free_critical_percent: u8,
    /// Pressure stall `some avg60` at or above this percentage is a warning;
    /// ignored without pressure stall information.
    pub psi_some_avg60_warn_percent: u8,
    /// Pressure stall `full avg60` at or above this percentage is critical.
    pub psi_full_avg60_critical_percent: u8,
    /// Percentage points a signal must be past its threshold before a level clears.
    pub clear_margin_percent: u8,
    /// Consecutive samples that must cross a level before it is entered.
    pub confirm_samples: u32,
    /// Sessions a notification names.
    pub top_sessions: u32,
}

impl Default for MemoryWatch {
    fn default() -> Self {
        DEFAULT_MEMORY_WATCH
    }
}

impl MemoryWatch {
    /// Checks every bound and the ordering of each warning and critical pair.
    pub(crate) fn validate(&self) -> Result<(), ConfigError> {
        let interval_ms = u64::try_from(self.sample_interval.as_millis()).unwrap_or(u64::MAX);
        if !(MIN_MEMORY_SAMPLE_INTERVAL_MS..=MAX_MEMORY_SAMPLE_INTERVAL_MS).contains(&interval_ms)
            || !self.sample_interval.as_nanos().is_multiple_of(1_000_000)
        {
            return Err(ConfigError::OutOfRange {
                key: "memory_watch.sample_interval_ms",
                value: interval_ms,
                min: MIN_MEMORY_SAMPLE_INTERVAL_MS,
                max: MAX_MEMORY_SAMPLE_INTERVAL_MS,
            });
        }
        let percents = [
            (
                "memory_watch.available_warn_percent",
                self.available_warn_percent,
            ),
            (
                "memory_watch.available_critical_percent",
                self.available_critical_percent,
            ),
            (
                "memory_watch.swap_free_warn_percent",
                self.swap_free_warn_percent,
            ),
            (
                "memory_watch.swap_free_critical_percent",
                self.swap_free_critical_percent,
            ),
            (
                "memory_watch.psi_some_avg60_warn_percent",
                self.psi_some_avg60_warn_percent,
            ),
            (
                "memory_watch.psi_full_avg60_critical_percent",
                self.psi_full_avg60_critical_percent,
            ),
        ];
        for (key, value) in percents {
            if !(MIN_MEMORY_WATCH_PERCENT..=MAX_MEMORY_WATCH_PERCENT).contains(&value) {
                return Err(ConfigError::OutOfRange {
                    key,
                    value: u64::from(value),
                    min: u64::from(MIN_MEMORY_WATCH_PERCENT),
                    max: u64::from(MAX_MEMORY_WATCH_PERCENT),
                });
            }
        }
        if self.clear_margin_percent > MAX_MEMORY_CLEAR_MARGIN_PERCENT {
            return Err(ConfigError::OutOfRange {
                key: "memory_watch.clear_margin_percent",
                value: u64::from(self.clear_margin_percent),
                min: 0,
                max: u64::from(MAX_MEMORY_CLEAR_MARGIN_PERCENT),
            });
        }
        for (key, value) in [
            ("memory_watch.confirm_samples", self.confirm_samples),
            ("memory_watch.top_sessions", self.top_sessions),
        ] {
            if !(MIN_MEMORY_WATCH_COUNT..=MAX_MEMORY_WATCH_COUNT).contains(&value) {
                return Err(ConfigError::OutOfRange {
                    key,
                    value: u64::from(value),
                    min: u64::from(MIN_MEMORY_WATCH_COUNT),
                    max: u64::from(MAX_MEMORY_WATCH_COUNT),
                });
            }
        }
        // Critical lies strictly below warning for the "available" signals, and
        // a level must be able to clear: threshold plus margin stays within 100%.
        if self.available_critical_percent >= self.available_warn_percent {
            return Err(ConfigError::InconsistentMemorySettings {
                key: "memory_watch.available_critical_percent",
                limit: "memory_watch.available_warn_percent",
            });
        }
        if self.swap_free_critical_percent >= self.swap_free_warn_percent {
            return Err(ConfigError::InconsistentMemorySettings {
                key: "memory_watch.swap_free_critical_percent",
                limit: "memory_watch.swap_free_warn_percent",
            });
        }
        self.validate_clearing()
    }

    /// Every level must be able to clear: an "available" or "free swap"
    /// threshold plus the margin stays within 100%, and a pressure threshold
    /// lies strictly above the margin.
    fn validate_clearing(&self) -> Result<(), ConfigError> {
        let margin = u16::from(self.clear_margin_percent);
        let clear_limits = [
            (
                "memory_watch.available_warn_percent",
                u16::from(self.available_warn_percent) + margin,
            ),
            (
                "memory_watch.swap_free_warn_percent",
                u16::from(self.swap_free_warn_percent) + margin,
            ),
        ];
        for (key, clears_at) in clear_limits {
            if clears_at > u16::from(MAX_MEMORY_WATCH_PERCENT) {
                return Err(ConfigError::InconsistentMemorySettings {
                    key,
                    limit: "memory_watch.clear_margin_percent",
                });
            }
        }
        // A pressure level clears below its threshold minus the margin, which
        // only exists for a threshold strictly above the margin.
        for (key, threshold) in [
            (
                "memory_watch.psi_some_avg60_warn_percent",
                self.psi_some_avg60_warn_percent,
            ),
            (
                "memory_watch.psi_full_avg60_critical_percent",
                self.psi_full_avg60_critical_percent,
            ),
        ] {
            if threshold <= self.clear_margin_percent {
                return Err(ConfigError::InconsistentMemorySettings {
                    key,
                    limit: "memory_watch.clear_margin_percent",
                });
            }
        }
        Ok(())
    }
}

/// On-disk `[memory_bounds]` table; every key is optional and an absent key is
/// no bound.
#[derive(Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub(crate) struct RawMemoryBounds {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_high: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_max: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_swap_max: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    slice_high: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    slice_max: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    slice_swap_max: Option<String>,
}

impl RawMemoryBounds {
    /// Whether no key is set, so the whole table is omitted.
    pub(crate) fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// A table with every key set, used only to derive the set of known keys.
    pub(crate) fn known_keys_sample() -> Self {
        let value = || Some(String::new());
        Self {
            session_high: value(),
            session_max: value(),
            session_swap_max: value(),
            slice_high: value(),
            slice_max: value(),
            slice_swap_max: value(),
        }
    }

    /// Parses and validates the table.
    pub(crate) fn typed(&self) -> Result<MemoryBounds, ConfigError> {
        let parse = |key: &'static str, text: &Option<String>| {
            text.as_deref()
                .map(|text| MemoryBound::parse(key, text))
                .transpose()
        };
        let bounds = MemoryBounds {
            session_high: parse("memory_bounds.session_high", &self.session_high)?,
            session_max: parse("memory_bounds.session_max", &self.session_max)?,
            session_swap_max: parse("memory_bounds.session_swap_max", &self.session_swap_max)?,
            slice_high: parse("memory_bounds.slice_high", &self.slice_high)?,
            slice_max: parse("memory_bounds.slice_max", &self.slice_max)?,
            slice_swap_max: parse("memory_bounds.slice_swap_max", &self.slice_swap_max)?,
        };
        bounds.validate()?;
        Ok(bounds)
    }
}

impl From<MemoryBounds> for RawMemoryBounds {
    fn from(bounds: MemoryBounds) -> Self {
        let text = |bound: Option<MemoryBound>| bound.map(|bound| bound.to_string());
        Self {
            session_high: text(bounds.session_high),
            session_max: text(bounds.session_max),
            session_swap_max: text(bounds.session_swap_max),
            slice_high: text(bounds.slice_high),
            slice_max: text(bounds.slice_max),
            slice_swap_max: text(bounds.slice_swap_max),
        }
    }
}

/// On-disk `[memory_watch]` table; every key is optional and omitted while it
/// equals its default.
#[derive(Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub(crate) struct RawMemoryWatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sample_interval_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    available_warn_percent: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    available_critical_percent: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    swap_free_warn_percent: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    swap_free_critical_percent: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    psi_some_avg60_warn_percent: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    psi_full_avg60_critical_percent: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    clear_margin_percent: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    confirm_samples: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    top_sessions: Option<u32>,
}

impl RawMemoryWatch {
    /// Whether no key is set, so the whole table is omitted.
    pub(crate) fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// A table with every key set, used only to derive the set of known keys.
    pub(crate) fn known_keys_sample() -> Self {
        Self {
            enabled: Some(true),
            sample_interval_ms: Some(0),
            available_warn_percent: Some(0),
            available_critical_percent: Some(0),
            swap_free_warn_percent: Some(0),
            swap_free_critical_percent: Some(0),
            psi_some_avg60_warn_percent: Some(0),
            psi_full_avg60_critical_percent: Some(0),
            clear_margin_percent: Some(0),
            confirm_samples: Some(0),
            top_sessions: Some(0),
        }
    }

    /// Fills every absent key with its default and validates the result.
    pub(crate) fn typed(&self) -> Result<MemoryWatch, ConfigError> {
        let default = DEFAULT_MEMORY_WATCH;
        let watch = MemoryWatch {
            enabled: self.enabled.unwrap_or(default.enabled),
            sample_interval: self
                .sample_interval_ms
                .map_or(default.sample_interval, Duration::from_millis),
            available_warn_percent: self
                .available_warn_percent
                .unwrap_or(default.available_warn_percent),
            available_critical_percent: self
                .available_critical_percent
                .unwrap_or(default.available_critical_percent),
            swap_free_warn_percent: self
                .swap_free_warn_percent
                .unwrap_or(default.swap_free_warn_percent),
            swap_free_critical_percent: self
                .swap_free_critical_percent
                .unwrap_or(default.swap_free_critical_percent),
            psi_some_avg60_warn_percent: self
                .psi_some_avg60_warn_percent
                .unwrap_or(default.psi_some_avg60_warn_percent),
            psi_full_avg60_critical_percent: self
                .psi_full_avg60_critical_percent
                .unwrap_or(default.psi_full_avg60_critical_percent),
            clear_margin_percent: self
                .clear_margin_percent
                .unwrap_or(default.clear_margin_percent),
            confirm_samples: self.confirm_samples.unwrap_or(default.confirm_samples),
            top_sessions: self.top_sessions.unwrap_or(default.top_sessions),
        };
        watch.validate()?;
        Ok(watch)
    }
}

/// `value` unless it equals `default`: a value equal to its default is not
/// written, so a file without a deliberate setting stays readable by a release
/// that predates the table.
fn differing<T: PartialEq + Copy>(value: T, default: T) -> Option<T> {
    (value != default).then_some(value)
}

impl From<MemoryWatch> for RawMemoryWatch {
    fn from(watch: MemoryWatch) -> Self {
        let default = DEFAULT_MEMORY_WATCH;
        Self {
            enabled: differing(watch.enabled, default.enabled),
            sample_interval_ms: differing(watch.sample_interval, default.sample_interval)
                .map(|interval| u64::try_from(interval.as_millis()).unwrap_or(u64::MAX)),
            available_warn_percent: differing(
                watch.available_warn_percent,
                default.available_warn_percent,
            ),
            available_critical_percent: differing(
                watch.available_critical_percent,
                default.available_critical_percent,
            ),
            swap_free_warn_percent: differing(
                watch.swap_free_warn_percent,
                default.swap_free_warn_percent,
            ),
            swap_free_critical_percent: differing(
                watch.swap_free_critical_percent,
                default.swap_free_critical_percent,
            ),
            psi_some_avg60_warn_percent: differing(
                watch.psi_some_avg60_warn_percent,
                default.psi_some_avg60_warn_percent,
            ),
            psi_full_avg60_critical_percent: differing(
                watch.psi_full_avg60_critical_percent,
                default.psi_full_avg60_critical_percent,
            ),
            clear_margin_percent: differing(
                watch.clear_margin_percent,
                default.clear_margin_percent,
            ),
            confirm_samples: differing(watch.confirm_samples, default.confirm_samples),
            top_sessions: differing(watch.top_sessions, default.top_sessions),
        }
    }
}
