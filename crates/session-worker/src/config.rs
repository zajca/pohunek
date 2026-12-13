//! Defines validated worker runtime policy.

// Rust guideline compliant 2026-10-13

use std::time::Duration;

use pohunek_worker_protocol::MAX_DATA_PAYLOAD_BYTES;

/// Default bootstrap window before an uninitialized worker exits.
pub(crate) const DEFAULT_INITIALIZE_DEADLINE: Duration = Duration::from_secs(30);
/// Default raw-output history budget inherited from daemon-owned PTYs.
pub(crate) const DEFAULT_HISTORY_BYTES: usize = 10_000_000;
/// Default memory budget for one output subscriber.
pub(crate) const DEFAULT_SUBSCRIBER_BYTES: usize = 1_000_000;
/// Default maximum private-protocol data payload.
pub(crate) const DEFAULT_DATA_PAYLOAD_BYTES: usize = 64 * 1024;
/// Default number of output events one attach or output stream queues for its
/// writer; a slower client lets the subscriber's own bounded queue overflow
/// into a repaint instead.
pub(crate) const DEFAULT_ATTACH_OUTPUT_QUEUE_EVENTS: usize = 8;
/// Default number of input acknowledgements one attach stream holds back
/// behind a blocked output write before it stops reading input frames.
pub(crate) const DEFAULT_ATTACH_ACK_BACKLOG: usize = 1_024;
/// Default maximum private-protocol JSON line.
pub(crate) const DEFAULT_CONTROL_LINE_BYTES: usize = 64 * 1024;
/// Default lifetime of a one-use data-stream token.
pub(crate) const DEFAULT_DATA_TOKEN_TTL: Duration = Duration::from_secs(10);
/// Default number of completed input plans retained for exact deduplication.
pub(crate) const DEFAULT_INPUT_DEDUP_ENTRIES: usize = 4_096;
/// Default graceful stop window before hard termination, shared with the daemon.
pub(crate) const DEFAULT_STOP_GRACE: Duration = pohunek_service_config::DEFAULT_STOP_GRACE;
/// Default wait for the root's death after hard termination, shared with the
/// daemon.
pub(crate) const DEFAULT_KILL_REAP_DEADLINE: Duration =
    pohunek_service_config::DEFAULT_KILL_REAP_DEADLINE;
/// Default window for descendants to finish writing after the root exits.
pub(crate) const DEFAULT_POST_EXIT_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);
/// Default wait for a durable terminal commit before acknowledging stop,
/// shared with the daemon.
pub(crate) const DEFAULT_TERMINAL_COMMIT_WAIT_TIMEOUT: Duration =
    pohunek_service_config::DEFAULT_TERMINAL_COMMIT_WAIT;
/// Default final-screen retention while the daemon is unavailable.
pub(crate) const DEFAULT_TERMINAL_RETENTION: Duration = Duration::from_hours(24);
/// Default maximum time occupied by one stalled observation request.
///
/// Disconnect is observed on the dedicated stream, while this deliberately
/// short ceiling bounds peers that remain connected without making progress.
pub(crate) const DEFAULT_MAX_OBSERVATION_WAIT: Duration = Duration::from_secs(10);
/// Default maximum terminal rows serialized on the private control plane.
pub(crate) const DEFAULT_MAX_SNAPSHOT_ROWS: u16 = 512;
/// Default maximum terminal columns serialized on the private control plane.
pub(crate) const DEFAULT_MAX_SNAPSHOT_COLUMNS: u16 = 512;
/// Default maximum serialized terminal-snapshot control response.
pub(crate) const DEFAULT_MAX_SNAPSHOT_BYTES: usize = DEFAULT_CONTROL_LINE_BYTES;
/// Retry cadence for durable launch claims while their hook lease remains valid.
const DEFAULT_LAUNCH_CLAIM_RETRY_INTERVAL: Duration = Duration::from_secs(1);
/// Default shutdown drain for an in-flight launch-claim retry.
///
/// One retry interval is the bound because a retry that started just before
/// shutdown is still on the same cadence as the loop that waits for it: the
/// drain gives that retry one interval to finish and persist under the state
/// lock. Past it the accept loop stops waiting and logs the overdue retry;
/// `pohunek-sessiond` then ends the retry by dropping the runtime that holds
/// the task when `serve` returns, and only the in-process test launcher ends
/// it with `ServerHandle::terminate`.
const DEFAULT_LAUNCH_RETRY_DRAIN_TIMEOUT: Duration = DEFAULT_LAUNCH_CLAIM_RETRY_INTERVAL;
/// Bounds deferred claims from concurrent provider descendants.
const DEFAULT_PENDING_LAUNCH_CLAIMS: usize = 16;
/// Default bound on the live processes, besides the PTY root and the launch
/// process, whose identity sequence the worker remembers.
///
/// A session meets a handful of agent processes (a main agent, its restarts,
/// agents nested in it). Each mark is a few dozen bytes. Exceeding the bound
/// refuses identity reports from further live processes until one exits, so
/// it must stay well above a session's real nesting.
const DEFAULT_IDENTITY_REPORTERS: usize = 16;
/// Hard cap on remembered identity reporters, matching the launch-claim cap.
const MAX_IDENTITY_REPORTERS: usize = 64;
/// Default ceiling for one forwarded daemon notification exchange.
///
/// Hooks wait on the worker, so the bound keeps a stalled daemon from holding
/// the agent's hook open; the hook then falls back to its own daemon dial.
const DEFAULT_NOTIFICATION_FORWARD_TIMEOUT: Duration = Duration::from_secs(2);
/// Default maximum serialized size of one forwarded notification's parameters.
const DEFAULT_MAX_NOTIFICATION_PARAMS_BYTES: usize = 16 * 1024;
/// Hard cap for forwarded notification parameters.
const MAX_NOTIFICATION_PARAMS_BYTES: usize = 64 * 1024;
/// Hard maximum of the forwarded notification exchange.
const MAX_NOTIFICATION_FORWARD_TIMEOUT: Duration = Duration::from_secs(10);
/// Hard cap for deferred launch-identity work and retained references.
const MAX_PENDING_LAUNCH_CLAIMS: usize = 64;
/// Hard cap for the input stall bound, which keeps `Instant` arithmetic in range.
///
/// Stops a peer from requesting a deadline that overflows the monotonic clock.
const MAX_INPUT_STALL: Duration = Duration::from_hours(24);

/// Hard cap preventing one worker from consuming excessive output memory.
const MAX_HISTORY_BYTES: usize = 256 * 1024 * 1024;
/// Hard cap preventing one subscriber from consuming excessive output memory.
const MAX_SUBSCRIBER_BYTES: usize = 64 * 1024 * 1024;
/// Hard cap for a private control line.
const MAX_CONTROL_LINE_BYTES: usize = 1024 * 1024;
/// Hard cap for retained completed input plans.
const MAX_INPUT_DEDUP_ENTRIES: usize = 65_536;
/// Upper bound for the per-stream output event queue.
const MAX_ATTACH_OUTPUT_QUEUE_EVENTS: usize = 1_024;
/// Upper bound for the per-stream held-back acknowledgements.
const MAX_ATTACH_ACK_BACKLOG: usize = 65_536;
/// Hard maximum keeps abandoned observation waits short and retry-oriented.
const MAX_OBSERVATION_WAIT: Duration = Duration::from_secs(10);

/// Invalid worker policy.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// A byte budget is outside its safe range.
    #[error("{field} must be between 1 and {maximum} bytes, got {actual}")]
    Bytes {
        /// Configuration field name.
        field: &'static str,
        /// Rejected value.
        actual: usize,
        /// Inclusive upper bound.
        maximum: usize,
    },
    /// A count is outside its safe range.
    #[error("{field} must be between 1 and {maximum}, got {actual}")]
    Count {
        /// Configuration field name.
        field: &'static str,
        /// Rejected value.
        actual: usize,
        /// Inclusive upper bound.
        maximum: usize,
    },
    /// A duration must be nonzero.
    #[error("{field} must be greater than zero")]
    Duration {
        /// Configuration field name.
        field: &'static str,
    },
    /// A duration exceeds its safe maximum.
    #[error("{field} must not exceed {maximum:?}, got {actual:?}")]
    DurationMaximum {
        /// Configuration field name.
        field: &'static str,
        /// Rejected duration.
        actual: Duration,
        /// Inclusive upper bound.
        maximum: Duration,
    },
    /// A duration is shorter than another it must cover.
    #[error("{field} must not be shorter than {minimum_field} ({minimum:?}), got {actual:?}")]
    DurationMinimum {
        /// Configuration field name.
        field: &'static str,
        /// Rejected duration.
        actual: Duration,
        /// Field whose value is the inclusive lower bound.
        minimum_field: &'static str,
        /// Inclusive lower bound.
        minimum: Duration,
    },
}

/// Frozen policy for one worker process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerConfig {
    /// Time allowed for the first valid initialization.
    pub initialize_deadline: Duration,
    /// Raw-output ring capacity.
    pub history_bytes: usize,
    /// Per-subscriber queued-output capacity.
    pub subscriber_bytes: usize,
    /// Maximum data-frame payload.
    pub data_payload_bytes: usize,
    /// Output events one stream queues for its writer before it stops pulling
    /// from its subscriber.
    pub attach_output_queue_events: usize,
    /// Input acknowledgements one attach stream holds back behind a blocked
    /// output write before it stops reading input frames.
    pub attach_ack_backlog: usize,
    /// Maximum control-protocol line.
    pub control_line_bytes: usize,
    /// One-use stream-token lifetime.
    pub data_token_ttl: Duration,
    /// Completed write-plan deduplication capacity.
    pub input_dedup_entries: usize,
    /// Longest time PTY input may go without the child accepting a byte.
    ///
    /// `None` keeps input writes unbounded, which is the behaviour for peers
    /// that do not send an input policy.
    pub input_stall: Option<Duration>,
    /// Whether the worker answers the child's OSC 7501 program-status probe.
    pub answer_program_status_probe: bool,
    /// Programs whose probe is answered while they run in the PTY foreground.
    pub probe_foreground_programs: Vec<pohunek_worker_protocol::ProcessPatterns>,
    /// Grace period between soft and hard stop.
    pub stop_grace: Duration,
    /// How long after the hard stop the root's death is awaited before the
    /// stop fails; never shorter than [`Self::stop_grace`].
    pub kill_reap_deadline: Duration,
    /// Maximum natural PTY drain after the root process exits.
    pub post_exit_drain_timeout: Duration,
    /// Maximum wait for terminal journal persistence in a stop RPC.
    pub terminal_commit_wait_timeout: Duration,
    /// Retention after terminal outcome when unacknowledged.
    pub terminal_retention: Duration,
    /// Maximum duration of one control-plane output wait.
    pub max_observation_wait: Duration,
    /// Maximum terminal rows returned by control-plane snapshots.
    pub max_snapshot_rows: u16,
    /// Maximum terminal columns returned by control-plane snapshots.
    pub max_snapshot_columns: u16,
    /// Maximum serialized terminal-snapshot control response bytes.
    pub max_snapshot_bytes: usize,
    /// Interval between retries of unverified launch claims.
    pub launch_claim_retry_interval: Duration,
    /// How long the accept loop waits for an in-flight launch-claim retry to
    /// finish after shutdown starts, before it stops waiting and logs the
    /// overdue retry. The retry then ends with the worker process, which drops
    /// the runtime that holds its task when `serve` returns; only the
    /// in-process test launcher ends it with `ServerHandle::terminate`.
    pub launch_retry_drain_timeout: Duration,
    /// Maximum retained unverified launch claims.
    pub pending_launch_claims: usize,
    /// Maximum live reporting processes, besides the PTY root and the launch
    /// process, whose identity sequence is remembered.
    pub identity_reporters: usize,
    /// Maximum time one notification forwarded to the daemon may take.
    pub notification_forward_timeout: Duration,
    /// Maximum serialized size of one forwarded notification's parameters.
    pub max_notification_params_bytes: usize,
    /// Send and receive buffer size applied to every accepted socket, or
    /// `None` for the kernel default.
    ///
    /// The kernel default differs by platform (about 208 KiB on Linux, 8 KiB
    /// on macOS), so a scenario sets it to see the same buffering everywhere.
    pub control_socket_buffer_bytes: Option<usize>,
}

impl WorkerConfig {
    /// Creates the production worker policy.
    #[must_use]
    pub fn new() -> Self {
        Self {
            initialize_deadline: DEFAULT_INITIALIZE_DEADLINE,
            history_bytes: DEFAULT_HISTORY_BYTES,
            subscriber_bytes: DEFAULT_SUBSCRIBER_BYTES,
            data_payload_bytes: DEFAULT_DATA_PAYLOAD_BYTES,
            attach_output_queue_events: DEFAULT_ATTACH_OUTPUT_QUEUE_EVENTS,
            attach_ack_backlog: DEFAULT_ATTACH_ACK_BACKLOG,
            control_line_bytes: DEFAULT_CONTROL_LINE_BYTES,
            data_token_ttl: DEFAULT_DATA_TOKEN_TTL,
            input_dedup_entries: DEFAULT_INPUT_DEDUP_ENTRIES,
            input_stall: None,
            answer_program_status_probe: false,
            probe_foreground_programs: Vec::new(),
            stop_grace: DEFAULT_STOP_GRACE,
            kill_reap_deadline: DEFAULT_KILL_REAP_DEADLINE,
            post_exit_drain_timeout: DEFAULT_POST_EXIT_DRAIN_TIMEOUT,
            terminal_commit_wait_timeout: DEFAULT_TERMINAL_COMMIT_WAIT_TIMEOUT,
            terminal_retention: DEFAULT_TERMINAL_RETENTION,
            max_observation_wait: DEFAULT_MAX_OBSERVATION_WAIT,
            max_snapshot_rows: DEFAULT_MAX_SNAPSHOT_ROWS,
            max_snapshot_columns: DEFAULT_MAX_SNAPSHOT_COLUMNS,
            max_snapshot_bytes: DEFAULT_MAX_SNAPSHOT_BYTES,
            launch_claim_retry_interval: DEFAULT_LAUNCH_CLAIM_RETRY_INTERVAL,
            launch_retry_drain_timeout: DEFAULT_LAUNCH_RETRY_DRAIN_TIMEOUT,
            pending_launch_claims: DEFAULT_PENDING_LAUNCH_CLAIMS,
            identity_reporters: DEFAULT_IDENTITY_REPORTERS,
            notification_forward_timeout: DEFAULT_NOTIFICATION_FORWARD_TIMEOUT,
            max_notification_params_bytes: DEFAULT_MAX_NOTIFICATION_PARAMS_BYTES,
            control_socket_buffer_bytes: None,
        }
    }

    /// Validates the per-stream queue bounds.
    fn validate_stream_queues(&self) -> Result<(), ConfigError> {
        validate_count(
            "attach_output_queue_events",
            self.attach_output_queue_events,
            MAX_ATTACH_OUTPUT_QUEUE_EVENTS,
        )?;
        validate_count(
            "attach_ack_backlog",
            self.attach_ack_backlog,
            MAX_ATTACH_ACK_BACKLOG,
        )
    }

    /// Validates every bounded worker policy value.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] when a duration is zero or a bound is unsafe.
    pub fn validate(&self) -> Result<(), ConfigError> {
        validate_duration(
            "launch_claim_retry_interval",
            self.launch_claim_retry_interval,
        )?;
        validate_duration(
            "launch_retry_drain_timeout",
            self.launch_retry_drain_timeout,
        )?;
        validate_count(
            "pending_launch_claims",
            self.pending_launch_claims,
            MAX_PENDING_LAUNCH_CLAIMS,
        )?;
        validate_count(
            "identity_reporters",
            self.identity_reporters,
            MAX_IDENTITY_REPORTERS,
        )?;
        validate_duration("initialize_deadline", self.initialize_deadline)?;
        validate_bytes("history_bytes", self.history_bytes, MAX_HISTORY_BYTES)?;
        validate_bytes(
            "subscriber_bytes",
            self.subscriber_bytes,
            MAX_SUBSCRIBER_BYTES,
        )?;
        validate_bytes(
            "data_payload_bytes",
            self.data_payload_bytes,
            MAX_DATA_PAYLOAD_BYTES,
        )?;
        self.validate_stream_queues()?;
        validate_bytes(
            "control_line_bytes",
            self.control_line_bytes,
            MAX_CONTROL_LINE_BYTES,
        )?;
        validate_duration("data_token_ttl", self.data_token_ttl)?;
        validate_count(
            "input_dedup_entries",
            self.input_dedup_entries,
            MAX_INPUT_DEDUP_ENTRIES,
        )?;
        if let Some(input_stall) = self.input_stall {
            validate_duration("input_stall", input_stall)?;
            if input_stall > MAX_INPUT_STALL {
                return Err(ConfigError::DurationMaximum {
                    field: "input_stall",
                    actual: input_stall,
                    maximum: MAX_INPUT_STALL,
                });
            }
        }
        validate_duration("stop_grace", self.stop_grace)?;
        validate_kill_reap(self.stop_grace, self.kill_reap_deadline)?;
        validate_duration("post_exit_drain_timeout", self.post_exit_drain_timeout)?;
        validate_duration(
            "terminal_commit_wait_timeout",
            self.terminal_commit_wait_timeout,
        )?;
        validate_duration("terminal_retention", self.terminal_retention)?;
        validate_duration("max_observation_wait", self.max_observation_wait)?;
        if self.max_observation_wait > MAX_OBSERVATION_WAIT {
            return Err(ConfigError::DurationMaximum {
                field: "max_observation_wait",
                actual: self.max_observation_wait,
                maximum: MAX_OBSERVATION_WAIT,
            });
        }
        validate_duration(
            "notification_forward_timeout",
            self.notification_forward_timeout,
        )?;
        if self.notification_forward_timeout > MAX_NOTIFICATION_FORWARD_TIMEOUT {
            return Err(ConfigError::DurationMaximum {
                field: "notification_forward_timeout",
                actual: self.notification_forward_timeout,
                maximum: MAX_NOTIFICATION_FORWARD_TIMEOUT,
            });
        }
        validate_bytes(
            "max_notification_params_bytes",
            self.max_notification_params_bytes,
            MAX_NOTIFICATION_PARAMS_BYTES,
        )?;
        validate_count(
            "max_snapshot_rows",
            usize::from(self.max_snapshot_rows),
            usize::from(u16::MAX),
        )?;
        validate_count(
            "max_snapshot_columns",
            usize::from(self.max_snapshot_columns),
            usize::from(u16::MAX),
        )?;
        validate_bytes(
            "max_snapshot_bytes",
            self.max_snapshot_bytes,
            self.control_line_bytes,
        )
    }
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self::new()
    }
}

fn validate_bytes(field: &'static str, actual: usize, maximum: usize) -> Result<(), ConfigError> {
    if actual == 0 || actual > maximum {
        return Err(ConfigError::Bytes {
            field,
            actual,
            maximum,
        });
    }
    Ok(())
}

fn validate_count(field: &'static str, actual: usize, maximum: usize) -> Result<(), ConfigError> {
    if actual == 0 || actual > maximum {
        return Err(ConfigError::Count {
            field,
            actual,
            maximum,
        });
    }
    Ok(())
}

/// Rejects a post-kill reap deadline shorter than the stop grace it follows.
fn validate_kill_reap(stop_grace: Duration, kill_reap: Duration) -> Result<(), ConfigError> {
    if kill_reap < stop_grace {
        return Err(ConfigError::DurationMinimum {
            field: "kill_reap_deadline",
            actual: kill_reap,
            minimum_field: "stop_grace",
            minimum: stop_grace,
        });
    }
    Ok(())
}

fn validate_duration(field: &'static str, value: Duration) -> Result<(), ConfigError> {
    if value.is_zero() {
        return Err(ConfigError::Duration { field });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        ConfigError, WorkerConfig, MAX_NOTIFICATION_FORWARD_TIMEOUT, MAX_NOTIFICATION_PARAMS_BYTES,
        MAX_PENDING_LAUNCH_CLAIMS, MAX_SUBSCRIBER_BYTES,
    };
    use pohunek_worker_protocol::MAX_DATA_PAYLOAD_BYTES;
    use std::time::Duration;

    /// Returns the production policy with one field changed.
    fn with(change: impl FnOnce(&mut WorkerConfig)) -> WorkerConfig {
        let mut config = WorkerConfig::new();
        change(&mut config);
        config
    }

    /// Zero or over-long durations are rejected by field name, and an inclusive
    /// maximum is still accepted.
    #[test]
    fn unsafe_durations_are_rejected_by_field() {
        // The 10 s observation-wait cap, written independently of the
        // production constant.
        let wait_cap = Duration::from_secs(10);
        let above_wait = wait_cap + Duration::from_millis(1);
        let above_forward = MAX_NOTIFICATION_FORWARD_TIMEOUT + Duration::from_millis(1);
        let zero = |field| Err(ConfigError::Duration { field });
        let cases = [
            (
                "zero stop grace",
                with(|c| c.stop_grace = Duration::ZERO),
                zero("stop_grace"),
            ),
            (
                "zero post-exit drain timeout",
                with(|c| c.post_exit_drain_timeout = Duration::ZERO),
                zero("post_exit_drain_timeout"),
            ),
            (
                "zero terminal commit wait timeout",
                with(|c| c.terminal_commit_wait_timeout = Duration::ZERO),
                zero("terminal_commit_wait_timeout"),
            ),
            (
                "zero launch claim retry interval",
                with(|c| c.launch_claim_retry_interval = Duration::ZERO),
                zero("launch_claim_retry_interval"),
            ),
            (
                "zero launch retry drain timeout",
                with(|c| c.launch_retry_drain_timeout = Duration::ZERO),
                zero("launch_retry_drain_timeout"),
            ),
            (
                "zero notification forward timeout",
                with(|c| c.notification_forward_timeout = Duration::ZERO),
                zero("notification_forward_timeout"),
            ),
            (
                "observation wait at its maximum",
                with(|c| c.max_observation_wait = wait_cap),
                Ok(()),
            ),
            (
                "observation wait above its maximum",
                with(|c| c.max_observation_wait = above_wait),
                Err(ConfigError::DurationMaximum {
                    field: "max_observation_wait",
                    actual: above_wait,
                    maximum: wait_cap,
                }),
            ),
            (
                "notification forward timeout above its maximum",
                with(|c| c.notification_forward_timeout = above_forward),
                Err(ConfigError::DurationMaximum {
                    field: "notification_forward_timeout",
                    actual: above_forward,
                    maximum: MAX_NOTIFICATION_FORWARD_TIMEOUT,
                }),
            ),
        ];

        for (label, config, expected) in cases {
            assert_eq!(config.validate(), expected, "{label}");
        }
    }

    /// Zero or oversized byte budgets and counts are rejected by field name.
    #[test]
    fn unsafe_byte_and_count_bounds_are_rejected_by_field() {
        let cases = [
            (
                "zero subscriber memory budget",
                with(|c| c.subscriber_bytes = 0),
                Err(ConfigError::Bytes {
                    field: "subscriber_bytes",
                    actual: 0,
                    maximum: MAX_SUBSCRIBER_BYTES,
                }),
            ),
            (
                "data payload above the wire limit",
                with(|c| c.data_payload_bytes = MAX_DATA_PAYLOAD_BYTES + 1),
                Err(ConfigError::Bytes {
                    field: "data_payload_bytes",
                    actual: MAX_DATA_PAYLOAD_BYTES + 1,
                    maximum: MAX_DATA_PAYLOAD_BYTES,
                }),
            ),
            (
                "notification parameters above their maximum",
                with(|c| c.max_notification_params_bytes = MAX_NOTIFICATION_PARAMS_BYTES + 1),
                Err(ConfigError::Bytes {
                    field: "max_notification_params_bytes",
                    actual: MAX_NOTIFICATION_PARAMS_BYTES + 1,
                    maximum: MAX_NOTIFICATION_PARAMS_BYTES,
                }),
            ),
            (
                "zero snapshot rows",
                with(|c| c.max_snapshot_rows = 0),
                Err(ConfigError::Count {
                    field: "max_snapshot_rows",
                    actual: 0,
                    maximum: usize::from(u16::MAX),
                }),
            ),
            (
                "zero pending launch claims",
                with(|c| c.pending_launch_claims = 0),
                Err(ConfigError::Count {
                    field: "pending_launch_claims",
                    actual: 0,
                    maximum: MAX_PENDING_LAUNCH_CLAIMS,
                }),
            ),
            (
                "pending launch claims above their maximum",
                with(|c| c.pending_launch_claims = MAX_PENDING_LAUNCH_CLAIMS + 1),
                Err(ConfigError::Count {
                    field: "pending_launch_claims",
                    actual: MAX_PENDING_LAUNCH_CLAIMS + 1,
                    maximum: MAX_PENDING_LAUNCH_CLAIMS,
                }),
            ),
        ];

        for (label, config, expected) in cases {
            assert_eq!(config.validate(), expected, "{label}");
        }
    }
}
