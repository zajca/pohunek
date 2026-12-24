//! The optional `[move]` table: what a session move may stage and how long it
//! keeps it.
//!
//! ```toml
//! [move]                                           # optional; every key optional
//! max_part_bytes = 1073741824                      # one part: a bundle or a file
//! max_move_bytes = 4294967296                      # everything of one move
//! max_staging_bytes = 17179869184                  # all staged moves together
//! max_age_days = 7                                 # staged data expires after this
//! max_prepared_bytes = 8589934592                  # everything sent ahead of moves
//! prepared_max_age_days = 7                        # what was received ahead expires
//! git_timeout_ms = 600000                          # one git command of a move
//! stream_idle_timeout_ms = 30000                   # silence that ends a part stream
//! retry_initial_ms = 5000                          # first wait before a peer is asked again
//! retry_max_ms = 300000                            # longest wait between two asks
//! record_max_age_days = 90                         # a settled move is recorded this long
//! max_records = 1000                               # move records kept at most
//! take_over_probes = 3                             # asks before a silent owner counts
//! turn_settle_ms = 10000                           # idle this long ends a turn
//! first_screen_wait_ms = 15000                     # wait for a moved agent's first screen
//! request_max_age_ms = 86400000                    # an unanswered request lapses
//! ```

// Rust guideline compliant 2026-12-22

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::{millis, ConfigError, SECONDS_PER_DAY};

/// Largest accepted byte limit: 1 TiB.
const MAX_MOVE_LIMIT_BYTES: u64 = 1 << 40;
/// Smallest accepted byte limit: 1 MiB.
const MIN_MOVE_LIMIT_BYTES: u64 = 1 << 20;
/// Smallest and largest accepted `move.max_age_days`.
const AGE_DAYS: std::ops::RangeInclusive<u64> = 1..=365;
/// Smallest and largest accepted `move.record_max_age_days`.
const RECORD_AGE_DAYS: std::ops::RangeInclusive<u64> = 1..=3650;
/// Smallest and largest accepted `move.max_records`.
const RECORDS: std::ops::RangeInclusive<u64> = 10..=100_000;
/// Smallest and largest accepted `move.take_over_probes`: one lost packet must
/// not make a host count as silent.
const PROBES: std::ops::RangeInclusive<u64> = 2..=20;
/// Smallest and largest accepted `move.turn_settle_ms`.
const SETTLE_MS: std::ops::RangeInclusive<u64> = 100..=600_000;
/// Smallest and largest accepted `move.first_screen_wait_ms`.
const FIRST_SCREEN_MS: std::ops::RangeInclusive<u64> = 100..=600_000;
/// Smallest and largest accepted `move.request_max_age_ms`.
const REQUEST_AGE_MS: std::ops::RangeInclusive<u64> = 1_000..=604_800_000;
/// Smallest and largest accepted `move.git_timeout_ms`.
const GIT_TIMEOUT_MS: std::ops::RangeInclusive<u64> = 1_000..=86_400_000;

/// Smallest and largest accepted `move.stream_idle_timeout_ms`.
const STREAM_IDLE_TIMEOUT_MS: std::ops::RangeInclusive<u64> = 1_000..=3_600_000;
/// Smallest and largest accepted `move.retry_initial_ms` and `move.retry_max_ms`.
const RETRY_MS: std::ops::RangeInclusive<u64> = 100..=86_400_000;

/// Size, age and time limits of session moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MoveLimits {
    /// Largest part.
    pub max_part_bytes: u64,
    /// Most bytes one move stages.
    pub max_move_bytes: u64,
    /// Most bytes all staged moves hold together.
    pub max_staging_bytes: u64,
    /// Age after which staged data expires.
    pub max_age: Duration,
    /// Most bytes the preparations of one end hold together.
    pub max_prepared_bytes: u64,
    /// Age after which a host drops what was sent ahead to it.
    pub prepared_max_age: Duration,
    /// Longest run of one git command of a move.
    pub git_timeout: Duration,
    /// Longest silence of the stream that carries a part.
    pub stream_idle_timeout: Duration,
    /// First wait before a peer that owes an answer is asked again.
    pub retry_initial: Duration,
    /// Longest wait between two asks; the wait doubles up to it.
    pub retry_max: Duration,
    /// Age after which a settled move is no longer recorded.
    pub record_max_age: Duration,
    /// Move records above which the oldest harmless ones are forgotten early.
    pub max_records: u64,
    /// How often the owner of a session is asked, `retry_initial` apart and
    /// each within `stream_idle_timeout`, before a take-over counts it silent.
    pub take_over_probes: u64,
    /// How long an agent that asked to move has to stay idle before its turn
    /// counts as ended.
    pub turn_settle: Duration,
    /// Longest wait for the first screen of a moved agent; a start that shows
    /// none within it counts as running.
    pub first_screen_wait: Duration,
    /// How long a requested move waits for approval or for its turn to end.
    pub request_max_age: Duration,
}

/// The limits of a host whose `service.toml` names none: a part fits a large
/// repository's first bundle, and staged data lives seven days.
pub const DEFAULT_MOVE_LIMITS: MoveLimits = MoveLimits {
    max_part_bytes: 1 << 30,
    max_move_bytes: 4 << 30,
    max_staging_bytes: 16 << 30,
    max_age: Duration::from_secs(7 * SECONDS_PER_DAY),
    max_prepared_bytes: 8 << 30,
    prepared_max_age: Duration::from_secs(7 * SECONDS_PER_DAY),
    git_timeout: Duration::from_mins(10),
    stream_idle_timeout: Duration::from_secs(30),
    retry_initial: Duration::from_secs(5),
    retry_max: Duration::from_mins(5),
    record_max_age: Duration::from_secs(90 * SECONDS_PER_DAY),
    max_records: 1000,
    take_over_probes: 3,
    turn_settle: Duration::from_secs(10),
    // Past the detector's startup grace and the confirmations of a dialog.
    first_screen_wait: Duration::from_secs(15),
    request_max_age: Duration::from_hours(24),
};

/// The optional `[move]` table: a key is omitted while it equals its default.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RawMoveLimits {
    #[serde(default = "default_part", skip_serializing_if = "is_default_part")]
    max_part_bytes: u64,
    #[serde(default = "default_move", skip_serializing_if = "is_default_move")]
    max_move_bytes: u64,
    #[serde(
        default = "default_staging",
        skip_serializing_if = "is_default_staging"
    )]
    max_staging_bytes: u64,
    #[serde(default = "default_age", skip_serializing_if = "is_default_age")]
    max_age_days: u64,
    #[serde(
        default = "default_prepared",
        skip_serializing_if = "is_default_prepared"
    )]
    max_prepared_bytes: u64,
    #[serde(
        default = "default_prepared_age",
        skip_serializing_if = "is_default_prepared_age"
    )]
    prepared_max_age_days: u64,
    #[serde(
        default = "default_timeout",
        skip_serializing_if = "is_default_timeout"
    )]
    git_timeout_ms: u64,
    #[serde(default = "default_idle", skip_serializing_if = "is_default_idle")]
    stream_idle_timeout_ms: u64,
    #[serde(
        default = "default_retry_initial",
        skip_serializing_if = "is_default_retry_initial"
    )]
    retry_initial_ms: u64,
    #[serde(
        default = "default_retry_max",
        skip_serializing_if = "is_default_retry_max"
    )]
    retry_max_ms: u64,
    #[serde(
        default = "default_record_age",
        skip_serializing_if = "is_default_record_age"
    )]
    record_max_age_days: u64,
    #[serde(
        default = "default_records",
        skip_serializing_if = "is_default_records"
    )]
    max_records: u64,
    #[serde(default = "default_probes", skip_serializing_if = "is_default_probes")]
    take_over_probes: u64,
    #[serde(default = "default_settle", skip_serializing_if = "is_default_settle")]
    turn_settle_ms: u64,
    #[serde(
        default = "default_first_screen",
        skip_serializing_if = "is_default_first_screen"
    )]
    first_screen_wait_ms: u64,
    #[serde(
        default = "default_request_age",
        skip_serializing_if = "is_default_request_age"
    )]
    request_max_age_ms: u64,
}

impl RawMoveLimits {
    /// Whether every key equals its default, so the whole table is omitted.
    pub(crate) fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// A value of every key that is not its default, used only to derive the
    /// set of known keys.
    pub(crate) fn known_keys_sample() -> Self {
        Self {
            max_part_bytes: default_part() + 1,
            max_move_bytes: default_move() + 1,
            max_staging_bytes: default_staging() + 1,
            max_age_days: default_age() + 1,
            max_prepared_bytes: default_prepared() + 1,
            prepared_max_age_days: default_prepared_age() + 1,
            git_timeout_ms: default_timeout() + 1,
            stream_idle_timeout_ms: default_idle() + 1,
            retry_initial_ms: default_retry_initial() + 1,
            retry_max_ms: default_retry_max() + 1,
            record_max_age_days: default_record_age() + 1,
            max_records: default_records() + 1,
            take_over_probes: default_probes() + 1,
            turn_settle_ms: default_settle() + 1,
            first_screen_wait_ms: default_first_screen() + 1,
            request_max_age_ms: default_request_age() + 1,
        }
    }

    /// The validated limits.
    pub(crate) fn typed(&self) -> Result<MoveLimits, ConfigError> {
        let bytes = MIN_MOVE_LIMIT_BYTES..=MAX_MOVE_LIMIT_BYTES;
        for (key, value, range) in [
            ("move.max_part_bytes", self.max_part_bytes, bytes),
            (
                "move.max_move_bytes",
                self.max_move_bytes,
                self.max_part_bytes..=MAX_MOVE_LIMIT_BYTES,
            ),
            (
                "move.max_staging_bytes",
                self.max_staging_bytes,
                self.max_move_bytes..=MAX_MOVE_LIMIT_BYTES,
            ),
            ("move.max_age_days", self.max_age_days, AGE_DAYS),
            (
                "move.max_prepared_bytes",
                self.max_prepared_bytes,
                MIN_MOVE_LIMIT_BYTES..=MAX_MOVE_LIMIT_BYTES,
            ),
            (
                "move.prepared_max_age_days",
                self.prepared_max_age_days,
                AGE_DAYS,
            ),
            ("move.git_timeout_ms", self.git_timeout_ms, GIT_TIMEOUT_MS),
            (
                "move.stream_idle_timeout_ms",
                self.stream_idle_timeout_ms,
                STREAM_IDLE_TIMEOUT_MS,
            ),
            ("move.retry_initial_ms", self.retry_initial_ms, RETRY_MS),
            (
                "move.retry_max_ms",
                self.retry_max_ms,
                self.retry_initial_ms..=*RETRY_MS.end(),
            ),
            (
                "move.record_max_age_days",
                self.record_max_age_days,
                RECORD_AGE_DAYS,
            ),
            ("move.max_records", self.max_records, RECORDS),
            ("move.take_over_probes", self.take_over_probes, PROBES),
            ("move.turn_settle_ms", self.turn_settle_ms, SETTLE_MS),
            (
                "move.first_screen_wait_ms",
                self.first_screen_wait_ms,
                FIRST_SCREEN_MS,
            ),
            (
                "move.request_max_age_ms",
                self.request_max_age_ms,
                REQUEST_AGE_MS,
            ),
        ] {
            if !range.contains(&value) {
                return Err(ConfigError::OutOfRange {
                    key,
                    value,
                    min: *range.start(),
                    max: *range.end(),
                });
            }
        }
        Ok(MoveLimits {
            max_part_bytes: self.max_part_bytes,
            max_move_bytes: self.max_move_bytes,
            max_staging_bytes: self.max_staging_bytes,
            max_age: Duration::from_secs(self.max_age_days * SECONDS_PER_DAY),
            max_prepared_bytes: self.max_prepared_bytes,
            prepared_max_age: Duration::from_secs(self.prepared_max_age_days * SECONDS_PER_DAY),
            git_timeout: Duration::from_millis(self.git_timeout_ms),
            stream_idle_timeout: Duration::from_millis(self.stream_idle_timeout_ms),
            retry_initial: Duration::from_millis(self.retry_initial_ms),
            retry_max: Duration::from_millis(self.retry_max_ms),
            record_max_age: Duration::from_secs(self.record_max_age_days * SECONDS_PER_DAY),
            max_records: self.max_records,
            take_over_probes: self.take_over_probes,
            turn_settle: Duration::from_millis(self.turn_settle_ms),
            first_screen_wait: Duration::from_millis(self.first_screen_wait_ms),
            request_max_age: Duration::from_millis(self.request_max_age_ms),
        })
    }
}

impl Default for RawMoveLimits {
    fn default() -> Self {
        Self::from(DEFAULT_MOVE_LIMITS)
    }
}

impl From<MoveLimits> for RawMoveLimits {
    fn from(limits: MoveLimits) -> Self {
        Self {
            max_part_bytes: limits.max_part_bytes,
            max_move_bytes: limits.max_move_bytes,
            max_staging_bytes: limits.max_staging_bytes,
            max_age_days: limits.max_age.as_secs() / SECONDS_PER_DAY,
            max_prepared_bytes: limits.max_prepared_bytes,
            prepared_max_age_days: limits.prepared_max_age.as_secs() / SECONDS_PER_DAY,
            git_timeout_ms: millis(limits.git_timeout),
            stream_idle_timeout_ms: millis(limits.stream_idle_timeout),
            retry_initial_ms: millis(limits.retry_initial),
            retry_max_ms: millis(limits.retry_max),
            record_max_age_days: limits.record_max_age.as_secs() / SECONDS_PER_DAY,
            max_records: limits.max_records,
            take_over_probes: limits.take_over_probes,
            turn_settle_ms: millis(limits.turn_settle),
            first_screen_wait_ms: millis(limits.first_screen_wait),
            request_max_age_ms: millis(limits.request_max_age),
        }
    }
}

fn default_part() -> u64 {
    DEFAULT_MOVE_LIMITS.max_part_bytes
}
fn default_move() -> u64 {
    DEFAULT_MOVE_LIMITS.max_move_bytes
}
fn default_staging() -> u64 {
    DEFAULT_MOVE_LIMITS.max_staging_bytes
}
fn default_age() -> u64 {
    DEFAULT_MOVE_LIMITS.max_age.as_secs() / SECONDS_PER_DAY
}
fn default_prepared() -> u64 {
    DEFAULT_MOVE_LIMITS.max_prepared_bytes
}
fn default_prepared_age() -> u64 {
    DEFAULT_MOVE_LIMITS.prepared_max_age.as_secs() / SECONDS_PER_DAY
}
fn default_timeout() -> u64 {
    millis(DEFAULT_MOVE_LIMITS.git_timeout)
}
fn default_idle() -> u64 {
    millis(DEFAULT_MOVE_LIMITS.stream_idle_timeout)
}

fn default_retry_initial() -> u64 {
    millis(DEFAULT_MOVE_LIMITS.retry_initial)
}
fn default_retry_max() -> u64 {
    millis(DEFAULT_MOVE_LIMITS.retry_max)
}
fn default_record_age() -> u64 {
    DEFAULT_MOVE_LIMITS.record_max_age.as_secs() / SECONDS_PER_DAY
}
fn default_probes() -> u64 {
    DEFAULT_MOVE_LIMITS.take_over_probes
}
fn default_records() -> u64 {
    DEFAULT_MOVE_LIMITS.max_records
}
fn default_settle() -> u64 {
    millis(DEFAULT_MOVE_LIMITS.turn_settle)
}
fn default_first_screen() -> u64 {
    millis(DEFAULT_MOVE_LIMITS.first_screen_wait)
}
fn default_request_age() -> u64 {
    millis(DEFAULT_MOVE_LIMITS.request_max_age)
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes the field by reference"
)]
fn is_default_part(value: &u64) -> bool {
    *value == default_part()
}
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes the field by reference"
)]
fn is_default_move(value: &u64) -> bool {
    *value == default_move()
}
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes the field by reference"
)]
fn is_default_staging(value: &u64) -> bool {
    *value == default_staging()
}
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes the field by reference"
)]
fn is_default_age(value: &u64) -> bool {
    *value == default_age()
}
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes the field by reference"
)]
fn is_default_prepared(value: &u64) -> bool {
    *value == default_prepared()
}
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes the field by reference"
)]
fn is_default_prepared_age(value: &u64) -> bool {
    *value == default_prepared_age()
}
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes the field by reference"
)]
fn is_default_timeout(value: &u64) -> bool {
    *value == default_timeout()
}
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes the field by reference"
)]
fn is_default_idle(value: &u64) -> bool {
    *value == default_idle()
}
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes the field by reference"
)]
fn is_default_retry_initial(value: &u64) -> bool {
    *value == default_retry_initial()
}
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes the field by reference"
)]
fn is_default_retry_max(value: &u64) -> bool {
    *value == default_retry_max()
}
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes the field by reference"
)]
fn is_default_record_age(value: &u64) -> bool {
    *value == default_record_age()
}
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes the field by reference"
)]
fn is_default_records(value: &u64) -> bool {
    *value == default_records()
}
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes the field by reference"
)]
fn is_default_probes(value: &u64) -> bool {
    *value == default_probes()
}
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes the field by reference"
)]
fn is_default_settle(value: &u64) -> bool {
    *value == default_settle()
}
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes the field by reference"
)]
fn is_default_request_age(value: &u64) -> bool {
    *value == default_request_age()
}
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes the field by reference"
)]
fn is_default_first_screen(value: &u64) -> bool {
    *value == default_first_screen()
}
