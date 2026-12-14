//! Reads and validates `attach.conf`, the attach settings file.

// Rust guideline compliant 2026-12-07

use crate::error::CliError;
use crate::paths::Paths;
use protocol::AttachOwnership;
use std::path::Path;
use std::time::Duration;

/// File name, inside the config directory, of the attach settings read by
/// `pohunek attach`. `pohunek setup config` installs a template with the
/// reconnect keys commented at their defaults.
pub(crate) const ATTACH_CONF_FILE: &str = "attach.conf";

/// Default grace window for reattaching after a daemon restart.
///
/// Long enough for systemd to restart `pohunekd`, reconcile the durable session
/// worker, and restore the attach route, but short enough that a lost runtime
/// does not leave a dead attach terminal hanging indefinitely. Operators can
/// override it in `attach.conf`; zero disables reconnect.
pub(super) const DEFAULT_ATTACH_RECONNECT_WINDOW: Duration = Duration::from_secs(20);

/// Base delay for attach retry backoff and runtime-readiness polling.
///
/// A half-second cadence keeps reconnect responsive without turning a restart
/// outage into a tight socket-dial loop. Operators can override it in
/// `attach.conf`.
pub(super) const DEFAULT_ATTACH_RECONNECT_INTERVAL: Duration = Duration::from_millis(500);

/// Maximum automatic attach attempts after one unexpected stream closure.
///
/// Three attempts cover a normal daemon replacement without letting a
/// deterministic stream failure reopen control and subscription sockets
/// indefinitely. Operators can override the cap in `attach.conf`.
const DEFAULT_ATTACH_RECONNECT_MAX_ATTEMPTS: usize = 3;

/// Largest duration `attach.conf` accepts.
///
/// The bound comes from the deadline a reconnect window turns into, not from
/// [`Duration`]: [`AttachReconnectBudget::next`] computes `now + window`, and
/// that `Instant + Duration` panics once the sum passes the monotonic clock's
/// `i64` seconds (`i64::MAX` seconds, about 9.22e18). The clock is an `i64`
/// nanosecond count, so its own seconds never exceed `2^63` ns (about 9.22e9
/// s), and `2^53 - 1` seconds sits 1024 times below the room that leaves, so
/// every accepted window is safe to add to an `Instant` on every platform.
/// `2^53 - 1` is also the largest whole second an `f64` holds exactly, so the
/// comparison and the diagnostic name the number the operator wrote and the
/// next whole second is refused literally.
///
/// No reconnect grace is meant to last that long (about 285 million years);
/// the value only bounds what the deadline arithmetic can carry.
const MAX_ATTACH_CONF_DURATION: Duration = Duration::from_secs(9_007_199_254_740_991);

/// Interval of the kernel keepalive probes that detect a silently lost
/// remote attach connection when `attach.conf` names none.
///
/// Ten seconds matches the daemon's own probe interval, so a healthy idle
/// attach costs one small probe per interval and a vanished peer is noticed
/// within three of them at the default timeout. Operators can override it in
/// `attach.conf`.
const DEFAULT_ATTACH_LIVENESS_INTERVAL: Duration = Duration::from_secs(10);

/// Time within which a remote attach connection whose peer stopped answering
/// fails when `attach.conf` names none.
///
/// Thirty seconds leaves room for three probes at the default interval: long
/// enough that a slow but alive overlay path is not mistaken for a lost one,
/// short enough that a folded laptop does not hang the attach. Operators can
/// override it in `attach.conf`; zero turns the detection off.
pub(super) const DEFAULT_ATTACH_LIVENESS_TIMEOUT: Duration = Duration::from_secs(30);

/// Largest probe count Linux and macOS accept for one keepalive setup.
///
/// The kernels reject a larger `TCP_KEEPCNT`; a configuration that needs more
/// probes than this has a timeout far above any attach that should wait that
/// long, and the setup warning names the failure.
pub(super) const MAX_KEEPALIVE_PROBES: u32 = 127;

/// Largest value `attach.conf` may name for either liveness key.
///
/// Both are handed to the kernel as whole seconds, and Linux accepts
/// `TCP_KEEPIDLE` and `TCP_KEEPINTVL` values up to this bound; a larger timeout
/// or interval would be truncated or refused by the socket option, so the
/// configuration is refused at load instead of reaching the kernel.
const MAX_LIVENESS_SECONDS: u64 = 32_767;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AttachReconnectConfig {
    pub(super) window: Duration,
    pub(super) interval: Duration,
    pub(super) max_attempts: usize,
}

impl Default for AttachReconnectConfig {
    fn default() -> Self {
        Self {
            window: DEFAULT_ATTACH_RECONNECT_WINDOW,
            interval: DEFAULT_ATTACH_RECONNECT_INTERVAL,
            max_attempts: DEFAULT_ATTACH_RECONNECT_MAX_ATTEMPTS,
        }
    }
}

/// Client-side liveness of the remote attach stream (#2539).
///
/// A remote attach reaches the daemon over an overlay TCP path that can stop
/// forwarding without a FIN or an RST: a suspended laptop, a changed overlay
/// route, or a dropped NAT mapping leaves both ends holding a socket nobody
/// answers on. The kernel keepalive of the stream socket is the client's
/// detector: probes start after `interval` of silence, repeat every
/// `interval`, and run out with the count that `timeout` implies, so a peer
/// that stopped answering fails the socket after about `timeout`.
///
/// A zero `timeout` sets no socket option at all. The local Unix-socket attach
/// has no kernel keepalive and is never touched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AttachLivenessConfig {
    /// Silence before the first probe, and the delay between probes.
    pub(super) interval: Duration,
    /// Time within which the peer must answer, or the socket fails.
    pub(super) timeout: Duration,
}

impl Default for AttachLivenessConfig {
    fn default() -> Self {
        Self {
            interval: DEFAULT_ATTACH_LIVENESS_INTERVAL,
            timeout: DEFAULT_ATTACH_LIVENESS_TIMEOUT,
        }
    }
}

impl AttachLivenessConfig {
    /// Whether the kernel keepalive is set at all.
    pub(super) fn is_enabled(self) -> bool {
        !self.timeout.is_zero()
    }

    /// How long a stream has to stay up for its outage to count as a new one.
    ///
    /// The consecutive-reset cap of the reconnect budget clears once a stream
    /// outlived this bound, because such a stream proves the path forwarded
    /// traffic rather than answered a reattach and died. Without the detection
    /// there is no timeout to measure against, so the reconnect window bounds
    /// it instead.
    pub(super) fn recovery_bound(self, window: Duration) -> Duration {
        if self.is_enabled() {
            self.timeout
        } else {
            window
        }
    }

    /// Unanswered probes between the first probe and `timeout`.
    ///
    /// The first probe goes out after `interval` of silence and each further
    /// one `interval` later, so the probes that fit before `timeout` are the
    /// intervals between the two. Validation guarantees at least one.
    pub(super) fn probe_count(self) -> u32 {
        let span = self.timeout.saturating_sub(self.interval);
        let interval = self.interval.as_secs_f64();
        if interval <= 0.0 {
            return 1;
        }
        let probes = (span.as_secs_f64() / interval).ceil();
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "validation bounds the value by MAX_KEEPALIVE_PROBES and at least one"
        )]
        let probes = probes as u32;
        probes
    }

    /// Checks the shapes and the pair against the rules the docs state: both
    /// values are whole seconds within the kernel's range, a timeout is at
    /// least two intervals, at least one probe fits before the timeout, and a
    /// timeout of zero turns the detection off. The shape checks run first, so a
    /// fractional interval is refused even next to a zero timeout.
    fn validate(self, path: &Path) -> Result<(), CliError> {
        check_liveness_seconds(path, "attach_liveness_interval_seconds", self.interval)?;
        check_liveness_seconds(path, "attach_liveness_timeout_seconds", self.timeout)?;
        if !self.is_enabled() {
            return Ok(());
        }
        if self.interval.is_zero() {
            return Err(config_error(format!(
                "{}: attach_liveness_interval_seconds must be greater than zero while \
                 attach_liveness_timeout_seconds is set; set the timeout to 0 to turn attach \
                 liveness off",
                path.display()
            )));
        }
        if self.timeout < self.interval.saturating_mul(2) {
            return Err(config_error(format!(
                "{}: attach_liveness_timeout_seconds must be at least twice \
                 attach_liveness_interval_seconds",
                path.display()
            )));
        }
        if self.probe_count() > MAX_KEEPALIVE_PROBES {
            return Err(config_error(format!(
                "{}: attach_liveness_timeout_seconds and attach_liveness_interval_seconds ask \
                 for more than {MAX_KEEPALIVE_PROBES} keepalive probes, which the kernel refuses; \
                 raise the interval or lower the timeout",
                path.display()
            )));
        }
        Ok(())
    }
}

/// Refuses a liveness value that is not a whole number of seconds within the
/// kernel's range.
///
/// The values reach the kernel as `u32` seconds, and a fractional one would be
/// truncated before it does: `0.5` would set a zero idle time, which the
/// kernel refuses, so the detection would silently be off.
fn check_liveness_seconds(path: &Path, key: &str, value: Duration) -> Result<(), CliError> {
    if value.subsec_nanos() != 0 {
        return Err(config_error(format!(
            "{}: {key} must be a whole number of seconds",
            path.display()
        )));
    }
    if value.as_secs() > MAX_LIVENESS_SECONDS {
        return Err(config_error(format!(
            "{}: {key} must not ask for more than {MAX_LIVENESS_SECONDS} seconds",
            path.display()
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AttachConfig {
    pub(super) reconnect: AttachReconnectConfig,
    /// Kernel keepalive of the remote attach stream (#2539).
    pub(super) liveness: AttachLivenessConfig,
    /// Whether the attach emits the attached session's agent state as OSC 7501
    /// program-status records to its own terminal (#2625). Default on: the
    /// records are invisible to a terminal that does not implement the
    /// protocol, so the off switch exists for terminals that misbehave.
    pub(super) program_status: bool,
    /// Role the attach asks for, overriding the daemon's `[attach] ownership`
    /// policy (#2911). `None` lets the host policy decide, so a laptop that
    /// attaches to hosts with different policies follows each of them.
    pub(super) attach_ownership: Option<AttachOwnership>,
}

impl AttachConfig {
    pub(super) fn defaults() -> Self {
        Self {
            reconnect: AttachReconnectConfig::default(),
            liveness: AttachLivenessConfig::default(),
            program_status: true,
            attach_ownership: None,
        }
    }

    pub(super) fn load_from_config_dir(config_dir: &Path) -> Result<Self, CliError> {
        let path = config_dir.join(ATTACH_CONF_FILE);
        if !path.try_exists()? {
            return Ok(Self::defaults());
        }

        let contents = std::fs::read_to_string(&path)?;
        let mut config = Self::defaults();
        for (number, raw) in contents.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                return Err(config_error(format!(
                    "{}:{}: expected key=value",
                    path.display(),
                    number + 1
                )));
            };
            match key.trim() {
                "attach_reconnect_seconds" => {
                    config.reconnect.window = parse_nonnegative_duration_seconds(
                        "attach_reconnect_seconds",
                        value.trim(),
                        &path,
                        number + 1,
                    )?;
                }
                "attach_reconnect_interval_seconds" => {
                    config.reconnect.interval = parse_positive_duration_seconds(
                        "attach_reconnect_interval_seconds",
                        value.trim(),
                        &path,
                        number + 1,
                    )?;
                }
                "attach_reconnect_max_attempts" => {
                    config.reconnect.max_attempts = parse_positive_usize(
                        "attach_reconnect_max_attempts",
                        value.trim(),
                        &path,
                        number + 1,
                    )?;
                }
                "attach_program_status" => {
                    config.program_status =
                        parse_switch("attach_program_status", value.trim(), &path, number + 1)?;
                }
                "attach_ownership" => {
                    config.attach_ownership = Some(parse_attach_ownership(
                        "attach_ownership",
                        value.trim(),
                        &path,
                        number + 1,
                    )?);
                }
                "attach_liveness_interval_seconds" => {
                    config.liveness.interval = parse_nonnegative_duration_seconds(
                        "attach_liveness_interval_seconds",
                        value.trim(),
                        &path,
                        number + 1,
                    )?;
                }
                "attach_liveness_timeout_seconds" => {
                    config.liveness.timeout = parse_nonnegative_duration_seconds(
                        "attach_liveness_timeout_seconds",
                        value.trim(),
                        &path,
                        number + 1,
                    )?;
                }
                _ => {}
            }
        }
        // The pair is judged after the whole file was read, so the order of the
        // two keys in `attach.conf` does not matter.
        config.liveness.validate(&path)?;
        Ok(config)
    }

    pub(super) fn load(paths: &Paths) -> Result<Self, CliError> {
        let config_dir = std::env::var("POHUNEK_CONFIG_DIR")
            .ok()
            .filter(|value| !value.is_empty())
            .map_or_else(|| paths.config_dir.clone(), std::path::PathBuf::from);
        Self::load_from_config_dir(&config_dir)
    }
}

/// Parses an on/off switch value; only `true` and `false` are accepted, so a
/// typo fails fast instead of silently keeping the default.
fn parse_switch(key: &str, value: &str, path: &Path, number: usize) -> Result<bool, CliError> {
    match value {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(config_error(format!(
            "{}:{number}: {key} must be true or false, not {value:?}",
            path.display()
        ))),
    }
}

/// Parses the ownership role `attach.conf` may name.
///
/// Only the three wire names are accepted, so a typo fails fast instead of
/// silently keeping the daemon's policy.
fn parse_attach_ownership(
    key: &str,
    value: &str,
    path: &Path,
    number: usize,
) -> Result<AttachOwnership, CliError> {
    match value {
        "auto" => Ok(AttachOwnership::Auto),
        "take" => Ok(AttachOwnership::Take),
        "viewer" => Ok(AttachOwnership::Viewer),
        _ => Err(config_error(format!(
            "{}:{number}: {key} must be auto, take or viewer, not {value:?}",
            path.display()
        ))),
    }
}

fn parse_positive_duration_seconds(
    key: &str,
    value: &str,
    path: &Path,
    number: usize,
) -> Result<Duration, CliError> {
    let seconds = value.parse::<f64>().map_err(|err| {
        config_error(format!(
            "{}:{number}: invalid duration value {value:?}: {err}",
            path.display()
        ))
    })?;
    if seconds.is_nan() || seconds <= 0.0 {
        return Err(config_error(format!(
            "{}:{number}: {key} must be greater than zero",
            path.display()
        )));
    }
    duration_from_seconds(key, value, seconds, path, number)
}

fn parse_nonnegative_duration_seconds(
    key: &str,
    value: &str,
    path: &Path,
    number: usize,
) -> Result<Duration, CliError> {
    let seconds = value.parse::<f64>().map_err(|err| {
        config_error(format!(
            "{}:{number}: invalid duration value {value:?}: {err}",
            path.display()
        ))
    })?;
    if seconds.is_nan() || seconds < 0.0 {
        return Err(config_error(format!(
            "{}:{number}: {key} must be zero or greater",
            path.display()
        )));
    }
    duration_from_seconds(key, value, seconds, path, number)
}

/// Converts parsed seconds, refusing a value above [`MAX_ATTACH_CONF_DURATION`].
///
/// The caller has already refused `NaN` and everything on the wrong side of
/// zero, so an infinite value such as `1e400` or `inf` reaches this ceiling and
/// gets a real range to compare against instead of a bare "greater than zero".
///
/// `value` is the text read from the file, quoted unchanged so the diagnostic
/// names the offending input as the operator wrote it.
fn duration_from_seconds(
    key: &str,
    value: &str,
    seconds: f64,
    path: &Path,
    number: usize,
) -> Result<Duration, CliError> {
    let ceiling = MAX_ATTACH_CONF_DURATION.as_secs();
    // An infinite value fails the conversion too, so one diagnostic covers both
    // the past-`Duration` text and the product ceiling.
    Duration::try_from_secs_f64(seconds)
        .ok()
        .filter(|duration| *duration <= MAX_ATTACH_CONF_DURATION)
        .ok_or_else(|| {
            config_error(format!(
                "{}:{number}: {key} must be at most {ceiling} seconds, not {value:?}",
                path.display()
            ))
        })
}

fn parse_positive_usize(
    key: &str,
    value: &str,
    path: &Path,
    number: usize,
) -> Result<usize, CliError> {
    let count = value.parse::<usize>().map_err(|err| {
        config_error(format!(
            "{}:{number}: invalid positive integer value {value:?}: {err}",
            path.display()
        ))
    })?;
    if count == 0 {
        return Err(config_error(format!(
            "{}:{number}: {key} must be greater than zero",
            path.display()
        )));
    }
    Ok(count)
}

fn config_error(message: String) -> CliError {
    CliError::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        message,
    ))
}
