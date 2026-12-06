//! `pohunek attach` — attach the local terminal to a PTY-backed session.
//!
//! Works against a local or remote host: the control RPCs go through the
//! transport-agnostic [`Client`], and the raw second connection (the attach byte
//! stream) is opened over the *same* transport via [`crate::client::attach_raw`].
//! Press Ctrl-] (0x1d) while attached to detach from the session without
//! stopping the PTY process.

mod buffered_output;
mod program_status;
mod resume_report;
mod shortcut;

use std::collections::BTreeMap;
use std::os::fd::RawFd;
use std::path::Path;
use std::time::{Duration, Instant};

use pohunek_terminal::{step, Compositor, MenuEffect, MenuEvent, MenuKey, MenuOutcome, MenuState};
use protocol::{
    event, method, AgentActivity, AgentErrorCondition, BlockedKind, Request, SessionAttachParams,
    SessionAttachResult, SessionDetachParams, SessionDetachResult, SessionId, SessionInfo,
    SessionNewParams, SessionNewResult, SessionRemoveResult, SessionRenameParams,
    SessionRenameResult, SessionResizeParams, SessionState, SubagentLifecycle, SubagentRevision,
    TerminalDimensions, ENV_DAEMON_ID, ENV_SESSION_ID, ENV_WORKER_ID,
};
use socket2::{SockRef, TcpKeepalive};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time;

use self::buffered_output::{BufferedOutput, OUTPUT_QUEUE_BYTES};
use self::program_status::{ProgramStatus, SubagentStatus};
use self::shortcut::{arrow_event, MenuInputMode, Shortcut, ShortcutDecoder};
use crate::client::{Client, PinnedHost, RawStream};
use crate::commands::{request_id, request_with_params};
use crate::error::CliError;
use crate::paths::Paths;
use crate::target::Target;

const IO_BUFFER_BYTES: usize = 8192;
/// Terminal input queued for an attach stream whose program does not read. The
/// loop reads no further stdin beyond it, so a detach shortcut typed behind
/// more than this many unread bytes is seen only once the stream takes input.
const PENDING_STDIN_LIMIT_BYTES: usize = 1024 * 1024;
/// Maximum ambiguity delay for a split terminal shortcut sequence.
///
/// Physical stdin is local, so bytes from one key report normally arrive in a
/// single read. Twenty-five milliseconds still accommodates a split CSI-u
/// report without making a standalone Escape key perceptibly sluggish.
const SHORTCUT_SEQUENCE_TIMEOUT: Duration = Duration::from_millis(25);
/// Longest wait for a stop or remove reply after the daemon closed the stream.
///
/// The daemon closes the attach stream while it executes the request, so the
/// close can be read before the reply. The wait only bridges that ordering gap;
/// when it elapses the close is handled as an ordinary stream loss.
const MENU_TASK_SETTLE_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest wait for the terminal to take queued output at each exit step: before
/// it leaves raw mode, and over the whole teardown. A stuck terminal must not
/// hold back a detach or stop.
const OUTPUT_FLUSH_BEFORE_RESTORE_TIMEOUT: Duration = Duration::from_secs(2);
/// Selective terminal reset emitted whenever raw attach passthrough ends.
///
/// Agent TUIs may enable these DEC modes through ordinary PTY output. Termios
/// restoration does not disable them, so an unexpected stream close would make
/// the parent shell receive mouse, focus, or paste reports as text. This reset
/// returns to the main screen and normal shell-oriented modes without using the
/// destructive full-terminal RIS sequence.
const ATTACH_TERMINAL_MODE_CLEANUP: &[u8] = concat!(
    "\x1b[?1000l", // X10 mouse tracking.
    "\x1b[?1001l", // Mouse highlight tracking.
    "\x1b[?1002l", // Button-event mouse tracking.
    "\x1b[?1003l", // Any-event mouse tracking.
    "\x1b[?1004l", // Focus reporting.
    "\x1b[?1005l", // UTF-8 mouse coordinates.
    "\x1b[?1006l", // SGR mouse coordinates.
    "\x1b[?1015l", // urxvt mouse coordinates.
    "\x1b[?1016l", // SGR pixel mouse coordinates.
    "\x1b[?2004l", // Bracketed paste.
    "\x1b[?2026l", // Synchronized terminal updates.
    "\x1b[?1049l", // Alternate screen with saved cursor.
    "\x1b[?1047l", // Alternate screen fallback.
    "\x1b[?47l",   // Legacy alternate screen fallback.
    "\x1b[?1l",    // Normal cursor keys.
    "\x1b>",       // Normal numeric keypad.
    "\x1b[?6l",    // Absolute cursor addressing.
    "\x1b[?7h",    // Normal automatic line wrapping.
    "\x1b[r",      // Full-height scroll region.
    "\x1b[0m",     // Default character attributes.
    "\x1b[?25h",   // Visible cursor.
)
.as_bytes();
/// Maximum agent output retained while the attach menu is open.
///
/// Four MiB covers sustained repaint bursts while preventing an unattended
/// modal from growing memory without bound. Reaching the cap closes the modal
/// and resumes raw passthrough without dropping bytes.
const MAX_MODAL_BUFFER_BYTES: usize = 4 * 1024 * 1024;
// Five rows fit the borders, the title and the first two lines of a dialog, so
// the action line of a confirmation stays visible.
const MIN_ROWS_FOR_MENU: u16 = 5;
// Two spaces keep dense header fields readable in monospace terminals.
const HEADER_FIELD_SEPARATOR: &str = "  ";
/// Starting diagnostic generation for menu RPCs.
///
/// Result delivery is governed by the single in-flight task slot and current
/// modal state; the generation is retained only for log correlation.
const FIRST_MENU_GENERATION: u64 = 0;
/// Diagnostic generation increment for each explicit menu open.
const MENU_GENERATION_STEP: u64 = 1;
/// ASCII Escape starts keyboard CSI sequences and mouse reports.
const MENU_ESC_BYTE: u8 = 0x1b;
/// Opens a bracketed paste (`ESC [ 200 ~`).
const MENU_PASTE_START: &[u8] = b"\x1b[200~";
/// Closes a bracketed paste (`ESC [ 201 ~`).
const MENU_PASTE_END: &[u8] = b"\x1b[201~";
/// CSI sequences handled by the attach menu use `ESC [`.
const MENU_CSI_OPEN: u8 = b'[';
/// SS3 reports use `ESC O`, used by application cursor mode.
const MENU_SS3_OPEN: u8 = b'O';
/// Bytes of the `ESC [` or `ESC O` prefix of a menu terminal sequence.
const MENU_CSI_PREFIX_LEN: usize = 2;
/// SS3 reports are `ESC O <final>`.
const MENU_SS3_REPORT_LEN: usize = 3;
/// CSI final bytes occupy the inclusive ECMA-48 `0x40..=0x7e` range.
const MENU_CSI_FINAL_START: u8 = 0x40;
/// Upper bound of the ECMA-48 CSI final-byte range.
const MENU_CSI_FINAL_END: u8 = 0x7e;
/// Kitty event type `3` is a key release.
const MENU_EVENT_RELEASE: u32 = 3;
/// Parameter bytes of a CSI stop at the first byte below the parameter range.
const MENU_CSI_PARAM_START: u8 = 0x20;
/// Parameter bytes of a CSI stop at the first byte above the parameter range.
const MENU_CSI_PARAM_END: u8 = 0x3f;
/// Largest incomplete menu CSI retained between reads.
///
/// A CSI longer than this cannot be a key report, so it is abandoned the
/// same way the shortcut decoder abandons an oversized pending sequence.
const MENU_MAX_PENDING_CSI: usize = 64;
/// Up-arrow CSI final byte.
const MENU_ARROW_UP: u8 = b'A';
/// Down-arrow CSI final byte.
const MENU_ARROW_DOWN: u8 = b'B';
/// SGR mouse press, wheel, and motion reports end with uppercase `M`.
const MENU_SGR_EVENT_FINAL: u8 = b'M';
/// SGR mouse release reports end with lowercase `m`.
const MENU_SGR_RELEASE_FINAL: u8 = b'm';
/// Legacy mouse reports are exactly `ESC [ M Cb Cx Cy`.
const MENU_LEGACY_MOUSE_REPORT_LEN: usize = 6;
/// Carriage return is the Enter byte in raw mode on many terminals.
const MENU_ENTER_CR: u8 = b'\r';
/// Line feed is accepted as Enter for testability and terminal variance.
const MENU_ENTER_LF: u8 = b'\n';
/// Delete-left byte emitted by common terminals for Backspace.
const MENU_BACKSPACE_DEL: u8 = 0x7f;
/// Ctrl-H is another common delete-left byte.
const MENU_BACKSPACE_CTRL_H: u8 = 0x08;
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
const DEFAULT_ATTACH_RECONNECT_WINDOW: Duration = Duration::from_secs(20);
/// Base delay for attach retry backoff and runtime-readiness polling.
///
/// A half-second cadence keeps reconnect responsive without turning a restart
/// outage into a tight socket-dial loop. Operators can override it in
/// `attach.conf`.
const DEFAULT_ATTACH_RECONNECT_INTERVAL: Duration = Duration::from_millis(500);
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
const DEFAULT_ATTACH_LIVENESS_TIMEOUT: Duration = Duration::from_secs(30);
/// Largest probe count Linux and macOS accept for one keepalive setup.
///
/// The kernels reject a larger `TCP_KEEPCNT`; a configuration that needs more
/// probes than this has a timeout far above any attach that should wait that
/// long, and the setup warning names the failure.
const MAX_KEEPALIVE_PROBES: u32 = 127;
/// Largest value `attach.conf` may name for either liveness key.
///
/// Both are handed to the kernel as whole seconds, and Linux accepts
/// `TCP_KEEPIDLE` and `TCP_KEEPINTVL` values up to this bound; a larger timeout
/// or interval would be truncated or refused by the socket option, so the
/// configuration is refused at load instead of reaching the kernel.
const MAX_LIVENESS_SECONDS: u64 = 32_767;
/// How many consecutive short-lived reattaches one attach may reconnect (#2539).
///
/// A daemon answers every reattach with its repaint, so a path that delivers
/// the repaint and dies at once would reset the budget forever and the attempt
/// cap would never be reached. The cap keeps such a path finite, but it counts
/// consecutive short-lived streams only: a stream that outlived the recovery
/// bound (see `AttachLivenessConfig::recovery_bound`) proves the path works
/// again, clears the count, and gives the attach a fresh cap. An ordinary
/// attach, which sees an outage hours apart, therefore reconnects for as long
/// as it runs.
const MAX_RECONNECT_BUDGET_RESETS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AttachReconnectConfig {
    window: Duration,
    interval: Duration,
    max_attempts: usize,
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
struct AttachLivenessConfig {
    /// Silence before the first probe, and the delay between probes.
    interval: Duration,
    /// Time within which the peer must answer, or the socket fails.
    timeout: Duration,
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
    fn is_enabled(self) -> bool {
        !self.timeout.is_zero()
    }

    /// How long a stream has to stay up for its outage to count as a new one.
    ///
    /// The consecutive-reset cap of the reconnect budget clears once a stream
    /// outlived this bound, because such a stream proves the path forwarded
    /// traffic rather than answered a reattach and died. Without the detection
    /// there is no timeout to measure against, so the reconnect window bounds
    /// it instead.
    fn recovery_bound(self, window: Duration) -> Duration {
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
    fn probe_count(self) -> u32 {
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

#[derive(Debug, Default)]
struct AttachReconnectBudget {
    deadline: Option<time::Instant>,
    attempts: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttachReconnectPermit {
    Retry {
        deadline: time::Instant,
        attempt: usize,
    },
    Disabled,
    WindowExpired,
    AttemptsExhausted,
}

impl AttachReconnectBudget {
    fn next(
        &mut self,
        config: &AttachReconnectConfig,
        now: time::Instant,
    ) -> AttachReconnectPermit {
        if config.window.is_zero() {
            return AttachReconnectPermit::Disabled;
        }
        let deadline = *self.deadline.get_or_insert_with(|| now + config.window);
        if now >= deadline {
            return AttachReconnectPermit::WindowExpired;
        }
        if self.attempts >= config.max_attempts {
            return AttachReconnectPermit::AttemptsExhausted;
        }
        self.attempts += 1;
        AttachReconnectPermit::Retry {
            deadline,
            attempt: self.attempts,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AttachConfig {
    reconnect: AttachReconnectConfig,
    /// Kernel keepalive of the remote attach stream (#2539).
    liveness: AttachLivenessConfig,
    /// Whether the attach emits the attached session's agent state as OSC 7501
    /// program-status records to its own terminal (#2625). Default on: the
    /// records are invisible to a terminal that does not implement the
    /// protocol, so the off switch exists for terminals that misbehave.
    program_status: bool,
}

impl AttachConfig {
    fn defaults() -> Self {
        Self {
            reconnect: AttachReconnectConfig::default(),
            liveness: AttachLivenessConfig::default(),
            program_status: true,
        }
    }

    fn load_from_config_dir(config_dir: &Path) -> Result<Self, CliError> {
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

    fn load(paths: &Paths) -> Result<Self, CliError> {
        let config_dir = std::env::var("POHUNEK_CONFIG_DIR")
            .ok()
            .filter(|value| !value.is_empty())
            .map_or_else(|| paths.config_dir.clone(), std::path::PathBuf::from);
        Self::load_from_config_dir(&config_dir)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AttachStatusSnapshot {
    host: String,
    id: String,
    name: String,
    project: String,
    branch: Option<String>,
    agent: String,
    state: String,
    activity: String,
    /// Typed agent activity behind `activity`, as the program-status emitter
    /// maps it (#2625).
    activity_state: Option<AgentActivity>,
    /// What a `blocked` activity waits for, when the daemon reported one.
    blocked_kind: Option<BlockedKind>,
    /// The provider error that ended the last turn, when the daemon reported
    /// one. The forwarded root record reads `error` while it is set.
    agent_error: Option<AgentErrorCondition>,
    /// Runtime id (worker instance id) of the session, when known.
    runtime_id: Option<String>,
    /// Whether the session lifecycle ended (`stopped`, `done` or `failed`).
    ended: bool,
    /// Current subagent child records, by provider-native id.
    subagents: BTreeMap<String, SubagentStatus>,
}

impl AttachStatusSnapshot {
    fn unknown(host: &str, id: &str) -> Self {
        Self {
            host: host.to_owned(),
            id: id.to_owned(),
            name: id.to_owned(),
            project: "-".to_owned(),
            branch: None,
            agent: "<unknown>".to_owned(),
            state: "<unknown>".to_owned(),
            activity: "-".to_owned(),
            activity_state: None,
            blocked_kind: None,
            agent_error: None,
            runtime_id: None,
            ended: false,
            subagents: BTreeMap::new(),
        }
    }
}

/// Transient attach-modal state driving the [`Compositor`].
///
/// Agent bytes are forwarded directly while `active` is false. While the modal
/// is active they are buffered until the frozen physical screen is restored.
#[derive(Debug)]
struct ModalState {
    compositor: Compositor,
    snapshot: AttachStatusSnapshot,
    pending_output: Vec<u8>,
    active: bool,
}

#[derive(Debug)]
struct MenuInputDecoder {
    pending: Vec<u8>,
    /// Inside a bracketed paste, whose payload never counts as menu keys.
    in_paste: bool,
}

#[derive(Debug)]
struct MenuInputOutcome {
    effects: Vec<MenuEffect>,
    changed: bool,
}

#[derive(Debug)]
struct MenuTask {
    generation: u64,
    action: MenuTaskAction,
    handle: JoinHandle<Result<MenuOutcome, String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MenuTaskAction {
    Kill,
    Remove,
    NewSession,
    Rename,
}

impl MenuTaskAction {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Kill => "kill",
            Self::Remove => "remove",
            Self::NewSession => "new_session",
            Self::Rename => "rename",
        }
    }
}

#[derive(Debug)]
struct MenuTaskResult {
    generation: u64,
    action: MenuTaskAction,
    outcome: Result<MenuOutcome, String>,
}

#[derive(Debug)]
struct MenuRuntime {
    state: Option<MenuState>,
    decoder: MenuInputDecoder,
    generation: u64,
    task: Option<MenuTask>,
}

#[derive(Debug, Clone)]
struct AttachControlContext {
    host: PinnedHost,
    paths: Paths,
    target: Target,
}

#[derive(Debug)]
struct StatusUpdates {
    receiver: mpsc::UnboundedReceiver<AttachStatusSnapshot>,
    cancel: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

#[derive(Debug)]
struct MenuEffectContext<'a> {
    menu_task: &'a mut Option<MenuTask>,
    generation: u64,
    control: &'a AttachControlContext,
    modal: Option<&'a ModalState>,
}

/// Terminal input routed to the attach stream and not yet written to it.
///
/// The attach loop writes it from an arm of its own, so the daemon's output
/// keeps being shown while a paste waits for the program to read it. It keeps
/// reading stdin while the queue holds fewer than [`PENDING_STDIN_LIMIT_BYTES`],
/// so a detach shortcut typed behind an unread paste is seen; the detach drops
/// what the stream did not take.
#[derive(Debug, Default)]
struct PendingStreamInput {
    bytes: Vec<u8>,
    /// Stdin ended: the stream's write half shuts down once `bytes` is written.
    closing: bool,
    /// The stream's write half was shut down; the attach ends when the daemon
    /// closes the stream after delivering the input.
    shut_down: bool,
    /// The detach shortcut was typed: the loop writes what the stream takes
    /// without waiting, drops the rest and sends the detach request.
    detaching: bool,
}

impl PendingStreamInput {
    /// Whether the attach loop reads the next terminal input.
    fn accepts_stdin(&self) -> bool {
        self.bytes.len() < PENDING_STDIN_LIMIT_BYTES && !self.closing && !self.detaching
    }

    /// Drops the `written` bytes the attach stream took from the queue.
    fn take_written(&mut self, written: usize) -> Result<(), CliError> {
        if written == 0 {
            return Err(CliError::Io(std::io::ErrorKind::WriteZero.into()));
        }
        self.bytes.drain(..written);
        Ok(())
    }
}

#[derive(Debug)]
struct StdinInputContext<'a, O> {
    stream_input: &'a mut PendingStreamInput,
    stdout: &'a mut O,
    client: &'a mut Client,
    stream_id: &'a str,
    terminal: &'a mut Option<RawTerminal>,
    modal: &'a mut Option<ModalState>,
    menu: &'a mut MenuRuntime,
    shortcuts: &'a mut ShortcutDecoder,
    shortcut_deadline: &'a mut Option<time::Instant>,
    control: &'a AttachControlContext,
}

impl<O> StdinInputContext<'_, O> {
    fn reborrow(&mut self) -> StdinInputContext<'_, O> {
        StdinInputContext {
            stream_input: self.stream_input,
            stdout: self.stdout,
            client: self.client,
            stream_id: self.stream_id,
            terminal: self.terminal,
            modal: self.modal,
            menu: self.menu,
            shortcuts: self.shortcuts,
            shortcut_deadline: self.shortcut_deadline,
            control: self.control,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StdinEvent {
    Input(usize),
    ShortcutTimeout,
}

impl AttachStatusSnapshot {
    fn update_from_session_value(&mut self, value: &serde_json::Value) {
        if value.get("id").and_then(serde_json::Value::as_str) != Some(self.id.as_str()) {
            return;
        }
        replace_string(
            &mut self.name,
            value
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(self.id.as_str()),
        );
        replace_string(
            &mut self.project,
            value
                .get("project_label")
                .or_else(|| value.get("project_id"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("-"),
        );
        self.branch = value
            .get("branch")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        if value.get("agent").is_some() || value.get("active_agent").is_some() {
            let agent = status_agent_label(value, &self.agent);
            replace_string(&mut self.agent, &agent);
        }
        if let Some(state) = value.get("state").and_then(serde_json::Value::as_str) {
            replace_string(&mut self.state, state);
        }
        if let Some(activity) = value.get("activity").and_then(serde_json::Value::as_str) {
            replace_string(&mut self.activity, activity);
        }
        // The typed activity and the wait it may name: a session value is a
        // whole SessionInfo, so an absent field means the value is absent.
        self.activity_state = value
            .get("activity")
            .and_then(|value| protocol::tolerant::from_value(value.clone()).ok());
        self.blocked_kind = if matches!(self.activity_state, Some(AgentActivity::Blocked)) {
            value
                .get("blocked_kind")
                .and_then(|value| protocol::tolerant::from_value(value.clone()).ok())
        } else {
            None
        };
        self.agent_error = value
            .get("agent_error")
            .and_then(|value| protocol::tolerant::from_value(value.clone()).ok());
        self.runtime_id = value
            .get("runtime")
            .and_then(|runtime| runtime.get("worker_instance_id"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .or(self.runtime_id.take());
        self.ended = matches!(self.state.as_str(), "stopped" | "done" | "failed");
        // A session value also lists a bounded history of finished subagents;
        // only running ones, or ones this attach already reports, become
        // children, so an attach never shows old results as fresh `done`.
        if let Some(subagents) = value.get("subagents").and_then(serde_json::Value::as_array) {
            let subagents = subagents
                .iter()
                .filter_map(parse_subagent_value)
                .filter(|parsed| {
                    parsed.status.lifecycle == SubagentLifecycle::Running
                        || self.subagents.contains_key(&parsed.id)
                })
                .map(|parsed| (parsed.id, parsed.status))
                .collect();
            self.subagents = subagents;
        }
    }

    /// Restores the agent activity of `before`: an update whose activity
    /// cannot be ordered against the shown one keeps the shown activity.
    fn keep_activity_of(&mut self, before: &Self) {
        self.activity.clone_from(&before.activity);
        self.activity_state = before.activity_state;
        self.blocked_kind = before.blocked_kind;
        self.agent_error = before.agent_error;
    }

    fn update_from_event_value(&mut self, value: &serde_json::Value) {
        match value.get("event").and_then(serde_json::Value::as_str) {
            Some(event::AGENT_STATE) => {
                if value.get("session_id").and_then(serde_json::Value::as_str)
                    != Some(self.id.as_str())
                {
                    return;
                }
                if let Some(activity) = value.get("activity").and_then(serde_json::Value::as_str) {
                    replace_string(&mut self.activity, activity);
                }
                // An agent_state event is a whole AgentStateEvent: an absent
                // activity field means the payload is one this build does not
                // fully know, so the typed state stays as it was.
                self.activity_state = value
                    .get("activity")
                    .and_then(|value| protocol::tolerant::from_value(value.clone()).ok())
                    .or(self.activity_state.take());
                self.blocked_kind = if matches!(self.activity_state, Some(AgentActivity::Blocked)) {
                    value
                        .get("blocked_kind")
                        .and_then(|value| protocol::tolerant::from_value(value.clone()).ok())
                } else {
                    None
                };
                // An `agent_state` event is a whole state: an absent
                // `agent_error` means the session carries none (the next turn
                // cleared it), so a value must not survive the event that
                // dropped it.
                self.agent_error = value
                    .get("agent_error")
                    .and_then(|value| protocol::tolerant::from_value(value.clone()).ok());
                if let Some(runtime) = value.get("runtime") {
                    self.runtime_id = runtime
                        .get("worker_instance_id")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                        .or(self.runtime_id.take());
                }
            }
            Some(event::SUBAGENT_STATE) => {
                if value.get("session_id").and_then(serde_json::Value::as_str)
                    != Some(self.id.as_str())
                {
                    return;
                }
                if let Some(subagent) = value.get("subagent").and_then(parse_subagent_value) {
                    // A stale event regresses the child's state; the map keeps
                    // the newest revision per id, so a replayed subscription
                    // never un-completes a subagent.
                    let fresh = self
                        .subagents
                        .get(&subagent.id)
                        .is_none_or(|current| subagent.status.revision > current.revision);
                    if fresh {
                        self.subagents.insert(subagent.id.clone(), subagent.status);
                    }
                }
            }
            Some(event::SESSION_CREATED | event::SESSION_UPDATED | event::SESSION_STOPPED) => {
                if let Some(session) = value.get("session") {
                    self.update_from_session_value(session);
                }
            }
            _ => {}
        }
    }
}

/// One parsed subagent of a session value or `subagent_state` event.
struct ParsedSubagent {
    id: String,
    status: SubagentStatus,
}

/// Parses one `subagent` object; `None` when the id or lifecycle is missing.
fn parse_subagent_value(value: &serde_json::Value) -> Option<ParsedSubagent> {
    let id = value.get("id").and_then(serde_json::Value::as_str)?;
    let lifecycle: SubagentLifecycle =
        protocol::tolerant::from_value(value["lifecycle"].clone()).ok()?;
    let activity = value
        .get("activity")
        .and_then(|value| protocol::tolerant::from_value::<AgentActivity>(value.clone()).ok());
    let label = value
        .get("agent_type")
        .and_then(serde_json::Value::as_str)
        .or_else(|| value.get("provider").and_then(serde_json::Value::as_str))
        .map(str::to_owned);
    let revision = value
        .get("revision")
        .and_then(serde_json::Value::as_str)
        .and_then(|revision| SubagentRevision::parse(revision).ok())
        .map(SubagentRevision::get)
        .unwrap_or_default();
    Some(ParsedSubagent {
        id: id.to_owned(),
        status: SubagentStatus {
            lifecycle,
            activity,
            label,
            revision,
        },
    })
}

fn replace_string(target: &mut String, value: &str) {
    target.clear();
    target.push_str(value);
}

fn status_agent_label(value: &serde_json::Value, current: &str) -> String {
    let launch = value
        .get("agent")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_else(|| {
            current
                .split_once("->")
                .map_or(current, |(launch, _)| launch)
        });
    match value
        .get("active_agent")
        .and_then(serde_json::Value::as_str)
    {
        Some(active) if active != launch => format!("{launch}->{active}"),
        _ => launch.to_owned(),
    }
}

/// Run top-level `attach` against the daemon for `host`.
///
/// # Errors
///
/// Returns [`CliError`] if the daemon is unreachable, the host cannot be
/// resolved, attach negotiation fails, terminal raw mode cannot be configured, or
/// raw I/O fails.
pub(crate) async fn run_attach(
    host: &str,
    paths: &Paths,
    target: &Target,
    take: bool,
) -> Result<(), CliError> {
    // The mode cleanup a stream that kept the terminal owes. It survives the
    // small-terminal reset of the resume memory below, so a window that shrank
    // during the outage still gets the cleanup, and every exit path of the
    // loop writes it exactly once here. (#2536 R19/R20/R21, review findings 5
    // and 12)
    let mut cleanup_owed = false;
    let result = run_attach_loop(host, paths, target, take, &mut cleanup_owed).await;
    if cleanup_owed {
        finish_kept_terminal();
    }
    result
}

async fn run_attach_loop(
    host: &str,
    paths: &Paths,
    target: &Target,
    take: bool,
    cleanup_owed: &mut bool,
) -> Result<(), CliError> {
    // Every connection of this attach, retries and menu actions included, goes
    // to the peer the name selects now.
    let host = &PinnedHost::resolve(host).await?;
    // Tell the daemon which session+instance this client is itself running inside,
    // so it can refuse a self-feeding attach loop before it starts. Reported for
    // every transport: the loop is reachable even over a same-host loopback TCP
    // attach, and the daemon-id pairing prevents a false positive against a
    // different daemon that reuses the same session-id string.
    let (origin_session_id, origin_daemon_id, origin_worker_id) = self_feedback_origin();
    let attach_config = AttachConfig::load(paths)?;
    // Program-status emitter of the whole attach: reconnects carry it over, so
    // a resumed stream re-reports the mapped state instead of downgrading a
    // `done` record to `idle` (#2625). The records are terminal control
    // sequences, so a redirected or piped stdout never receives them.
    let mut program_status =
        ProgramStatus::new(attach_config.program_status && is_tty(libc::STDOUT_FILENO));
    let mut reconnect = AttachReconnectBudget::default();
    // Set once `wait_for_attach_reconnect` returns `true`: the next attach
    // follows a `Reattach` probe, so only then may a `session_not_found` or
    // `session_not_running` refusal be confirmed as an ended session. The
    // first attach reaches the same `run_attach_once` error path, and its
    // refusal must surface unchanged (it targets a wrong or dead session).
    // Never cleared once set: every refused re-attach falls through to the
    // `StreamClosed` path below, so the next iteration is only reached
    // through `wait_for_attach_reconnect` returning `true` — a fresh
    // `Reattach` probe — and a further refusal is always confirmable.
    let mut reattaching = false;
    // Offset resume memory across the reconnect loop: each framed attach
    // updates it, and the next attach presents it as a resume point.
    let mut framed_resume = FramedResume::default();
    // Shadow grid of the attach modal, carried across reconnects so a resumed
    // reattach keeps the screen instead of starting from an empty compositor.
    let mut shadow_compositor: Option<Compositor> = None;
    // `--take` claims the role on the attach the user started, not on every
    // automatic reconnect: a reconnect that repeated it would steal the role
    // back from a client that legitimately took over during the outage.
    let mut first_attach = true;
    // Short-lived streams this attach started a fresh budget for, counted from
    // the last stream that outlived the recovery bound (#2539).
    let mut budget_resets = 0_usize;

    loop {
        // A terminal too short for the menu is not tracked across reconnects:
        // its next attach starts from a snapshot and sends no resume point.
        if !resume_allowed_for_terminal(terminal_size(libc::STDOUT_FILENO).map(|(_, rows)| rows)) {
            framed_resume = FramedResume::default();
        }
        // When this stream first forwarded session bytes to the terminal. A
        // stream that does proves the path works again, which gives the next
        // outage its own reconnect window and attempt count (#2539), and its
        // lifetime from that byte bounds the consecutive-reset cap.
        let mut first_output_at: Option<Instant> = None;
        // `run_attach_once` maps every raw stream outcome to
        // `AttachStreamEnd`, and every other request runs on the menu or
        // subscription connections, which never return here. Request errors
        // therefore mean: a refused attach on the first iteration (when
        // `reattaching` is false), or a refused re-attach after a `Reattach`
        // probe (when `reattaching` is true). See `is_session_ended_refusal`
        // for why a refused re-attach is confirmed instead of propagated.
        let end = match run_attach_once(
            host,
            paths,
            target,
            origin_session_id.clone(),
            origin_daemon_id.clone(),
            origin_worker_id.clone(),
            take && first_attach,
            attach_config.liveness,
            &mut framed_resume,
            &mut shadow_compositor,
            &mut program_status,
            cleanup_owed,
            &mut first_output_at,
        )
        .await
        {
            Ok(end) => end,
            Err(error)
                if reattaching
                    && (is_session_ended_refusal(&error)
                        || matches!(
                            reconnect_decision_from_error(&error),
                            AttachReconnectDecision::Retry
                        )) =>
            {
                // The confirm ended the attach outright, or reports the
                // session alive again (a `resume` raced the stop): in the
                // latter case fall through to the normal `StreamClosed`
                // reconnect path below, where `reconnect.next` and
                // `wait_for_attach_reconnect` apply the attempt limit,
                // interval, and window. A retryable re-attach refusal
                // (a draining daemon answered `daemon_shutting_down`
                // between the probe and the re-attach) takes the same
                // path: the tail below spends one attempt per refused
                // re-attach, so the attempt limit and the window bound
                // the retry.
                if is_session_ended_refusal(&error) {
                    let ended = confirm_session_ended(host, paths, target).await?;
                    if ended {
                        write_program_status_report(&program_status.lost_report());
                        return Ok(());
                    }
                }
                AttachStreamEnd::StreamClosed
            }
            Err(error) => return Err(error),
        };
        first_attach = false;
        // A reconnect that resumes keeps the terminal and prints no retry line.
        let rows = terminal_size(libc::STDOUT_FILENO).map(|(_, rows)| rows);
        let resuming = framed_resume.resume_point().is_some() && resume_allowed_for_terminal(rows);
        if let AttachStreamEnd::SessionRemoved { worktrees_failed } = end {
            if worktrees_failed > 0 {
                eprintln!(
                    "[pohunek] session {} removed, but {worktrees_failed} worktree checkout(s) \
                     could not be deleted and need manual cleanup",
                    target.session_id
                );
            }
        }
        if let Some(delivered_at) = first_output_at {
            // The reattached stream carried session output, so the outage is
            // over. A stream that outlived the recovery bound also clears the
            // cap, because it forwarded traffic instead of dying at once: the
            // attach reconnects for as long as it runs. A short-lived stream
            // spends one of the consecutive resets only, so a path that
            // delivers the daemon's repaint and dies at once stays finite.
            reset_reconnect_budget(
                delivered_at.elapsed(),
                &attach_config,
                &mut budget_resets,
                &mut reconnect,
            );
        }
        let Some(call) = next_reconnect_call(
            &target.session_id,
            end,
            &mut reconnect,
            &attach_config,
            resuming,
        ) else {
            return Ok(());
        };
        if !reconnect_or_finish(
            host,
            paths,
            target,
            &attach_config.reconnect,
            call,
            &mut program_status,
        )
        .await?
        {
            return Ok(());
        }
        reattaching = true;
    }
}

/// Starts a fresh reconnect budget after a stream that delivered output (#2539).
///
/// The outage is over, so the next one gets its own window and attempt count. A
/// stream that outlived the recovery bound proves the path forwards traffic
/// again, which also clears the cap of consecutive short-lived streams; a
/// short-lived stream spends one of that cap only, so a path that delivers the
/// daemon's repaint and dies at once stays finite.
fn reset_reconnect_budget(
    stream_lifetime: Duration,
    config: &AttachConfig,
    budget_resets: &mut usize,
    reconnect: &mut AttachReconnectBudget,
) {
    let recovery_bound = config.liveness.recovery_bound(config.reconnect.window);
    if stream_lifetime >= recovery_bound {
        *budget_resets = 0;
    }
    if *budget_resets < MAX_RECONNECT_BUDGET_RESETS {
        *reconnect = AttachReconnectBudget::default();
        *budget_resets += 1;
    }
}

/// Reports a lost stream and spends the next reconnect permit (#2539).
///
/// Returns `None` when the stream ended through a purposeful detach, a session
/// end or a closed input, which end the attach without a reconnect.
fn next_reconnect_call(
    session_id: &str,
    end: AttachStreamEnd,
    reconnect: &mut AttachReconnectBudget,
    config: &AttachConfig,
    resuming: bool,
) -> Option<AttachReconnectCall> {
    let outage = match end {
        AttachStreamEnd::StreamClosed => AttachOutage::Closed,
        AttachStreamEnd::LivenessLost(AttachTransportLoss::Silent) => AttachOutage::Silent,
        AttachStreamEnd::LivenessLost(AttachTransportLoss::Reset) => AttachOutage::Reset,
        _ => return None,
    };
    let permit = reconnect.next(&config.reconnect, time::Instant::now());
    if outage.is_transport_loss() {
        // The outage line names the loss even when the budget grants no retry,
        // but it claims a reconnect only when one was granted.
        let claim = match permit {
            AttachReconnectPermit::Retry { .. } => "; reconnecting",
            _ => "",
        };
        eprintln!(
            "[pohunek] attach connection for session {session_id} {}{claim}",
            outage.phrase()
        );
    }
    Some(AttachReconnectCall {
        permit,
        outage,
        resuming,
    })
}

/// One spent reconnect permit with the context its lines and retry need.
#[derive(Debug, Clone, Copy)]
struct AttachReconnectCall {
    permit: AttachReconnectPermit,
    /// Why the stream ended, which the retry and give-up lines phrase.
    outage: AttachOutage,
    /// Whether the next attach presents a resume point, which keeps the retry
    /// line off a terminal that carried its modes across the gap.
    resuming: bool,
}

/// Spends one reconnect permit: retries after the probe saw the session
/// running, or ends the attach when the session is gone or lost. `false` ends
/// the loop; the attach then reports the session lost to the panel.
async fn reconnect_or_finish(
    host: &PinnedHost,
    paths: &Paths,
    target: &Target,
    config: &AttachReconnectConfig,
    call: AttachReconnectCall,
    program_status: &mut ProgramStatus,
) -> Result<bool, CliError> {
    match call.permit {
        AttachReconnectPermit::Retry { deadline, attempt } => {
            if !wait_for_attach_reconnect(host, paths, target, config, deadline, attempt, call)
                .await?
            {
                write_program_status_report(&program_status.lost_report());
                return Ok(false);
            }
            Ok(true)
        }
        AttachReconnectPermit::Disabled => {
            write_program_status_report(&program_status.lost_report());
            Ok(false)
        }
        AttachReconnectPermit::WindowExpired => {
            eprintln!(
                "[pohunek] attach reconnect window expired for session {}",
                target.session_id
            );
            write_program_status_report(&program_status.lost_report());
            Ok(false)
        }
        AttachReconnectPermit::AttemptsExhausted => {
            eprintln!(
                "[pohunek] attach stream {} after {} automatic reattach attempts for \
                 session {}; giving up",
                call.outage.phrase(),
                config.max_attempts,
                target.session_id
            );
            write_program_status_report(&program_status.lost_report());
            Ok(false)
        }
    }
}

/// Tracks session output just queued for the terminal and queues the
/// program-status reports that waited for it to leave a sequence.
async fn write_ready_program_status<W>(
    program_status: &mut ProgramStatus,
    forwarded: &[u8],
    stdout: &mut W,
) -> Result<(), CliError>
where
    W: AsyncWrite + Unpin,
{
    let report = program_status.forwarded(forwarded);
    if !report.is_empty() {
        stdout.write_all(&report).await?;
    }
    Ok(())
}

/// Writes a program-status report to the outer terminal after the attach loop
/// tore its own output down. Best effort: the report is a terminal hint, and
/// the caller already reports the real failure on stderr.
fn write_program_status_report(report: &[u8]) {
    use std::io::Write as _;
    if report.is_empty() {
        return;
    }
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(report);
    let _ = stdout.flush();
}

/// Writes the mode cleanup when the last stream kept the terminal for a resume
/// that never happened — the reconnect window or the attempt budget ran out —
/// so the shell never inherits the agent's modes. (#2536 R19)
fn finish_kept_terminal() {
    use std::io::Write as _;
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(ATTACH_TERMINAL_MODE_CLEANUP);
    let _ = stdout.flush();
}

#[expect(
    clippy::too_many_arguments,
    reason = "one attach attempt threads host, origin, take, resume memory, the carried shadow grid and the cleanup debt through a single call"
)]
async fn run_attach_once(
    host: &PinnedHost,
    paths: &Paths,
    target: &Target,
    origin_session_id: Option<SessionId>,
    origin_daemon_id: Option<String>,
    origin_worker_id: Option<String>,
    take: bool,
    liveness: AttachLivenessConfig,
    framed_resume: &mut FramedResume,
    shadow_compositor: &mut Option<Compositor>,
    program_status: &mut ProgramStatus,
    cleanup_owed: &mut bool,
    first_output_at: &mut Option<Instant>,
) -> Result<AttachStreamEnd, CliError> {
    let initial_dimensions = current_terminal_dimensions();
    let resume_point = framed_resume.resume_point();
    // The terminal still carries the modes of the previous stream when that
    // stream kept it (`cleanup_owed`), whether or not this attach presents a
    // resume point: a small terminal drops the point but not the debt.
    let kept_terminal = resume_point.is_some() || *cleanup_owed;
    let attach_request = build_attach_request(
        target,
        initial_dimensions,
        origin_session_id,
        origin_daemon_id,
        origin_worker_id,
        take.then_some(protocol::AttachOwnership::Take),
        Some(attach_client_label()),
        Some(protocol::AttachStreamFormat::Framed),
        resume_point,
    )?;
    let mut client = Client::connect_pinned(host, paths).await?;
    let result = client.request(&attach_request).await?;
    let attach: SessionAttachResult = protocol::tolerant::from_value(result)?;
    // A daemon that predates framed attaches ignores the request and echoes
    // no format: the client falls back to the raw stream.
    let framed = attach.stream_format == Some(protocol::AttachStreamFormat::Framed);
    if attach.is_owner == Some(false) {
        eprintln!(
            "pohunek: attached as a viewer; another client owns this session's size and input"
        );
    }

    // Open the raw second connection over the same transport as the control
    // connection. The SDK writes the daemon attach prelude before returning, so
    // the CLI only owns terminal resize/forward/detach behavior.
    let stream = client.attach_raw(&attach.stream_id).await?;
    // An overlay TCP path can stop forwarding without a FIN, which would leave
    // the attach blocked in a read nobody answers. The kernel keepalive of the
    // stream socket is the client's only detector of that (#2539); the local
    // Unix socket has none and is left alone.
    if let RawStream::Remote(remote) = &stream {
        apply_attach_keepalive(remote, liveness);
    }
    match stream {
        // Box the large attach future to keep this enclosing future small.
        RawStream::Local(stream) => {
            Box::pin(attach_over_stream(
                stream,
                client,
                &attach.stream_id,
                host,
                paths,
                target,
                initial_dimensions,
                framed_resume,
                shadow_compositor,
                program_status,
                framed,
                kept_terminal,
                cleanup_owed,
                first_output_at,
                AttachStreamTransport::Local,
            ))
            .await
        }
        RawStream::Remote(stream) => {
            Box::pin(attach_over_stream(
                stream,
                client,
                &attach.stream_id,
                host,
                paths,
                target,
                initial_dimensions,
                framed_resume,
                shadow_compositor,
                program_status,
                framed,
                kept_terminal,
                cleanup_owed,
                first_output_at,
                AttachStreamTransport::Remote,
            ))
            .await
        }
        RawStream::Ssh(stream) => {
            Box::pin(attach_over_stream(
                stream,
                client,
                &attach.stream_id,
                host,
                paths,
                target,
                initial_dimensions,
                framed_resume,
                shadow_compositor,
                program_status,
                framed,
                kept_terminal,
                cleanup_owed,
                first_output_at,
                // The ssh channel is a network path: a read error means the
                // link died, not that the daemon refused the stream.
                AttachStreamTransport::Ssh,
            ))
            .await
        }
        _ => unreachable!("unsupported raw attach stream transport"),
    }
}

/// Sets the kernel keepalive of `stream` from `liveness` (#2539).
///
/// A failed setup is reported once per attach attempt and otherwise ignored:
/// the connection works without it, and refusing it would turn a socket-option
/// error into an outage. The Linux `TCP_USER_TIMEOUT` is deliberately not set
/// — it also aborts a peer that only advertises a zero window, which the
/// attach reaches legitimately while a program does not read a paste, so the
/// detection would tear down a live session.
fn apply_attach_keepalive(stream: &TcpStream, liveness: AttachLivenessConfig) {
    if !liveness.is_enabled() {
        return;
    }
    let keepalive = TcpKeepalive::new()
        .with_time(liveness.interval)
        .with_interval(liveness.interval)
        .with_retries(liveness.probe_count());
    if let Err(error) = SockRef::from(stream).set_tcp_keepalive(&keepalive) {
        eprintln!(
            "[pohunek] attach keepalive setup failed: {error}; a peer that disappears without \
             closing the connection is noticed only when the kernel gives up on it"
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttachStreamEnd {
    Detached,
    InputClosed,
    SessionStopped,
    /// The session was removed; `worktrees_failed` checkouts stay on disk.
    SessionRemoved {
        worktrees_failed: u32,
    },
    StreamClosed,
    /// The stream's transport stopped answering: the peer vanished or the
    /// overlay path failed without a FIN. The attach reconnects like it does
    /// after a close, and the daemon is never asked whether the session
    /// ended, because the control connection of the attach sits on the same
    /// dead path (#2539).
    LivenessLost(AttachTransportLoss),
}

/// What the transport reported when the attach stream went away (#2539).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttachTransportLoss {
    /// Nothing arrived and nothing was acknowledged: the kernel gave up on the
    /// connection (`ETIMEDOUT`), as a keepalive that ran out on a peer which
    /// vanished without a close does.
    Silent,
    /// The path answered with a reset or refused the bytes (`ECONNRESET`,
    /// `EPIPE`, an unreachable network), as a resumed half-open connection
    /// does.
    Reset,
}

/// Why the attach stream ended, as the reconnect lines phrase it (#2539).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttachOutage {
    /// The daemon closed the stream with a FIN: the ordinary reconnect.
    Closed,
    /// The transport stopped answering (see [`AttachTransportLoss::Silent`]).
    Silent,
    /// The transport was reset (see [`AttachTransportLoss::Reset`]).
    Reset,
}

impl AttachOutage {
    /// The phrase the outage and retry lines use for this outage.
    fn phrase(self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::Silent => "stopped responding",
            Self::Reset => "was reset",
        }
    }

    /// Whether the stream was lost rather than closed, which the client
    /// reports on its own line because no close explains it.
    fn is_transport_loss(self) -> bool {
        !matches!(self, Self::Closed)
    }
}

/// Bridges the terminal and stream after attach negotiation.
#[expect(
    clippy::too_many_arguments,
    reason = "the attach future threads the pinned host, paths, target, terminal size, resume memory and framing through one call"
)]
async fn attach_over_stream<S>(
    stream: S,
    mut client: Client,
    stream_id: &str,
    host: &PinnedHost,
    paths: &Paths,
    target: &Target,
    initial_dimensions: Option<TerminalDimensions>,
    framed_resume: &mut FramedResume,
    shadow_compositor: &mut Option<Compositor>,
    program_status: &mut ProgramStatus,
    framed: bool,
    kept_terminal: bool,
    cleanup_owed: &mut bool,
    first_output_at: &mut Option<Instant>,
    transport: AttachStreamTransport,
) -> Result<AttachStreamEnd, CliError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // A terminal large enough for the menu tracks status for its dialog; an
    // emitting attach tracks status for the program-status records at every
    // terminal size (#2625).
    let menu_size =
        terminal_size(libc::STDOUT_FILENO).filter(|&(_, rows)| rows >= MIN_ROWS_FOR_MENU);
    let (modal, status_updates) = if menu_size.is_some() || program_status.is_enabled() {
        let snapshot =
            load_initial_status_snapshot(&mut client, host.label(), &target.session_id).await;
        // Best-effort live status updates keep the transient modal current. A
        // dropped subscription leaves the last snapshot available without
        // interrupting raw terminal passthrough.
        let updates = spawn_status_updates(
            host.clone(),
            paths.clone(),
            target.session_id.clone(),
            snapshot.clone(),
        );
        // A resumed reconnect keeps the shadow grid the previous stream fed,
        // so the menu background and the screen survive the gap; a repaint
        // resets it when it arrives.
        let modal = menu_size.map(|(cols, rows)| {
            let compositor = shadow_compositor
                .take()
                .unwrap_or_else(|| Compositor::new(cols, rows));
            ModalState {
                compositor,
                snapshot: snapshot.clone(),
                pending_output: Vec::new(),
                active: false,
            }
        });
        (modal, Some(updates))
    } else {
        (None, None)
    };

    forward_attached_stream(
        AttachIo {
            stream,
            stdin: tokio::io::stdin(),
            stdout: tokio::io::stdout(),
            transport,
        },
        client,
        stream_id.to_owned(),
        AttachControlContext {
            host: host.clone(),
            paths: paths.clone(),
            target: target.clone(),
        },
        modal,
        status_updates,
        program_status,
        initial_dimensions,
        framed_resume,
        shadow_compositor,
        framed,
        kept_terminal,
        cleanup_owed,
        first_output_at,
    )
    .await
}

async fn load_initial_status_snapshot(
    client: &mut Client,
    host: &str,
    session_id: &str,
) -> AttachStatusSnapshot {
    let mut snapshot = AttachStatusSnapshot::unknown(&status_host_label(host), session_id);
    let Ok(request) =
        request_with_params(method::SESSION_INSPECT, &SessionId(session_id.to_owned()))
    else {
        return snapshot;
    };
    let Ok(info) = client.request(&request).await else {
        return snapshot;
    };
    snapshot.update_from_session_value(&info);
    snapshot
}

// Host routing is the transport's job; the request carries only the session id
// (identical on either side), never the host. The `origin_*` pair is the
// session+daemon this client runs inside; reporting it lets the daemon reject a
// self-feeding attach (see [`self_feedback_origin`]).
#[expect(
    clippy::too_many_arguments,
    reason = "the attach request carries every optional attach attribute the daemon validates separately"
)]
fn build_attach_request(
    target: &Target,
    initial_dimensions: Option<TerminalDimensions>,
    origin_session_id: Option<SessionId>,
    origin_daemon_id: Option<String>,
    origin_worker_id: Option<String>,
    ownership: Option<protocol::AttachOwnership>,
    client_label: Option<String>,
    stream_format: Option<protocol::AttachStreamFormat>,
    resume: Option<protocol::AttachResumePoint>,
) -> Result<Request, CliError> {
    request_with_params(
        method::SESSION_ATTACH,
        &SessionAttachParams {
            session_id: SessionId(target.session_id.clone()),
            initial_dimensions,
            origin_session_id,
            origin_daemon_id,
            origin_worker_id,
            ownership,
            client_label,
            stream_format,
            resume,
        },
    )
}

/// Non-secret label `session.inspect` shows for this attach client.
///
/// The process id disambiguates concurrent attaches from the same host without
/// exposing a path or identity. Bounded well under the daemon's 64-byte limit.
fn attach_client_label() -> String {
    format!("cli-{}", std::process::id())
}

/// Whether a terminal of `rows` rows may carry a resume point across a
/// reconnect. A terminal shorter than [`MIN_ROWS_FOR_MENU`] is not tracked
/// across reconnects: its next attach starts from a snapshot and sends no
/// resume point (the stderr retry line stays as today). A non-tty output
/// (`None`) keeps the resume: bytes are applied to the pipe either way.
/// (#2536 R21)
fn resume_allowed_for_terminal(rows: Option<u16>) -> bool {
    rows.is_none_or(|rows| rows >= MIN_ROWS_FOR_MENU)
}

/// Whether the teardown keeps the terminal (screen and modes) across a
/// reconnect: only a framed stream that ended as a plain close and still has
/// a resume point resumes, so only then is the mode cleanup withheld — it is
/// never written before a resume. (#2536 R19, review finding 2)
fn keeps_terminal_across_reconnect(framed: bool, outcome_closed: bool, resume_point: bool) -> bool {
    framed && outcome_closed && resume_point
}

/// Resume memory a framed CLI attach carries across reconnects.
///
/// The decoder fills it from the frames it applies; the next attach presents
/// it as a resume point, so a short outage replays only the missing bytes.
#[derive(Debug, Default, Clone)]
struct FramedResume {
    runtime: Option<protocol::SessionRuntimeIdentity>,
    last_offset: Option<protocol::OutputOffset>,
}

impl FramedResume {
    /// The resume point the next attach presents; `None` while the stream
    /// carried no runtime or no applied offset yet.
    fn resume_point(&self) -> Option<protocol::AttachResumePoint> {
        let runtime = self.runtime.as_ref()?;
        let last_offset = self.last_offset?;
        protocol::AttachResumePoint::new(
            runtime.worker_instance_id().to_owned(),
            runtime.runtime_generation(),
            last_offset,
        )
        .ok()
    }
}

/// One decoded frame event of a framed attach stream.
#[derive(Debug)]
enum FramedEvent {
    /// PTY bytes to show; the client has applied everything below `next`.
    Bytes {
        payload: Vec<u8>,
        next: Option<protocol::OutputOffset>,
    },
    /// One fragment of a terminal repaint.
    ///
    /// Applied like bytes, but the resume point moves to the snapshot
    /// watermark only once the whole repaint arrived (`complete`); a cut
    /// inside the repaint leaves no resume point, so the next attach starts
    /// from a snapshot instead of replaying onto a half-repainted screen.
    Repaint {
        payload: Vec<u8>,
        /// Terminal geometry at the snapshot point.
        dimensions: (u16, u16),
        /// Output offset the snapshot represents.
        watermark: protocol::OutputOffset,
        /// Whether this fragment completes the repaint.
        complete: bool,
    },
    /// The runtime the following offsets belong to.
    Runtime(protocol::SessionRuntimeIdentity),
    /// The stream reported an output range it no longer retains.
    ///
    /// The repaint that follows carries its own watermark, and the bytes below
    /// the gap were never applied, so the resume point goes: a resume point
    /// recorded before the gap would name an offset this client never saw.
    Gap,
    /// The runtime's output ended; the daemon closes the stream after it.
    Exit,
}

/// Incremental decoder of the length-prefixed framed attach stream.
struct FramedDecoder {
    buffer: Vec<u8>,
}

impl FramedDecoder {
    fn new() -> Self {
        Self { buffer: Vec::new() }
    }

    /// Decodes every complete frame in `input`, keeping the tail.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Io`] when a frame exceeds its bound or a document
    /// is malformed.
    fn feed(&mut self, input: &[u8]) -> Result<Vec<FramedEvent>, CliError> {
        self.buffer.extend_from_slice(input);
        // A refused redeem answers the attach connection with one JSON line
        // before any frame exists (the daemon validates the token before it
        // streams). Reading it as a length prefix would turn the `{` into a
        // ~2 GB frame size and report a meaningless framing error instead of
        // the daemon's typed refusal.
        if let Some(line_error) = self.take_refusal_line() {
            return Err(line_error);
        }
        if self.buffer.first() == Some(&b'{') {
            // The refusal line arrived in pieces: a frame's length prefix never
            // starts with `{`, so this is still the line. Wait for its end
            // instead of reading the partial line as a frame length.
            if self.buffer.len() > MAX_REFUSAL_LINE_BYTES {
                return Err(framing_error(format!(
                    "framed attach refusal line exceeds {MAX_REFUSAL_LINE_BYTES} bytes"
                )));
            }
            return Ok(Vec::new());
        }
        let mut events = Vec::new();
        loop {
            if self.buffer.len() < 4 {
                break;
            }
            let length = u32::from_be_bytes([
                self.buffer[0],
                self.buffer[1],
                self.buffer[2],
                self.buffer[3],
            ]);
            let length = usize::try_from(length).unwrap_or(usize::MAX);
            if length > protocol::MAX_ATTACH_FRAME_BYTES {
                return Err(framing_error(format!(
                    "framed attach frame is {length} bytes; maximum is {}",
                    protocol::MAX_ATTACH_FRAME_BYTES
                )));
            }
            if self.buffer.len() < 4 + length {
                break;
            }
            let rest = self.buffer.split_off(4 + length);
            let document = std::mem::take(&mut self.buffer);
            self.buffer = rest;
            // Decode tolerantly: a frame kind a newer daemon added maps to
            // `Unknown` and is ignored whole below, instead of failing the
            // attach. The payload rules of the known kinds still apply.
            let frame =
                protocol::tolerant::from_slice::<protocol::AttachStreamFrame>(&document[4..])
                    .map_err(|error| {
                        framing_error(format!("framed attach frame is invalid: {error}"))
                    })?;
            frame
                .validate()
                .map_err(|error| framing_error(error.to_string()))?;
            match frame.kind {
                protocol::AttachStreamFrameKind::Runtime { runtime } => {
                    events.push(FramedEvent::Runtime(runtime));
                }
                protocol::AttachStreamFrameKind::Replay { offset }
                | protocol::AttachStreamFrameKind::Output { offset } => {
                    let applied = protocol::OutputOffset::new(
                        offset.get().saturating_add(frame.payload().len() as u64),
                    );
                    events.push(FramedEvent::Bytes {
                        payload: frame.payload(),
                        next: Some(applied),
                    });
                }
                protocol::AttachStreamFrameKind::Snapshot {
                    ref snapshot,
                    ref fragment,
                } => {
                    // A snapshot repaints the screen from its watermark; the
                    // offsets below it are obsolete. The watermark becomes the
                    // resume point only once the last fragment arrived.
                    let payload = frame.payload();
                    let complete = fragment.as_ref().is_none_or(|fragment| {
                        let end = fragment
                            .offset
                            .saturating_add(u64::try_from(payload.len()).unwrap_or(u64::MAX));
                        end >= fragment.total_bytes
                    });
                    events.push(FramedEvent::Repaint {
                        payload,
                        dimensions: (snapshot.dimensions.cols(), snapshot.dimensions.rows()),
                        watermark: snapshot.watermark,
                        complete,
                    });
                }
                // The missing range is not replayed; the snapshot that follows
                // repaints and carries its own watermark, and the resume point
                // recorded before the gap would name an offset this client
                // never applied. A frame kind this build does not know is
                // ignored whole: its payload was never part of this client's
                // offset contract.
                protocol::AttachStreamFrameKind::Gap { .. } => events.push(FramedEvent::Gap),
                protocol::AttachStreamFrameKind::Unknown => {}
                protocol::AttachStreamFrameKind::Exit => events.push(FramedEvent::Exit),
            }
        }
        Ok(events)
    }
}

fn framing_error(message: String) -> CliError {
    CliError::Io(std::io::Error::other(message))
}

/// Upper bound on the one-line JSON refusal a refused redeem may open with.
///
/// The daemon writes a single response line, so a stream that starts with `{`
/// and grows past this without a newline is not a refusal.
const MAX_REFUSAL_LINE_BYTES: usize = 64 * 1024;

impl FramedDecoder {
    /// Consumes a one-line JSON refusal if the stream opened with one.
    ///
    /// Returns `None` while no complete line arrived yet and while the stream
    /// carries frames: a frame's length prefix never starts with `{`, so the
    /// first byte tells the two apart.
    fn take_refusal_line(&mut self) -> Option<CliError> {
        if self.buffer.first() != Some(&b'{') {
            return None;
        }
        let newline = self.buffer.iter().position(|byte| *byte == b'\n')?;
        let line: Vec<u8> = self.buffer.drain(..=newline).collect();
        Some(refusal_error(&line))
    }
}

/// Maps a refused attach's JSON line onto the daemon's typed error.
///
/// The line is a serialized [`protocol::Response`] carrying the error the
/// redeem refused with (`session_not_running`, `attach_self_feedback`, ...);
/// reporting it as such is what lets the caller decide about the session.
fn refusal_error(line: &[u8]) -> CliError {
    match protocol::tolerant::from_slice::<protocol::Response>(line) {
        Ok(response) => match response.into_result() {
            Ok(_value) => framing_error(
                "framed attach opened with a response line that carries no error".to_owned(),
            ),
            Err(error) => CliError::Protocol(error),
        },
        Err(error) => framing_error(format!(
            "framed attach opened with an undecodable refusal line: {error}"
        )),
    }
}

/// Feeds one read into the framed decoder and applies the decoded frames.
fn feed_framed_events(
    input: &[u8],
    framed_decoder: &mut Option<FramedDecoder>,
    framed_resume: &mut FramedResume,
) -> Result<Vec<FramedEvent>, CliError> {
    let Some(decoder) = framed_decoder.as_mut() else {
        return Ok(Vec::new());
    };
    let events = decoder.feed(input)?;
    for event in &events {
        match event {
            FramedEvent::Runtime(runtime) => {
                // Offsets belong to one runtime life: a restarted worker (or a
                // recreated one) makes the remembered offset foreign, and
                // presenting it would replay another life's range onto this
                // screen. (#2536 R5, review finding 7)
                if framed_resume.runtime.as_ref() != Some(runtime) {
                    framed_resume.last_offset = None;
                }
                framed_resume.runtime = Some(runtime.clone());
            }
            FramedEvent::Gap => framed_resume.last_offset = None,
            FramedEvent::Bytes { .. } | FramedEvent::Repaint { .. } | FramedEvent::Exit => {}
        }
    }
    Ok(events)
}

/// The (session, daemon instance) this attach is being launched from, when
/// reporting it lets the daemon refuse a self-feeding loop (attaching to a
/// session from inside its own terminal pipes its output back into its input).
///
/// Read from `POHUNEK_SESSION_ID` / `POHUNEK_DAEMON_ID`, which the daemon injects
/// into every session PTY, so both are present exactly when this process runs
/// inside a session's PTY. Reported regardless of the target host: the daemon
/// compares them against its OWN live instance, so a remote/loopback attach to a
/// *different* daemon (which reuses the same id string) is not falsely rejected,
/// while a same-host loopback to this daemon is correctly caught.
fn self_feedback_origin() -> (Option<SessionId>, Option<String>, Option<String>) {
    self_feedback_origin_from(
        std::env::var(ENV_SESSION_ID).ok(),
        std::env::var(ENV_DAEMON_ID).ok(),
        std::env::var(ENV_WORKER_ID).ok(),
    )
}

/// Pure core of [`self_feedback_origin`], split out so empty-value filtering is
/// unit-testable without touching the process env.
fn self_feedback_origin_from(
    raw_session_id: Option<String>,
    raw_daemon_id: Option<String>,
    raw_worker_id: Option<String>,
) -> (Option<SessionId>, Option<String>, Option<String>) {
    let session_id = raw_session_id.filter(|id| !id.is_empty()).map(SessionId);
    let daemon_id = raw_daemon_id.filter(|id| !id.is_empty());
    let worker_id = raw_worker_id.filter(|id| !id.is_empty());
    (session_id, daemon_id, worker_id)
}

fn build_detach_request(stream_id: &str) -> Result<Request, CliError> {
    request_with_params(
        method::SESSION_DETACH,
        &SessionDetachParams {
            stream_id: stream_id.to_owned(),
        },
    )
}

fn build_inspect_request(target: &Target) -> Result<Request, CliError> {
    request_with_params(
        method::SESSION_INSPECT,
        &SessionId(target.session_id.clone()),
    )
}

fn build_resize_request(
    target: &Target,
    cols: u16,
    rows: u16,
    attach: Option<&str>,
) -> Result<Request, CliError> {
    request_with_params(
        method::SESSION_RESIZE,
        &SessionResizeParams {
            session_id: SessionId(target.session_id.clone()),
            cols,
            rows,
            attach: attach.map(str::to_owned),
        },
    )
}

fn build_menu_new_session_request(
    _target: &Target,
    source: &SessionInfo,
    cols: u16,
    rows: u16,
) -> Result<Request, CliError> {
    request_with_params(
        method::SESSION_NEW,
        &SessionNewParams {
            client_request_id: None,
            agent: source.agent.clone(),
            name: None,
            cwd: Some(source.cwd.clone()),
            cols,
            rows,
            project: None,
            repo: None,
            branch: None,
            base_branch: None,
            input: None,
            extended_input_ready_wait: None,
            branch_source: None,
            on_diverged: None,
            input_ack_timeout_ms: None,
            metadata: std::collections::BTreeMap::new(),
            secret_env: protocol::SessionSecretEnv::default(),
            context_package_digest: None,
            fetch_ref: None,
            agent_options: std::collections::BTreeMap::new(),
            skip_repo_hooks: false,
        },
    )
}

fn build_menu_rename_request(target: &Target, name: &str) -> Result<Request, CliError> {
    request_with_params(
        method::SESSION_RENAME,
        &SessionRenameParams {
            session_id: SessionId(target.session_id.clone()),
            name: Some(name.to_owned()),
        },
    )
}

/// Builds the dialog header rows: session identity first, live state last.
fn render_dialog_header(snapshot: &AttachStatusSnapshot) -> Vec<String> {
    let session = if snapshot.name == snapshot.id {
        snapshot.id.clone()
    } else {
        format!("{} ({})", snapshot.name, snapshot.id)
    };
    let mut rows = vec![
        format!("session: {session}"),
        format!("host: {}", snapshot.host),
        format!("project: {}", snapshot.project),
    ];
    if let Some(branch) = snapshot.branch.as_deref() {
        rows.push(format!("branch: {branch}"));
    }
    rows.push(
        [
            format!("agent: {}", snapshot.agent),
            format!("state: {}", snapshot.state),
            format!("activity: {}", snapshot.activity),
        ]
        .join(HEADER_FIELD_SEPARATOR),
    );
    rows
}

fn status_host_label(host: &str) -> String {
    if host.is_empty() {
        "local".to_owned()
    } else {
        host.to_owned()
    }
}

fn spawn_status_updates(
    host: PinnedHost,
    paths: Paths,
    session_id: String,
    initial: AttachStatusSnapshot,
) -> StatusUpdates {
    let (tx, rx) = mpsc::unbounded_channel();
    let (cancel_tx, mut cancel_rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        tokio::select! {
            _ = &mut cancel_rx => {}
            () = run_status_updates(host, paths, session_id, initial, tx) => {}
        }
    });
    StatusUpdates {
        receiver: rx,
        cancel: Some(cancel_tx),
        task,
    }
}

async fn run_status_updates(
    host: PinnedHost,
    paths: Paths,
    session_id: String,
    mut snapshot: AttachStatusSnapshot,
    tx: mpsc::UnboundedSender<AttachStatusSnapshot>,
) {
    // Subscribe before the inspect: the daemon replays nothing to a new
    // subscriber, so a transition published between an inspect and a later
    // subscribe would be lost. Events the subscription buffers while the
    // inspect runs are read afterwards, and those the inspect already covers
    // are dropped as stale.
    let Ok(subscriber) = Client::connect_pinned(&host, &paths).await else {
        return;
    };
    let Ok(mut client) = Client::connect_pinned(&host, &paths).await else {
        return;
    };
    let request = Request::new(
        request_id(method::SUBSCRIBE),
        method::SUBSCRIBE,
        serde_json::Value::Null,
    );
    let Ok(request) = request else {
        return;
    };
    let Ok(mut subscription) = subscriber.into_sdk().subscribe(&request).await else {
        return;
    };
    let mut cursor = inspect_status(&mut client, &session_id, &mut snapshot).await;
    if tx.send(snapshot.clone()).is_err() {
        return;
    }
    while let Ok(Some(line)) = subscription.next_line().await {
        let Ok(event) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        let before = snapshot.clone();
        match event.get("event").and_then(serde_json::Value::as_str) {
            // The daemon dropped events for this subscriber: re-seed from a
            // fresh inspect, which carries every transition it missed.
            Some(event::SUBSCRIPTION_LAGGED) => {
                cursor = inspect_status(&mut client, &session_id, &mut snapshot).await;
            }
            Some(event::AGENT_STATE) => {
                let at = ActivityCursor::of_agent_state(&event);
                if !ActivityCursor::is_older(at.as_ref(), cursor.as_ref()) {
                    snapshot.update_from_event_value(&event);
                    ActivityCursor::advance(&mut cursor, at);
                }
            }
            Some(event::SESSION_CREATED | event::SESSION_UPDATED | event::SESSION_STOPPED) => {
                snapshot.update_from_event_value(&event);
                // A session event carries no activity cursor, so its activity
                // cannot be ordered; every activity change of a live runtime
                // is also published as an ordered `agent_state`. Once a cursor
                // exists, the lifecycle and the rest of the session apply and
                // the activity of the cursor's live runtime stays as shown.
                if ActivityCursor::same_live_runtime(cursor.as_ref(), event.get("session")) {
                    snapshot.keep_activity_of(&before);
                }
            }
            _ => snapshot.update_from_event_value(&event),
        }
        if snapshot != before && tx.send(snapshot.clone()).is_err() {
            return;
        }
    }
}

/// Applies a fresh `session.inspect` to `snapshot` and returns its activity
/// cursor, the position later activity updates are ordered against; `None`
/// when the inspect failed or carried no cursor.
async fn inspect_status(
    client: &mut Client,
    session_id: &str,
    snapshot: &mut AttachStatusSnapshot,
) -> Option<ActivityCursor> {
    let request =
        request_with_params(method::SESSION_INSPECT, &SessionId(session_id.to_owned())).ok()?;
    let info = client.request(&request).await.ok()?;
    snapshot.update_from_session_value(&info);
    ActivityCursor::of_session(&info)
}

/// Position of an activity value in the daemon's order: the activity epoch,
/// the revision within it, and the runtime it belongs to. Two cursors are
/// ordered only within one epoch and one runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ActivityCursor {
    epoch: String,
    revision: protocol::ActivityRevision,
    runtime: Option<String>,
}

impl ActivityCursor {
    fn from_parts(
        epoch: Option<&serde_json::Value>,
        revision: Option<&serde_json::Value>,
        runtime: Option<&serde_json::Value>,
    ) -> Option<Self> {
        Some(Self {
            epoch: epoch?.as_str()?.to_owned(),
            revision: protocol::tolerant::from_value(revision?.clone()).ok()?,
            runtime: runtime
                .and_then(|runtime| runtime.get("worker_instance_id"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
        })
    }

    /// The cursor of an `agent_state` event.
    fn of_agent_state(event: &serde_json::Value) -> Option<Self> {
        Self::from_parts(
            event.get("activity_epoch"),
            event.get("revision"),
            event.get("runtime"),
        )
    }

    /// Whether `session` reports the runtime of `current` as live; `false`
    /// without a cursor. Only a live runtime publishes every activity change
    /// as an `agent_state`: a report while it reconnects reaches subscribers
    /// as a session event alone.
    fn same_live_runtime(current: Option<&Self>, session: Option<&serde_json::Value>) -> bool {
        let Some(current) = current else {
            return false;
        };
        let Some(runtime) = session.and_then(|session| session.get("runtime")) else {
            return false;
        };
        runtime.get("state").and_then(serde_json::Value::as_str) == Some("live")
            && runtime
                .get("worker_instance_id")
                .and_then(serde_json::Value::as_str)
                == current.runtime.as_deref()
    }

    /// The cursor of a `session.inspect` result; session events carry none.
    fn of_session(session: &serde_json::Value) -> Option<Self> {
        Self::from_parts(
            session.get("activity_epoch"),
            session.get("activity_revision"),
            session.get("runtime"),
        )
    }

    /// Whether `at` is strictly older than `current`; an update either side
    /// cannot order is not older.
    fn is_older(at: Option<&Self>, current: Option<&Self>) -> bool {
        match (at, current) {
            (Some(at), Some(current)) => {
                at.epoch == current.epoch
                    && at.runtime == current.runtime
                    && at.revision < current.revision
            }
            _ => false,
        }
    }

    /// Moves `current` to `at` once an update at `at` was applied.
    fn advance(current: &mut Option<Self>, at: Option<Self>) {
        if at.is_some() {
            *current = at;
        }
    }
}

impl StatusUpdates {
    async fn shutdown(mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        let _ = self.task.await;
    }
}

async fn shutdown_status_updates(updates: &mut Option<StatusUpdates>) {
    if let Some(updates) = updates.take() {
        updates.shutdown().await;
    }
}

async fn prepare_attach_terminal(
    updates: &mut Option<StatusUpdates>,
) -> Result<
    (
        Option<RawTerminal>,
        TerminalOutputGuard,
        tokio::signal::unix::Signal,
    ),
    CliError,
> {
    let terminal = match RawTerminal::enable(libc::STDIN_FILENO) {
        Ok(terminal) => terminal,
        Err(error) => {
            shutdown_status_updates(updates).await;
            return Err(error);
        }
    };
    let winch = match signal(SignalKind::window_change()) {
        Ok(winch) => winch,
        Err(error) => {
            shutdown_status_updates(updates).await;
            return Err(CliError::Io(error));
        }
    };
    // Output cleanup follows the physical output terminal independently of
    // whether stdin could enter raw mode (for example, piped stdin with a TTY
    // stdout can still receive mode-enabling agent output).
    let output = TerminalOutputGuard::new(is_tty(libc::STDOUT_FILENO));
    Ok((terminal, output, winch))
}

/// Whether a dialog frame may be queued: an open dialog adds a frame per key or
/// status event, so it waits while the terminal holds a full queue. Terminal
/// input without a dialog is never held back.
fn menu_may_paint<O>(modal: Option<&ModalState>, stdout: &BufferedOutput<O>) -> bool
where
    O: AsyncWrite + Unpin,
{
    stdout.queued() < OUTPUT_QUEUE_BYTES || !modal.is_some_and(|modal| modal.active)
}

/// Writes as much of `queue` to `stream` as it takes without waiting and leaves
/// the rest in the queue.
async fn write_available<W>(stream: &mut W, queue: &mut Vec<u8>) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    std::future::poll_fn(|cx| {
        while !queue.is_empty() {
            match std::pin::Pin::new(&mut *stream).poll_write(cx, queue) {
                std::task::Poll::Pending => break,
                std::task::Poll::Ready(Ok(0)) => {
                    return std::task::Poll::Ready(Err(std::io::ErrorKind::WriteZero.into()));
                }
                std::task::Poll::Ready(Ok(written)) => {
                    queue.drain(..written);
                }
                std::task::Poll::Ready(Err(error)) => return std::task::Poll::Ready(Err(error)),
            }
        }
        std::task::Poll::Ready(Ok(()))
    })
    .await
}

/// Writes the queued output before the terminal leaves raw mode, so it is not
/// processed by the restored line discipline. A write error surfaces on the
/// next write.
async fn flush_output_before_restore<W>(stdout: &mut W)
where
    W: AsyncWrite + Unpin,
{
    let _ = time::timeout(OUTPUT_FLUSH_BEFORE_RESTORE_TIMEOUT, stdout.flush()).await;
}

/// Renders the active modal dialog with its session header.
async fn paint_modal<W>(writer: &mut W, modal: &mut ModalState) -> Result<(), CliError>
where
    W: AsyncWrite + Unpin,
{
    if !modal.active {
        return Ok(());
    }
    modal
        .compositor
        .set_overlay_header(render_dialog_header(&modal.snapshot));
    let frame = modal.compositor.render();
    writer.write_all(&frame).await?;
    Ok(())
}

/// Restores passthrough and replays output received while the modal was open.
async fn close_modal<W>(writer: &mut W, modal: Option<&mut ModalState>) -> Result<(), CliError>
where
    W: AsyncWrite + Unpin,
{
    let Some(modal) = modal.filter(|modal| modal.active) else {
        return Ok(());
    };
    writer.write_all(&modal.compositor.restore()).await?;
    writer.write_all(&modal.pending_output).await?;
    modal.pending_output.clear();
    modal.active = false;
    Ok(())
}

async fn restore_terminal_output_modes<W>(writer: &mut W) -> Result<(), CliError>
where
    W: AsyncWrite + Unpin,
{
    writer.write_all(ATTACH_TERMINAL_MODE_CLEANUP).await?;
    writer.flush().await?;
    Ok(())
}

/// Opens the modal and paints its frozen background immediately.
async fn open_modal<W>(writer: &mut W, modal: Option<&mut ModalState>) -> Result<(), CliError>
where
    W: AsyncWrite + Unpin,
{
    if let Some(modal) = modal {
        modal.active = true;
        paint_modal(writer, modal).await?;
    }
    Ok(())
}

/// Awaits the next status snapshot, or never resolves when updates are absent.
///
/// Kept as a named future so the `select!` arm stays a single line and the loop
/// body fits its line budget.
async fn recv_status_update(updates: &mut Option<StatusUpdates>) -> Option<AttachStatusSnapshot> {
    match updates.as_mut() {
        Some(updates) => updates.receiver.recv().await,
        None => None,
    }
}

/// Handles one socket read, settling a stream close against any pending
/// termination request.
async fn handle_socket_read<W>(
    input: &[u8],
    stdout: &mut W,
    modal: &mut Option<ModalState>,
    menu: &mut MenuRuntime,
    (target, terminal): (&Target, &mut Option<RawTerminal>),
) -> Result<Option<AttachStreamEnd>, CliError>
where
    W: AsyncWrite + Unpin,
{
    let Some(end) = handle_socket_output(input, stdout, modal, menu).await? else {
        return Ok(None);
    };
    settle_stream_close(end, target, menu, modal, terminal, stdout)
        .await
        .map(Some)
}

/// Lets an in-flight stop or remove finish before a closed stream is treated
/// as a loss to reconnect from.
///
/// A deliberate termination ends the attach for good; reconnecting to a removed
/// session would only fail with `session_not_found`.
async fn settle_stream_close<W>(
    end: AttachStreamEnd,
    target: &Target,
    menu: &mut MenuRuntime,
    modal: &mut Option<ModalState>,
    terminal: &mut Option<RawTerminal>,
    stdout: &mut W,
) -> Result<AttachStreamEnd, CliError>
where
    W: AsyncWrite + Unpin,
{
    let terminating = menu
        .task
        .as_ref()
        .is_some_and(|task| matches!(task.action, MenuTaskAction::Kill | MenuTaskAction::Remove));
    if end != AttachStreamEnd::StreamClosed || !terminating {
        return Ok(end);
    }
    let action = menu.task.as_ref().map(|task| task.action);
    let Ok(result) =
        time::timeout(MENU_TASK_SETTLE_TIMEOUT, wait_for_menu_task(&mut menu.task)).await
    else {
        menu.task = None;
        flush_output_before_restore(stdout).await;
        terminal.take();
        let message = format!(
            "no reply within {}s; check the session state with `pohunek session list`",
            MENU_TASK_SETTLE_TIMEOUT.as_secs()
        );
        return Err(termination_failed(
            action.unwrap_or(MenuTaskAction::Kill),
            &message,
        ));
    };
    if let Some(MenuTaskResult {
        action,
        outcome: Err(message),
        ..
    }) = &result
    {
        menu.task = None;
        flush_output_before_restore(stdout).await;
        terminal.take();
        return Err(termination_failed(*action, message));
    }
    let settled = handle_menu_task_result(
        result,
        target,
        &mut menu.task,
        &mut menu.state,
        modal,
        terminal,
        stdout,
    )
    .await?;
    Ok(settled.unwrap_or(end))
}

/// The daemon closed the stream for a stop or remove that then failed, so the
/// attach cannot continue and the failure must reach the operator.
fn termination_failed(action: MenuTaskAction, message: &str) -> CliError {
    CliError::Io(std::io::Error::other(format!(
        "session {} failed after the attach stream closed: {message}",
        action.as_str()
    )))
}

async fn wait_for_menu_task(task: &mut Option<MenuTask>) -> Option<MenuTaskResult> {
    let Some(task) = task.as_mut() else {
        return std::future::pending().await;
    };
    let outcome = match (&mut task.handle).await {
        Ok(outcome) => outcome,
        Err(err) => Err(format!("menu action task failed: {err}")),
    };
    Some(MenuTaskResult {
        generation: task.generation,
        action: task.action,
        outcome,
    })
}

fn update_shortcut_deadline(decoder: &ShortcutDecoder, deadline: &mut Option<time::Instant>) {
    if decoder.has_pending() {
        *deadline = Some(time::Instant::now() + SHORTCUT_SEQUENCE_TIMEOUT);
    } else {
        *deadline = None;
    }
}

async fn read_stdin_event<R>(
    stdin: &mut R,
    buffer: &mut [u8],
    shortcut_deadline: Option<time::Instant>,
) -> std::io::Result<StdinEvent>
where
    R: AsyncRead + Unpin,
{
    let Some(deadline) = shortcut_deadline else {
        return stdin.read(buffer).await.map(StdinEvent::Input);
    };
    tokio::select! {
        read = stdin.read(buffer) => read.map(StdinEvent::Input),
        () = time::sleep_until(deadline) => Ok(StdinEvent::ShortcutTimeout),
    }
}

impl MenuRuntime {
    fn new(active: bool) -> Self {
        Self {
            state: active.then_some(MenuState::Closed),
            decoder: MenuInputDecoder::new(),
            generation: FIRST_MENU_GENERATION,
            task: None,
        }
    }
}

impl MenuInputDecoder {
    fn new() -> Self {
        Self {
            pending: Vec::new(),
            in_paste: false,
        }
    }

    /// Skips pasted text so it can never act as menu keys. Returns whether the
    /// whole remaining input was consumed (the paste is still open).
    fn skip_paste(&mut self, bytes: &[u8], index: &mut usize) -> bool {
        let rest = &bytes[*index..];
        if let Some(end) = rest
            .windows(MENU_PASTE_END.len())
            .position(|window| window == MENU_PASTE_END)
        {
            *index += end + MENU_PASTE_END.len();
            self.in_paste = false;
            return false;
        }
        // Keep a possible split terminator for the next read.
        let keep = rest.len().min(MENU_PASTE_END.len() - 1);
        self.pending.extend_from_slice(&rest[rest.len() - keep..]);
        *index = bytes.len();
        true
    }

    fn push(&mut self, input: &[u8]) -> Vec<MenuEvent> {
        let mut bytes = Vec::with_capacity(self.pending.len() + input.len());
        bytes.append(&mut self.pending);
        bytes.extend_from_slice(input);

        let mut events = Vec::new();
        let mut index = 0;
        while index < bytes.len() {
            if self.in_paste {
                if self.skip_paste(&bytes, &mut index) {
                    break;
                }
                continue;
            }
            let rest = &bytes[index..];
            if rest.starts_with(MENU_PASTE_START) {
                self.in_paste = true;
                index += MENU_PASTE_START.len();
                continue;
            }
            if rest.len() > 2
                && rest.len() < MENU_PASTE_START.len()
                && MENU_PASTE_START.starts_with(rest)
            {
                self.pending.extend_from_slice(rest);
                break;
            }
            let parsed = parse_menu_key(rest);
            if parsed.pending {
                self.pending.extend_from_slice(&bytes[index..]);
                break;
            }
            index += parsed.consumed;
            if let Some(key) = parsed.key {
                events.push(MenuEvent::Key(key));
            }
        }
        events
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParsedMenuKey {
    consumed: usize,
    pending: bool,
    key: Option<MenuKey>,
}

fn parse_menu_key(input: &[u8]) -> ParsedMenuKey {
    if input[0] != MENU_ESC_BYTE {
        return parse_plain_menu_key(input[0]);
    }
    if input.len() == 1 {
        return ParsedMenuKey {
            consumed: 1,
            pending: false,
            key: Some(MenuKey::Esc),
        };
    }
    if input[1] == MENU_SS3_OPEN {
        return parse_ss3_menu_key(input);
    }
    if input[1] != MENU_CSI_OPEN {
        return ParsedMenuKey {
            consumed: 1,
            pending: false,
            key: Some(MenuKey::Esc),
        };
    }
    parse_csi_menu_key(input)
}

fn parse_ss3_menu_key(input: &[u8]) -> ParsedMenuKey {
    if input.len() < MENU_SS3_REPORT_LEN {
        return ParsedMenuKey {
            consumed: 0,
            pending: true,
            key: None,
        };
    }
    if !(MENU_CSI_FINAL_START..=MENU_CSI_FINAL_END).contains(&input[MENU_CSI_PREFIX_LEN]) {
        // An SS3 final byte uses the CSI final-byte range; anything else is
        // not an SS3 final: the Escape is a lone Escape and the rest is
        // re-parsed, so a following Escape or detach byte is not swallowed.
        return ParsedMenuKey {
            consumed: 1,
            pending: false,
            key: Some(MenuKey::Esc),
        };
    }
    let key = match input[MENU_CSI_PREFIX_LEN] {
        MENU_ARROW_UP => Some(MenuKey::Up),
        MENU_ARROW_DOWN => Some(MenuKey::Down),
        _ => None,
    };
    ParsedMenuKey {
        consumed: MENU_SS3_REPORT_LEN,
        pending: false,
        key,
    }
}

fn parse_csi_menu_key(input: &[u8]) -> ParsedMenuKey {
    // The CSI body runs over ECMA-48 parameter and intermediate bytes only.
    // A byte outside the parameter range before any final byte (CR, DEL, a
    // fresh ESC, ...) aborts the sequence: only `ESC [` is consumed and the
    // rest is re-parsed, so a stray byte can no longer buffer Escape, Enter,
    // Backspace or digits indefinitely.
    let Some(body_end) = input[MENU_CSI_PREFIX_LEN..]
        .iter()
        .position(|byte| !(MENU_CSI_PARAM_START..=MENU_CSI_PARAM_END).contains(byte))
    else {
        return pending_menu_csi(input);
    };
    let body_end = body_end + MENU_CSI_PREFIX_LEN;
    let body = &input[MENU_CSI_PREFIX_LEN..body_end];
    let final_byte = input[body_end];
    let is_final = (MENU_CSI_FINAL_START..=MENU_CSI_FINAL_END).contains(&final_byte);
    if !is_final {
        return ParsedMenuKey {
            consumed: MENU_CSI_PREFIX_LEN,
            pending: false,
            key: None,
        };
    }
    let consumed = body_end + 1;
    match final_byte {
        MENU_ARROW_UP | MENU_ARROW_DOWN => {
            // Kitty event-typed arrows (`ESC [ 1 ; <mods> [ : <event> ] A`) are
            // a press, a repeat, or a release to swallow.
            if arrow_event(body) == MENU_EVENT_RELEASE {
                return ParsedMenuKey {
                    consumed,
                    pending: false,
                    key: None,
                };
            }
            ParsedMenuKey {
                consumed,
                pending: false,
                key: Some(if final_byte == MENU_ARROW_UP {
                    MenuKey::Up
                } else {
                    MenuKey::Down
                }),
            }
        }
        MENU_SGR_EVENT_FINAL | MENU_SGR_RELEASE_FINAL => {
            // A bare `ESC [ M` is a legacy mouse head, never an SGR report.
            if body.is_empty() {
                ParsedMenuKey {
                    consumed: input.len().min(MENU_LEGACY_MOUSE_REPORT_LEN),
                    pending: input.len() < MENU_LEGACY_MOUSE_REPORT_LEN,
                    key: Some(MenuKey::Mouse),
                }
            } else {
                parse_sgr_menu_mouse(input)
            }
        }
        _ => ParsedMenuKey {
            // A complete unrecognized CSI is swallowed whole: focus reports
            // (`ESC [ I/O`), colour-scheme reports and other finals must not
            // leak their parameter bytes into the menu as literal keys.
            consumed,
            pending: false,
            key: None,
        },
    }
}

fn pending_menu_csi(input: &[u8]) -> ParsedMenuKey {
    // An incomplete CSI waits for more bytes only while it can still become
    // a key report. Once it grows past the largest valid report it is
    // abandoned and re-parsed from the first parameter byte.
    if input.len() <= MENU_MAX_PENDING_CSI {
        ParsedMenuKey {
            consumed: 0,
            pending: true,
            key: None,
        }
    } else {
        ParsedMenuKey {
            consumed: MENU_CSI_PREFIX_LEN,
            pending: false,
            key: None,
        }
    }
}

fn parse_plain_menu_key(byte: u8) -> ParsedMenuKey {
    let key = match byte {
        MENU_ENTER_CR | MENU_ENTER_LF => MenuKey::Enter,
        MENU_BACKSPACE_DEL | MENU_BACKSPACE_CTRL_H => MenuKey::Backspace,
        other => MenuKey::Byte(other),
    };
    ParsedMenuKey {
        consumed: 1,
        pending: false,
        key: Some(key),
    }
}

fn parse_sgr_menu_mouse(input: &[u8]) -> ParsedMenuKey {
    let final_index = input
        .iter()
        .position(|byte| matches!(*byte, MENU_SGR_EVENT_FINAL | MENU_SGR_RELEASE_FINAL));
    ParsedMenuKey {
        consumed: final_index.map_or(0, |index| index + 1),
        pending: final_index.is_none(),
        key: Some(MenuKey::Mouse),
    }
}

#[cfg(test)]
fn handle_menu_input_chunk(state: &mut MenuState, input: &[u8]) -> Vec<MenuEffect> {
    let mut decoder = MenuInputDecoder::new();
    handle_menu_input_chunk_with_decoder(state, &mut decoder, input).effects
}

fn handle_menu_input_chunk_with_decoder(
    state: &mut MenuState,
    decoder: &mut MenuInputDecoder,
    input: &[u8],
) -> MenuInputOutcome {
    let mut effects = Vec::new();
    let mut changed = false;
    for event in decoder.push(input) {
        let before = state.clone();
        let (next, mut next_effects) = step(before.clone(), event);
        changed |= next != before;
        let entered_confirmation = next != before && next.is_destructive_confirmation();
        *state = next;
        effects.append(&mut next_effects);
        // A confirmation needs its own deliberate key press; bytes batched in
        // the same read (a paste or key repeat) must not confirm it.
        if entered_confirmation {
            break;
        }
    }
    MenuInputOutcome { effects, changed }
}

async fn sync_menu_view<W>(
    menu_state: &MenuState,
    modal: &mut Option<ModalState>,
    stdout: &mut W,
) -> Result<(), CliError>
where
    W: AsyncWrite + Unpin,
{
    if let Some(modal) = modal.as_mut() {
        modal.compositor.set_overlay(menu_state.to_overlay_frame());
        if *menu_state == MenuState::Closed {
            close_modal(stdout, Some(modal)).await?;
        } else if modal.active {
            paint_modal(stdout, modal).await?;
        } else {
            open_modal(stdout, Some(modal)).await?;
        }
    }
    Ok(())
}

fn next_menu_generation(generation: u64) -> u64 {
    generation.wrapping_add(MENU_GENERATION_STEP)
}

async fn handle_socket_output<W>(
    input: &[u8],
    stdout: &mut W,
    modal: &mut Option<ModalState>,
    menu: &mut MenuRuntime,
) -> Result<Option<AttachStreamEnd>, CliError>
where
    W: AsyncWrite + Unpin,
{
    if input.is_empty() {
        return Ok(Some(AttachStreamEnd::StreamClosed));
    }
    if let Some(modal) = modal.as_mut() {
        modal.compositor.feed(input);
        if modal.active {
            if modal.pending_output.len().saturating_add(input.len()) > MAX_MODAL_BUFFER_BYTES {
                close_modal(stdout, Some(modal)).await?;
                if let Some(state) = menu.state.as_mut() {
                    *state = MenuState::Closed;
                }
                stdout.write_all(input).await?;
            } else {
                modal.pending_output.extend_from_slice(input);
            }
        } else {
            stdout.write_all(input).await?;
        }
    } else {
        stdout.write_all(input).await?;
    }
    Ok(None)
}

fn handle_status_update(snapshot: AttachStatusSnapshot, modal: &mut Option<ModalState>) -> bool {
    if let Some(modal) = modal.as_mut() {
        modal.snapshot = snapshot;
        return modal.active;
    }
    false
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

/// Applies a window-size change to the shadow grid and daemon PTY.
///
/// An open modal is closed first because its background uses the old geometry.
async fn apply_terminal_resize<W>(
    client: &mut Client,
    target: &Target,
    stream_id: &str,
    modal: &mut Option<ModalState>,
    menu: &mut MenuRuntime,
    stdout: &mut W,
) -> Result<(), CliError>
where
    W: AsyncWrite + Unpin,
{
    let Some(dimensions) = current_terminal_dimensions() else {
        return Ok(());
    };
    apply_terminal_dimensions(client, target, stream_id, modal, menu, stdout, dimensions).await
}

/// Applies known dimensions to the shadow grid and daemon PTY.
///
/// An open modal is closed first because its background uses the old geometry.
async fn apply_terminal_dimensions<W>(
    client: &mut Client,
    target: &Target,
    stream_id: &str,
    modal: &mut Option<ModalState>,
    menu: &mut MenuRuntime,
    stdout: &mut W,
    dimensions: TerminalDimensions,
) -> Result<(), CliError>
where
    W: AsyncWrite + Unpin,
{
    let cols = dimensions.cols();
    let rows = dimensions.rows();
    close_modal(stdout, modal.as_mut()).await?;
    if let Some(state) = menu.state.as_mut() {
        *state = MenuState::Closed;
    }
    if let Some(modal) = modal.as_mut() {
        modal.compositor.resize(cols, rows);
    }
    // The resize is attributed to this attach stream, so the daemon applies it
    // only when this client owns the session and refuses it otherwise.
    if let Ok(request) = build_resize_request(target, cols, rows, Some(stream_id)) {
        let _ = client.request(&request).await;
    }
    Ok(())
}

fn current_terminal_dimensions() -> Option<TerminalDimensions> {
    terminal_size(libc::STDOUT_FILENO)
        .and_then(|(cols, rows)| TerminalDimensions::new(cols, rows).ok())
}

fn resize_after_signal_registration(
    initial: Option<TerminalDimensions>,
    current: Option<TerminalDimensions>,
) -> Option<TerminalDimensions> {
    current.filter(|dimensions| Some(*dimensions) != initial)
}

async fn apply_resize_after_signal_registration<W>(
    client: &mut Client,
    target: &Target,
    stream_id: &str,
    ui: (&mut Option<ModalState>, &mut MenuRuntime, &mut W),
    initial_dimensions: Option<TerminalDimensions>,
) -> Result<(), CliError>
where
    W: AsyncWrite + Unpin,
{
    let (modal, menu, stdout) = ui;
    let Some(dimensions) =
        resize_after_signal_registration(initial_dimensions, current_terminal_dimensions())
    else {
        return Ok(());
    };
    apply_terminal_dimensions(client, target, stream_id, modal, menu, stdout, dimensions).await
}

async fn handle_stdin_input<O>(
    input: &[u8],
    mut ctx: StdinInputContext<'_, O>,
) -> Result<Option<AttachStreamEnd>, CliError>
where
    O: AsyncWrite + Unpin,
{
    let menu_mode = match ctx.menu.state.as_ref() {
        None => MenuInputMode::Unavailable,
        Some(MenuState::Closed) => MenuInputMode::Closed,
        Some(_) => MenuInputMode::Open,
    };
    let decoded = ctx.shortcuts.push(input, menu_mode);
    update_shortcut_deadline(ctx.shortcuts, ctx.shortcut_deadline);

    if let Some(shortcut) = decoded.shortcut {
        // Process only the prefix before the first local shortcut. Its suffix
        // is intentionally discarded to preserve the historical behavior.
        if let Some(end) = route_stdin_input(&decoded.bytes, ctx.reborrow()).await? {
            return Ok(Some(end));
        }
        if ctx.stream_input.detaching {
            // A detach chosen in the menu ends the attach before the shortcut.
            return Ok(None);
        }
        match shortcut {
            Shortcut::Detach => {
                // The attach loop writes what the stream takes of the input
                // typed before the shortcut, drops the rest and sends the
                // detach request.
                ctx.stream_input.detaching = true;
                return Ok(None);
            }
            Shortcut::Menu => {
                ctx.menu.generation = next_menu_generation(ctx.menu.generation);
                ctx.menu.decoder = MenuInputDecoder::new();
                ctx.shortcuts.clear_pending_releases();
                if let Some(state) = ctx.menu.state.as_mut() {
                    *state = MenuState::open_root();
                    sync_menu_view(state, ctx.modal, ctx.stdout).await?;
                }
                return Ok(None);
            }
        }
    }

    route_stdin_input(&decoded.bytes, ctx).await
}

async fn route_stdin_input<O>(
    input: &[u8],
    ctx: StdinInputContext<'_, O>,
) -> Result<Option<AttachStreamEnd>, CliError>
where
    O: AsyncWrite + Unpin,
{
    if input.is_empty() {
        return Ok(None);
    }

    if let Some(state) = ctx
        .menu
        .state
        .as_mut()
        .filter(|state| **state != MenuState::Closed)
    {
        let outcome = handle_menu_input_chunk_with_decoder(state, &mut ctx.menu.decoder, input);
        if outcome.changed {
            sync_menu_view(state, ctx.modal, ctx.stdout).await?;
        }
        if outcome
            .effects
            .iter()
            .any(|effect| matches!(effect, MenuEffect::RunDetach))
        {
            // The loop detaches the way the shortcut does, dropping the input
            // the stream did not take and reporting how much.
            ctx.stream_input.detaching = true;
            return Ok(None);
        }
        handle_menu_effects(
            outcome.effects,
            MenuEffectContext {
                menu_task: &mut ctx.menu.task,
                generation: ctx.menu.generation,
                control: ctx.control,
                modal: ctx.modal.as_ref(),
            },
        );
        return Ok(None);
    }

    ctx.stream_input.bytes.extend_from_slice(input);
    Ok(None)
}

async fn handle_stdin_read<O>(
    bytes_read: usize,
    buffer: &mut [u8],
    mut ctx: StdinInputContext<'_, O>,
) -> Result<Option<AttachStreamEnd>, CliError>
where
    O: AsyncWrite + Unpin,
{
    if bytes_read == 0 {
        *ctx.shortcut_deadline = None;
        let pending = ctx.shortcuts.flush();
        if let Some(end) = route_stdin_input(&pending, ctx.reborrow()).await? {
            return Ok(Some(end));
        }
        ctx.stream_input.closing = true;
        return Ok(None);
    }
    handle_stdin_input(&buffer[..bytes_read], ctx).await
}

async fn flush_shortcut_input<O>(
    ctx: StdinInputContext<'_, O>,
) -> Result<Option<AttachStreamEnd>, CliError>
where
    O: AsyncWrite + Unpin,
{
    *ctx.shortcut_deadline = None;
    let pending = ctx.shortcuts.flush();
    route_stdin_input(&pending, ctx).await
}

async fn handle_stdin_event<O>(
    event: StdinEvent,
    buffer: &mut [u8],
    ctx: StdinInputContext<'_, O>,
) -> Result<Option<AttachStreamEnd>, CliError>
where
    O: AsyncWrite + Unpin,
{
    match event {
        StdinEvent::Input(bytes_read) => handle_stdin_read(bytes_read, buffer, ctx).await,
        StdinEvent::ShortcutTimeout => flush_shortcut_input(ctx).await,
    }
}

/// The attach byte stream and the terminal input and output it is bridged to.
#[derive(Debug)]
struct AttachIo<S, I, O> {
    stream: S,
    stdin: I,
    stdout: O,
    /// Where the stream goes, which decides whether a transport error is a
    /// liveness loss or an ordinary failure (#2539).
    transport: AttachStreamTransport,
}

/// Where the raw attach stream reaches the daemon (#2539).
///
/// Only the overlay TCP path can stop forwarding without a FIN, and only there
/// is a transport failure a reason to reattach: the local Unix socket fails
/// when the daemon fails, and the attach keeps reporting that as the fatal
/// error it always was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttachStreamTransport {
    /// The local Unix socket of a same-host daemon.
    Local,
    /// The overlay TCP path to a remote daemon.
    Remote,
    /// The SSH channel to a remote daemon: `ssh <host> pohunek bridge`.
    Ssh,
}

impl AttachStreamTransport {
    /// Whether a transport error of the stream means the path died rather than
    /// the daemon refusing the stream.
    fn reconnects_on_loss(self) -> bool {
        matches!(self, Self::Remote | Self::Ssh)
    }
}

/// Bidirectionally bridge the terminal and the attach byte stream until detach
/// or EOF, over any transport.
///
/// Uses [`tokio::io::split`] (generic) rather than a transport-specific
/// `into_split`, so the loop is identical for the local socket and a remote TCP
/// connection.
#[expect(
    clippy::too_many_lines,
    reason = "the attach select loop keeps stream input, output, stdin, resize, status and menu ordering in one place"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "the attach loop threads the stream, control context, menu state and resume memory through one loop"
)]
async fn forward_attached_stream<S, I, O>(
    io: AttachIo<S, I, O>,
    mut client: Client,
    stream_id: String,
    control: AttachControlContext,
    mut modal: Option<ModalState>,
    mut status_updates: Option<StatusUpdates>,
    program_status: &mut ProgramStatus,
    initial_dimensions: Option<TerminalDimensions>,
    framed_resume: &mut FramedResume,
    shadow_compositor: &mut Option<Compositor>,
    framed: bool,
    kept_terminal: bool,
    cleanup_owed: &mut bool,
    first_output_at: &mut Option<Instant>,
) -> Result<AttachStreamEnd, CliError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    I: AsyncRead + Unpin,
    O: AsyncWrite + Unpin,
{
    let (mut terminal, mut terminal_output, mut winch) =
        prepare_attach_terminal(&mut status_updates).await?;
    let (mut socket_read, mut socket_write) = tokio::io::split(io.stream);
    let (mut stdin, mut stdout) = (io.stdin, BufferedOutput::new(io.stdout));
    // Report the attach itself to a terminal that implements OSC 7577, before
    // the first session byte, so the sequence cannot tear against the stream.
    // A terminal without the protocol never set the token, so this sends
    // nothing there.
    if let Some(report) = resume_report::attach_report(&control.target) {
        let _ = stdout.write_all(&report).await;
        let _ = stdout.drain().await;
    }
    let (mut stdin_buf, mut socket_buf) = ([0_u8; IO_BUFFER_BYTES], [0_u8; IO_BUFFER_BYTES]);
    let mut menu = MenuRuntime::new(modal.is_some());
    let mut shortcuts = ShortcutDecoder::new();
    let mut shortcut_deadline = None;

    apply_resize_after_signal_registration(
        &mut client,
        &control.target,
        &stream_id,
        (&mut modal, &mut menu, &mut stdout),
        initial_dimensions,
    )
    .await?;

    let mut stream_input = PendingStreamInput::default();
    let mut framed_decoder = framed.then(FramedDecoder::new);
    // The kept terminal's modes are reset once per repaint: a repaint arrives
    // as several frames over several reads, and a reset between them would
    // switch off the modes its first frames just set. A complete repaint or a
    // `Gap` arms the reset for the next repaint of the stream.
    let mut repaint_reset = false;
    // A raw stream carries no repaint, so a terminal the previous stream kept
    // still has that stream's modes set. Reset them before the first raw byte
    // so the shell never inherits them. (#2536 R20)
    if kept_terminal && !framed {
        restore_terminal_output_modes(&mut stdout).await?;
    }
    let outcome: Result<AttachStreamEnd, CliError> = async {
        loop {
            if stream_input.detaching {
                // The detach does not wait for a program that does not read:
                // the stream takes what it can at once and the rest is dropped.
                let delivery = write_available(&mut socket_write, &mut stream_input.bytes).await;
                let dropped = std::mem::take(&mut stream_input.bytes).len();
                // The user ended the attach on purpose, so the resume record
                // goes too; the flush below carries it to the terminal while
                // the terminal is still in raw mode.
                if let Some(report) = resume_report::detach_report() {
                    let _ = stdout.write_all(&report).await;
                }
                // A purposeful detach clears the program-status records, the
                // child records included, so the panel stops showing an agent
                // this terminal stopped showing.
                let report = program_status.detach_report();
                if !report.is_empty() {
                    let _ = stdout.write_all(&report).await;
                }
                flush_output_before_restore(&mut stdout).await;
                // A stream that could not take all the input ends detached
                // unless the daemon reports a stream failure.
                let end = if delivery.is_err() || dropped > 0 {
                    detach_ended_stream(&mut client, &stream_id, &mut terminal).await
                } else {
                    Ok(detach_stream(&mut client, &stream_id, &mut terminal).await)
                };
                if dropped > 0 {
                    eprintln!(
                        "[pohunek] detached; {dropped} bytes of typed input were dropped unsent; \
                         input the daemon had not yet passed to the program may be dropped as well"
                    );
                }
                return end;
            }
            if stream_input.closing && stream_input.bytes.is_empty() && !stream_input.shut_down {
                // The write half closes and the connection stays open: the
                // daemon delivers the input still buffered, then closes the
                // stream, and the output is shown until it does.
                socket_write.shutdown().await?;
                stream_input.shut_down = true;
            }
            tokio::select! {
                written = socket_write.write(&stream_input.bytes), if !stream_input.bytes.is_empty() => {
                    let taken = match written {
                        Ok(written) => Ok(written),
                        Err(error) => match attach_transport_loss(&error, io.transport) {
                            Some(loss) => return Ok(AttachStreamEnd::LivenessLost(loss)),
                            None => Err(CliError::Io(error)),
                        },
                    }
                    .and_then(|written| stream_input.take_written(written));
                    taken?;
                }
                drained = stdout.drain(), if stdout.queued() > 0 => {
                    drained?;
                }
                read = socket_read.read(&mut socket_buf), if stdout.queued() < OUTPUT_QUEUE_BYTES => {
                    let read = match read {
                        Ok(read) => read,
                        Err(error) => match attach_transport_loss(&error, io.transport) {
                            Some(loss) => return Ok(AttachStreamEnd::LivenessLost(loss)),
                            None => return Err(CliError::Io(error)),
                        },
                    };
                    if read > 0 && first_output_at.is_none() {
                        *first_output_at = Some(Instant::now());
                    }
                    if read == 0 && stream_input.shut_down {
                        // The raw stream cannot carry a typed failure, so the
                        // daemon's detach reply reports one.
                        if let Ok(detach) = send_detach(&mut client, &stream_id).await {
                            if let Some(error) = stream_error_from_detach(detach) {
                                return Err(error);
                            }
                        }
                        return Ok(AttachStreamEnd::InputClosed);
                    }
                    let input = &socket_buf[..read];
                    let args = (&control.target, &mut terminal);
                    if framed_decoder.is_some() {
                        let events = feed_framed_events(input, &mut framed_decoder, framed_resume)?;
                        // A repaint on a kept terminal means the daemon seeded
                        // from a snapshot. The seed never switches mouse, focus
                        // or the alternate screen off, so reset the modes of the previous stream before the
                        // repaint (see `repaint_reset`).
                        for event in events {
                            match event {
                                FramedEvent::Runtime(_) => {}
                                FramedEvent::Gap => repaint_reset = false,
                                FramedEvent::Exit => {
                                    // The runtime ended. The daemon closes the
                                    // stream after this frame, so settle it like
                                    // any close: a menu Remove or Kill that was
                                    // running reports its result here.
                                    if let Some(end) = handle_socket_read(
                                        &[],
                                        &mut stdout,
                                        &mut modal,
                                        &mut menu,
                                        args,
                                    )
                                    .await?
                                    {
                                        let end = settle_stream_close(
                                            end,
                                            &control.target,
                                            &mut menu,
                                            &mut modal,
                                            &mut terminal,
                                            &mut stdout,
                                        )
                                        .await?;
                                        return Ok(end);
                                    }
                                    return Ok(AttachStreamEnd::StreamClosed);
                                }
                                FramedEvent::Bytes { payload, next } => {
                                    if let Some(next) = next {
                                        framed_resume.last_offset = Some(next);
                                    }
                                    if let Some(end) = handle_socket_output(
                                        &payload,
                                        &mut stdout,
                                        &mut modal,
                                        &mut menu,
                                    )
                                    .await?
                                    {
                                        let end = settle_stream_close(
                                            end,
                                            &control.target,
                                            &mut menu,
                                            &mut modal,
                                            &mut terminal,
                                            &mut stdout,
                                        )
                                        .await?;
                                        return Ok(end);
                                    }
                                    write_ready_program_status(
                                        program_status,
                                        &payload,
                                        &mut stdout,
                                    )
                                    .await?;
                                }
                                FramedEvent::Repaint {
                                    payload,
                                    dimensions,
                                    watermark,
                                    complete,
                                } => {
                                    if complete {
                                        framed_resume.last_offset = Some(watermark);
                                    } else {
                                        // Cut inside the repaint: no resume point.
                                        framed_resume.last_offset = None;
                                    }
                                    if kept_terminal && !repaint_reset {
                                        restore_terminal_output_modes(&mut stdout).await?;
                                    }
                                    // Stay disarmed until the repaint is
                                    // complete; the next repaint (after a
                                    // `Gap`) resets again.
                                    repaint_reset = !complete;
                                    if let Some(modal) = modal.as_mut() {
                                        // A repaint redraws the screen from
                                        // scratch, so the shadow grid restarts
                                        // with it (a carried grid from a resumed
                                        // reconnect would otherwise be stale).
                                        let (cols, rows) = dimensions;
                                        modal.compositor = Compositor::new(cols, rows);
                                        modal.pending_output.clear();
                                    }
                                    if let Some(end) = handle_socket_output(
                                        &payload,
                                        &mut stdout,
                                        &mut modal,
                                        &mut menu,
                                    )
                                    .await?
                                    {
                                        let end = settle_stream_close(
                                            end,
                                            &control.target,
                                            &mut menu,
                                            &mut modal,
                                            &mut terminal,
                                            &mut stdout,
                                        )
                                        .await?;
                                        return Ok(end);
                                    }
                                    write_ready_program_status(
                                        program_status,
                                        &payload,
                                        &mut stdout,
                                    )
                                    .await?;
                                }
                            }
                        }
                        if read > 0 {
                            continue;
                        }
                        // A framed EOF settles like a raw close.
                        if let Some(end) =
                            handle_socket_read(&[], &mut stdout, &mut modal, &mut menu, args).await?
                        {
                            return Ok(end);
                        }
                        continue;
                    }
                    if let Some(end) =
                        handle_socket_read(input, &mut stdout, &mut modal, &mut menu, args).await?
                    {
                        return Ok(end);
                    }
                    write_ready_program_status(program_status, input, &mut stdout).await?;
                }
                event = read_stdin_event(
                    &mut stdin,
                    &mut stdin_buf,
                    shortcut_deadline,
                ), if stream_input.accepts_stdin() && menu_may_paint(modal.as_ref(), &stdout) => {
                    let ctx = StdinInputContext {
                        stream_input: &mut stream_input,
                        stdout: &mut stdout,
                        client: &mut client,
                        stream_id: &stream_id,
                        terminal: &mut terminal,
                        modal: &mut modal,
                        menu: &mut menu,
                        shortcuts: &mut shortcuts,
                        shortcut_deadline: &mut shortcut_deadline,
                        control: &control,
                    };
                    let end = handle_stdin_event(event?, &mut stdin_buf, ctx).await?;
                    if let Some(end) = end {
                        return Ok(end);
                    }
                }
                resized = winch.recv() => {
                    if resized.is_none() {
                        continue;
                    }
                    apply_terminal_resize(
                        &mut client,
                        &control.target,
                        &stream_id,
                        &mut modal,
                        &mut menu,
                        &mut stdout,
                    ).await?;
                }
                update = recv_status_update(&mut status_updates), if status_updates.is_some() && menu_may_paint(modal.as_ref(), &stdout) => {
                    if let Some(update) = update {
                        // Program-status records follow the same update, in
                        // client output order, never into the attach stream;
                        // while the session output sits inside a sequence
                        // they wait for it to close.
                        let report = program_status.observe(&update);
                        if !report.is_empty() {
                            stdout.write_all(&report).await?;
                        }
                        if handle_status_update(update, &mut modal) {
                            paint_modal(
                                &mut stdout,
                                modal.as_mut().expect("active modal state exists"),
                            ).await?;
                        }
                    } else {
                        shutdown_status_updates(&mut status_updates).await;
                    }
                }
                task = wait_for_menu_task(&mut menu.task), if menu.task.is_some() => {
                    if let Some(end) = handle_menu_task_result(
                        task,
                        &control.target,
                        &mut menu.task,
                        &mut menu.state,
                        &mut modal,
                        &mut terminal,
                        &mut stdout,
                    ).await? {
                        return Ok(end);
                    }
                }
            }
        }
    }
    .await;

    // A session the attach definitively lost turns its program-status record
    // to `error` before the terminal leaves raw mode, so the panel does not
    // keep claiming the agent is working (#2625). A plain close may reconnect,
    // a detach already emitted its `clear`, and an input close leaves the
    // records to the terminal (it drops `working`/`blocked` when the client
    // process ends).
    let end_report = match &outcome {
        Ok(AttachStreamEnd::SessionStopped | AttachStreamEnd::SessionRemoved { .. }) => {
            program_status.lost_report()
        }
        Ok(_) => Vec::new(),
        Err(error) if reconnectable_attach_error(error) => Vec::new(),
        Err(_) => program_status.lost_report(),
    };
    if !end_report.is_empty() {
        let _ = stdout.write_all(&end_report).await;
    }

    // A framed stream that ends with a close or a lost transport reconnects
    // with its resume point: the terminal (screen and modes) is kept across the
    // resumed reconnect, so the mode cleanup is never written before a resume.
    // A stream ending any other way, or without a resume point, restores as
    // today.
    let keep_terminal = keeps_terminal_across_reconnect(
        framed,
        matches!(
            &outcome,
            Ok(AttachStreamEnd::StreamClosed | AttachStreamEnd::LivenessLost(_))
        ),
        framed_resume.resume_point().is_some(),
    );
    *cleanup_owed = keep_terminal;
    // Best-effort restore; do not mask the loop's real outcome with a teardown
    // write error.
    let teardown = async {
        let _ = close_modal(&mut stdout, modal.as_mut()).await;
        if keep_terminal {
            terminal_output.give_up();
        } else {
            let _ = terminal_output.restore(&mut stdout).await;
        }
        let _ = stdout.flush().await;
        // Carry the shadow grid to the next attach of the reconnect loop.
        if let Some(modal) = modal.take() {
            *shadow_compositor = Some(modal.compositor);
        }
    };
    if time::timeout(OUTPUT_FLUSH_BEFORE_RESTORE_TIMEOUT, teardown)
        .await
        .is_err()
    {
        // The terminal takes no output: skip the mode cleanup instead of
        // repeating it as a blocking write when the guard drops.
        terminal_output.give_up();
    }
    shutdown_status_updates(&mut status_updates).await;
    finish_attach_outcome(&mut client, &stream_id, outcome).await
}

async fn finish_attach_outcome(
    client: &mut Client,
    stream_id: &str,
    outcome: Result<AttachStreamEnd, CliError>,
) -> Result<AttachStreamEnd, CliError> {
    if !matches!(outcome, Ok(AttachStreamEnd::StreamClosed)) {
        return outcome;
    }
    // The raw stream cannot carry a typed terminal failure. Ask the daemon once
    // through the still-open control connection. A daemon replacement may have
    // closed that connection too, so only a typed result overrides reconnect.
    if let Ok(detach) = send_detach(client, stream_id).await {
        if let Some(error) = stream_error_from_detach(detach) {
            return Err(error);
        }
    }
    outcome
}

fn stream_error_from_detach(detach: SessionDetachResult) -> Option<CliError> {
    detach.error.map(CliError::Protocol)
}

/// Whether an attach error may be followed by an automatic reconnect, so the
/// program-status record must not claim the session is lost yet: the reconnect
/// that follows either resumes the session or emits the `error` record itself
/// (#2625).
fn reconnectable_attach_error(error: &CliError) -> bool {
    matches!(
        reconnect_decision_from_error(error),
        AttachReconnectDecision::Retry | AttachReconnectDecision::Reattach
    )
}

/// What the raw attach stream's I/O error says about the transport, if it says
/// anything at all (#2539).
///
/// The kernel reports a peer that stopped answering — an exhausted keepalive, a
/// reset, a vanished path — as one of these kinds on the stream's read or
/// write. The check is applied at those two sites only, and only for the
/// overlay TCP path: the same [`CliError::Io`] variant also carries framing and
/// stdout failures, which must stay fatal, and a local Unix socket that resets
/// reports the failure of the daemon it talks to rather than a lost path.
fn attach_transport_loss(
    error: &std::io::Error,
    transport: AttachStreamTransport,
) -> Option<AttachTransportLoss> {
    if !transport.reconnects_on_loss() {
        return None;
    }
    match error.kind() {
        std::io::ErrorKind::TimedOut => Some(AttachTransportLoss::Silent),
        std::io::ErrorKind::ConnectionReset
        | std::io::ErrorKind::ConnectionAborted
        | std::io::ErrorKind::NotConnected
        | std::io::ErrorKind::BrokenPipe
        | std::io::ErrorKind::HostUnreachable
        | std::io::ErrorKind::NetworkUnreachable => Some(AttachTransportLoss::Reset),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttachReconnectDecision {
    Reattach,
    Retry,
    Finish,
    Fail,
}

async fn wait_for_attach_reconnect(
    host: &PinnedHost,
    paths: &Paths,
    target: &Target,
    config: &AttachReconnectConfig,
    deadline: time::Instant,
    attempt: usize,
    call: AttachReconnectCall,
) -> Result<bool, CliError> {
    let now = time::Instant::now();
    if now >= deadline {
        return Ok(false);
    }
    let delay = reconnect_attempt_delay(config.interval, attempt, deadline - now);
    // A resumed reconnect keeps the terminal untouched between the streams,
    // so no retry line is written to the tty either.
    if !call.resuming {
        eprintln!(
            "[pohunek] attach stream {}; retrying session {} in {:.1}s \
             (attempt {} of {}, {:.1}s window remaining)",
            call.outage.phrase(),
            target.session_id,
            delay.as_secs_f64(),
            attempt,
            config.max_attempts,
            (deadline - now).as_secs_f64()
        );
    }
    time::sleep(delay).await;

    loop {
        match probe_attach_reconnect(host, paths, target).await {
            Ok(AttachReconnectDecision::Reattach) => return Ok(true),
            Ok(AttachReconnectDecision::Finish | AttachReconnectDecision::Fail) => {
                return Ok(false);
            }
            Ok(AttachReconnectDecision::Retry) => {}
            Err(err) => match reconnect_decision_from_error(&err) {
                AttachReconnectDecision::Retry => {}
                AttachReconnectDecision::Finish => {
                    if is_session_ended_refusal(&err) {
                        print_session_removed_ended(target);
                    }
                    return Ok(false);
                }
                AttachReconnectDecision::Reattach => return Ok(true),
                AttachReconnectDecision::Fail => return Err(err),
            },
        }

        let now = time::Instant::now();
        if now >= deadline {
            eprintln!(
                "[pohunek] attach reconnect window expired for session {}",
                target.session_id
            );
            return Ok(false);
        }
        time::sleep(std::cmp::min(config.interval, deadline - now)).await;
    }
}

fn reconnect_attempt_delay(interval: Duration, attempt: usize, remaining: Duration) -> Duration {
    let factor = u32::try_from(attempt).unwrap_or(u32::MAX);
    std::cmp::min(interval.saturating_mul(factor), remaining)
}

async fn probe_attach_reconnect(
    host: &PinnedHost,
    paths: &Paths,
    target: &Target,
) -> Result<AttachReconnectDecision, CliError> {
    let mut client = Client::connect_pinned(host, paths).await?;
    let request = build_inspect_request(target)?;
    let result = client.request(&request).await?;
    let session: SessionInfo = protocol::tolerant::from_value(result)?;
    Ok(reconnect_decision_from_state(session.state))
}

fn reconnect_decision_from_state(state: SessionState) -> AttachReconnectDecision {
    match state {
        SessionState::Running => AttachReconnectDecision::Reattach,
        SessionState::Starting => AttachReconnectDecision::Retry,
        SessionState::Stopped | SessionState::Done | SessionState::Failed => {
            AttachReconnectDecision::Finish
        }
    }
}

/// The daemon's typed error behind an attach failure, local
/// (`CliError::Protocol`) or relayed by a remote host
/// (`CliError::Client(RemoteProtocol)`). Returns `None` for transport
/// errors, which carry no daemon code.
fn protocol_error_from_attach_failure(err: &CliError) -> Option<&protocol::ProtocolError> {
    match err {
        CliError::Protocol(source) => Some(source),
        CliError::Client(pohunek_client::ClientError::RemoteProtocol { source, .. }) => {
            Some(source)
        }
        _ => None,
    }
}

/// A `session.attach` refusal that proves the session ended after the probe
/// saw it running: the daemon refuses exactly the re-attach of a session
/// that is gone (`session_not_found`, from the entry lookup) or terminal
/// (`session_not_running`, from the running-state check). The call site only
/// consults this after a `Reattach` probe decision, when the stop or exit
/// may have committed between the probe and the re-attach.
fn is_session_ended_refusal(err: &CliError) -> bool {
    matches!(
        protocol_error_from_attach_failure(err).map(|source| source.code.as_str()),
        Some("session_not_found" | "session_not_running")
    )
}

/// One authoritative post-refusal inspect on the registry that refused the
/// re-attach. Returns true when attach must end with exit 0: the session is
/// gone or terminal, so it will never produce output again.
async fn confirm_session_ended(
    host: &PinnedHost,
    paths: &Paths,
    target: &Target,
) -> Result<bool, CliError> {
    let mut client = match Client::connect_pinned(host, paths).await {
        Ok(client) => client,
        Err(error)
            if matches!(
                reconnect_decision_from_error(&error),
                AttachReconnectDecision::Retry
            ) =>
        {
            // The daemon went away before the confirm connected: retry
            // through the `StreamClosed` path in `run_attach`, where
            // `reconnect.next` and `wait_for_attach_reconnect` apply the
            // attempt limit, interval, and window.
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    let request = build_inspect_request(target)?;
    match client.request(&request).await {
        Ok(result) => {
            let session: SessionInfo = protocol::tolerant::from_value(result)?;
            match session.state {
                SessionState::Stopped => {
                    eprintln!(
                        "[pohunek] session {} stopped; attach ended",
                        target.session_id,
                    );
                    Ok(true)
                }
                SessionState::Done => {
                    eprintln!("[pohunek] session {} done; attach ended", target.session_id);
                    Ok(true)
                }
                SessionState::Failed => {
                    eprintln!(
                        "[pohunek] session {} failed; attach ended",
                        target.session_id,
                    );
                    Ok(true)
                }
                SessionState::Running | SessionState::Starting => Ok(false),
            }
        }
        Err(error) => {
            if is_session_ended_refusal(&error) {
                print_session_removed_ended(target);
                Ok(true)
            } else if matches!(
                reconnect_decision_from_error(&error),
                AttachReconnectDecision::Retry
            ) {
                // The daemon went away mid-confirm: fall through to the
                // `StreamClosed` path in `run_attach`, where
                // `reconnect.next` and `wait_for_attach_reconnect` apply
                // the attempt limit, interval, and window.
                Ok(false)
            } else {
                Err(error)
            }
        }
    }
}

/// One line for every attach path that ends because the session is gone:
/// the R3 confirm and the R2 reconnect probe share it.
fn print_session_removed_ended(target: &Target) {
    eprintln!(
        "[pohunek] session {} removed; attach ended",
        target.session_id,
    );
}

fn reconnect_decision_from_error(err: &CliError) -> AttachReconnectDecision {
    match err {
        CliError::DaemonUnreachable { .. } => AttachReconnectDecision::Retry,
        _ => match protocol_error_from_attach_failure(err).map(|source| source.code.as_str()) {
            Some("session_not_running") => AttachReconnectDecision::Retry,
            Some("session_not_found") => {
                // The daemon serves requests only after it has loaded and
                // reconciled its durable sessions, so a restarted daemon
                // cannot answer `session_not_found` for a session that still
                // exists. The session is gone for good: end the attach at once
                // instead of retrying until the window expires.
                AttachReconnectDecision::Finish
            }
            Some("daemon_shutting_down") => {
                // The daemon is restarting or going away: keep retrying until
                // the window expires instead of failing at once.
                AttachReconnectDecision::Retry
            }
            None => match err {
                CliError::Client(source)
                    if matches!(
                        source.to_protocol_error().code.as_str(),
                        "daemon_unreachable"
                            | "host_unreachable"
                            | "remote_daemon_unavailable"
                            | "framing"
                    ) =>
                {
                    AttachReconnectDecision::Retry
                }
                _ => AttachReconnectDecision::Fail,
            },
            Some(_) => AttachReconnectDecision::Fail,
        },
    }
}

fn handle_menu_effects(effects: Vec<MenuEffect>, ctx: MenuEffectContext<'_>) {
    let MenuEffectContext {
        menu_task,
        generation,
        control,
        modal,
    } = ctx;
    for effect in effects {
        match effect {
            MenuEffect::RunKill => {
                if menu_task.is_none() {
                    *menu_task = Some(spawn_menu_task(
                        generation,
                        MenuTaskAction::Kill,
                        control,
                        MenuTaskArgs::Kill,
                    ));
                }
            }
            MenuEffect::RunRemove => {
                if menu_task.is_none() {
                    *menu_task = Some(spawn_menu_task(
                        generation,
                        MenuTaskAction::Remove,
                        control,
                        MenuTaskArgs::Remove,
                    ));
                }
            }
            MenuEffect::RunNewSession => {
                if let (None, Some(modal)) = (menu_task.as_ref(), modal) {
                    let (rows, cols) = modal.compositor.grid_size();
                    *menu_task = Some(spawn_menu_task(
                        generation,
                        MenuTaskAction::NewSession,
                        control,
                        MenuTaskArgs::NewSession { cols, rows },
                    ));
                }
            }
            MenuEffect::RunRename(name) => {
                if menu_task.is_none() {
                    *menu_task = Some(spawn_menu_task(
                        generation,
                        MenuTaskAction::Rename,
                        control,
                        MenuTaskArgs::Rename { name },
                    ));
                }
            }
            // The caller turns a detach into a request of the attach loop.
            MenuEffect::RunDetach | MenuEffect::Close => {}
        }
    }
}

async fn handle_menu_task_result<W>(
    result: Option<MenuTaskResult>,
    target: &Target,
    menu_task: &mut Option<MenuTask>,
    menu_state: &mut Option<MenuState>,
    modal: &mut Option<ModalState>,
    terminal: &mut Option<RawTerminal>,
    stdout: &mut W,
) -> Result<Option<AttachStreamEnd>, CliError>
where
    W: AsyncWrite + Unpin,
{
    let Some(result) = result else {
        return Ok(None);
    };
    *menu_task = None;
    if let Ok(outcome) = &result.outcome {
        match (result.action, outcome) {
            (MenuTaskAction::Kill, _) => {
                flush_output_before_restore(stdout).await;
                terminal.take();
                return Ok(Some(AttachStreamEnd::SessionStopped));
            }
            (
                MenuTaskAction::Remove,
                MenuOutcome::Removed {
                    worktrees_failed, ..
                },
            ) => {
                flush_output_before_restore(stdout).await;
                terminal.take();
                return Ok(Some(AttachStreamEnd::SessionRemoved {
                    worktrees_failed: *worktrees_failed,
                }));
            }
            _ => {}
        }
    }

    let Some(state) = menu_state.as_mut() else {
        log_abandoned_menu_task_result(target, &result);
        return Ok(None);
    };
    if *state == MenuState::Closed {
        // A failed stop or remove must stay visible even when its dialog was
        // dismissed; a log line alone leaves the operator believing it worked.
        if !(result.outcome.is_err()
            && matches!(result.action, MenuTaskAction::Kill | MenuTaskAction::Remove))
        {
            log_abandoned_menu_task_result(target, &result);
            return Ok(None);
        }
        *state = MenuState::Busy {
            label: "Session termination".to_owned(),
        };
    }

    let event = menu_event_from_task_outcome(result.outcome);
    let before = state.clone();
    let (next, effects) = step(before.clone(), event);
    *state = next;
    if *state != before {
        sync_menu_view(state, modal, stdout).await?;
    }
    debug_assert!(
        effects.is_empty(),
        "RPC completion events must not request new menu effects"
    );
    Ok(None)
}

fn menu_event_from_task_outcome(outcome: Result<MenuOutcome, String>) -> MenuEvent {
    match outcome {
        Ok(outcome) => MenuEvent::RpcDone(outcome),
        Err(message) => MenuEvent::RpcFailed(message),
    }
}

fn log_abandoned_menu_task_result(target: &Target, result: &MenuTaskResult) {
    match &result.outcome {
        Err(message) => {
            tracing::warn!(
                session_id = %target.session_id,
                action = result.action.as_str(),
                generation = result.generation,
                error = %message,
                "abandoned attach menu task failed"
            );
        }
        Ok(MenuOutcome::NewSession { id }) => {
            tracing::info!(
                session_id = %target.session_id,
                action = result.action.as_str(),
                generation = result.generation,
                created_session_id = %id,
                "abandoned attach menu task created a session"
            );
        }
        Ok(MenuOutcome::Renamed { name }) => {
            tracing::info!(
                session_id = %target.session_id,
                action = result.action.as_str(),
                generation = result.generation,
                name = name.as_deref().unwrap_or_default(),
                name_cleared = name.is_none(),
                "abandoned attach menu task renamed the session"
            );
        }
        Ok(MenuOutcome::Killed) => {}
        Ok(MenuOutcome::Removed {
            worktrees_removed,
            worktrees_failed,
        }) => {
            tracing::info!(
                session_id = %target.session_id,
                action = result.action.as_str(),
                generation = result.generation,
                worktrees_removed,
                worktrees_failed,
                "abandoned attach menu task removed the session"
            );
        }
    }
}

/// Restores the terminal and asks the daemon to detach the stream.
///
/// The attach ends as detached even when the request fails: the user asked to
/// leave, and the daemon releases the stream when its connection closes.
async fn detach_stream(
    client: &mut Client,
    stream_id: &str,
    terminal: &mut Option<RawTerminal>,
) -> AttachStreamEnd {
    terminal.take();
    let _ = send_detach(client, stream_id).await;
    AttachStreamEnd::Detached
}

/// [`detach_stream`] for a stream that could not take all the input typed ahead
/// of the detach shortcut.
///
/// The raw stream cannot carry a typed terminal failure, so the daemon's
/// detach reply reports it, as [`finish_attach_outcome`] does for a closed
/// stream.
async fn detach_ended_stream(
    client: &mut Client,
    stream_id: &str,
    terminal: &mut Option<RawTerminal>,
) -> Result<AttachStreamEnd, CliError> {
    terminal.take();
    if let Ok(detach) = send_detach(client, stream_id).await {
        if let Some(error) = stream_error_from_detach(detach) {
            return Err(error);
        }
    }
    Ok(AttachStreamEnd::Detached)
}

async fn send_detach(
    client: &mut Client,
    stream_id: &str,
) -> Result<SessionDetachResult, CliError> {
    let request = build_detach_request(stream_id)?;
    let value = client.request(&request).await?;
    Ok(protocol::tolerant::from_value(value)?)
}

async fn send_menu_new_session(
    client: &mut Client,
    target: &Target,
    cols: u16,
    rows: u16,
) -> Result<SessionNewResult, CliError> {
    let inspect = build_inspect_request(target)?;
    let value = client.request(&inspect).await?;
    let source: SessionInfo = protocol::tolerant::from_value(value)?;
    let request = build_menu_new_session_request(target, &source, cols, rows)?;
    let value = client.request(&request).await?;
    Ok(protocol::tolerant::from_value(value)?)
}

async fn send_menu_rename(
    client: &mut Client,
    target: &Target,
    name: String,
) -> Result<SessionRenameResult, CliError> {
    let request = build_menu_rename_request(target, &name)?;
    let value = client.request(&request).await?;
    Ok(protocol::tolerant::from_value(value)?)
}

fn spawn_menu_task(
    generation: u64,
    action: MenuTaskAction,
    control: &AttachControlContext,
    args: MenuTaskArgs,
) -> MenuTask {
    let control = control.clone();
    let handle = tokio::spawn(async move {
        let mut client = Client::connect_pinned(&control.host, &control.paths)
            .await
            .map_err(|err| err.to_string())?;
        match args {
            MenuTaskArgs::Kill => {
                send_stop(&mut client, &control.target)
                    .await
                    .map_err(|err| err.to_string())?;
                Ok(MenuOutcome::Killed)
            }
            MenuTaskArgs::Remove => {
                let removed = send_remove(&mut client, &control.target)
                    .await
                    .map_err(|err| err.to_string())?;
                Ok(MenuOutcome::Removed {
                    worktrees_removed: removed.worktrees_removed,
                    worktrees_failed: removed.worktrees_failed,
                })
            }
            MenuTaskArgs::NewSession { cols, rows } => {
                let created = send_menu_new_session(&mut client, &control.target, cols, rows)
                    .await
                    .map_err(|err| err.to_string())?;
                Ok(MenuOutcome::NewSession {
                    id: created.session.id.0,
                })
            }
            MenuTaskArgs::Rename { name } => {
                let renamed = send_menu_rename(&mut client, &control.target, name)
                    .await
                    .map_err(|err| err.to_string())?;
                Ok(MenuOutcome::Renamed {
                    name: renamed.session.name,
                })
            }
        }
    });
    MenuTask {
        generation,
        action,
        handle,
    }
}

#[derive(Debug)]
enum MenuTaskArgs {
    Kill,
    Remove,
    NewSession { cols: u16, rows: u16 },
    Rename { name: String },
}

async fn send_stop(client: &mut Client, target: &Target) -> Result<(), CliError> {
    client
        .call::<method::SessionStop>(SessionId(target.session_id.clone()))
        .await
        .map(drop)
}

/// Evicts the session through the refusing `session.remove`; consent to
/// unconfirmed cleanup is never implied by a menu keypress.
async fn send_remove(
    client: &mut Client,
    target: &Target,
) -> Result<SessionRemoveResult, CliError> {
    client
        .call::<method::SessionRemove>(SessionId(target.session_id.clone()))
        .await
}

#[derive(Debug)]
struct RawTerminal {
    fd: RawFd,
    original: libc::termios,
}

impl RawTerminal {
    fn enable(fd: RawFd) -> Result<Option<Self>, CliError> {
        if !is_tty(fd) {
            return Ok(None);
        }

        let mut original = zeroed_termios();
        tcgetattr(fd, &mut original)?;
        let mut raw = original;
        make_raw(&mut raw);
        tcsetattr(fd, &raw)?;

        Ok(Some(Self { fd, original }))
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        let _ = tcsetattr(self.fd, &self.original);
    }
}

#[derive(Debug)]
struct TerminalOutputGuard {
    enabled: bool,
    restored: bool,
}

impl TerminalOutputGuard {
    const fn new(enabled: bool) -> Self {
        Self {
            enabled,
            restored: false,
        }
    }

    /// Marks the cleanup as done without writing it.
    fn give_up(&mut self) {
        self.restored = true;
    }

    async fn restore<W>(&mut self, writer: &mut W) -> Result<(), CliError>
    where
        W: AsyncWrite + Unpin,
    {
        if self.restored || !self.enabled {
            self.restored = true;
            return Ok(());
        }
        restore_terminal_output_modes(writer).await?;
        self.restored = true;
        Ok(())
    }
}

impl Drop for TerminalOutputGuard {
    fn drop(&mut self) {
        if self.enabled && !self.restored {
            let mut stdout = std::io::stdout().lock();
            let _ = std::io::Write::write_all(&mut stdout, ATTACH_TERMINAL_MODE_CLEANUP);
            let _ = std::io::Write::flush(&mut stdout);
        }
    }
}

#[expect(
    unsafe_code,
    reason = "calls libc::isatty, the sole way to probe a tty"
)]
fn is_tty(fd: RawFd) -> bool {
    // SAFETY: `isatty` only reads the file descriptor value and does not require
    // any Rust-side aliasing or lifetime guarantees.
    unsafe { libc::isatty(fd) == 1 }
}

#[expect(unsafe_code, reason = "zero-initializes a plain C termios struct")]
fn zeroed_termios() -> libc::termios {
    // SAFETY: `termios` is a plain C data struct. It is immediately initialized
    // by `tcgetattr` before any field is read.
    unsafe { std::mem::zeroed() }
}

#[expect(
    unsafe_code,
    reason = "calls libc::tcgetattr to read terminal attributes"
)]
fn tcgetattr(fd: RawFd, termios: &mut libc::termios) -> Result<(), CliError> {
    // SAFETY: `termios` points to valid writable memory for the duration of the
    // call, and `fd` is checked by libc.
    if unsafe { libc::tcgetattr(fd, termios) } == -1 {
        Err(CliError::Io(std::io::Error::last_os_error()))
    } else {
        Ok(())
    }
}

#[expect(
    unsafe_code,
    reason = "calls libc::tcsetattr to apply terminal attributes"
)]
fn tcsetattr(fd: RawFd, termios: &libc::termios) -> Result<(), CliError> {
    // SAFETY: `termios` points to valid initialized memory for the duration of
    // the call, and `fd` is checked by libc.
    if unsafe { libc::tcsetattr(fd, libc::TCSANOW, termios) } == -1 {
        Err(CliError::Io(std::io::Error::last_os_error()))
    } else {
        Ok(())
    }
}

fn make_raw(termios: &mut libc::termios) {
    termios.c_iflag &= !(libc::BRKINT | libc::ICRNL | libc::INPCK | libc::ISTRIP | libc::IXON);
    termios.c_oflag &= !libc::OPOST;
    termios.c_cflag |= libc::CS8;
    termios.c_lflag &= !(libc::ECHO | libc::ICANON | libc::IEXTEN | libc::ISIG);
    termios.c_cc[libc::VMIN] = 1;
    termios.c_cc[libc::VTIME] = 0;
}

#[expect(
    unsafe_code,
    reason = "zero-inits winsize and calls libc::ioctl(TIOCGWINSZ)"
)]
fn terminal_size(fd: RawFd) -> Option<(u16, u16)> {
    if !is_tty(fd) {
        return None;
    }

    // SAFETY: `winsize` is a plain C data struct filled by `ioctl` before its
    // fields are read.
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: `size` points to valid writable memory for the duration of the
    // call, and `fd` is checked by libc.
    if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) } == -1 {
        return None;
    }

    if size.ws_col == 0 || size.ws_row == 0 {
        None
    } else {
        Some((size.ws_col, size.ws_row))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use pohunek_test_support::env::TestEnv;
    use pohunek_test_support::wait::guard;
    use protocol::Response;
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, BufReader, DuplexStream};
    use tokio::net::{UnixListener, UnixStream};

    use super::*;

    /// Bytes each direction of the test attach stream buffers.
    const STREAM_BUFFER_BYTES: usize = 64;

    /// Output the test daemon writes before it reads input: more than the
    /// stream buffers.
    const STREAM_OUTPUT_BYTES: usize = 64 * 1024;

    /// Input typed before the detach shortcut: more than the stream buffers,
    /// in one terminal read.
    const DETACH_PREFIX_BYTES: usize = 4096;

    /// Ctrl-], the detach shortcut.
    const DETACH_SHORTCUT_BYTE: u8 = 0x1d;
    /// Byte of the shortcut that opens the attach menu.
    const MENU_SHORTCUT_BYTE: u8 = 0x1c;

    #[derive(Debug)]
    struct StatusConnectionControl {
        release_event: oneshot::Sender<()>,
        closed: oneshot::Receiver<()>,
    }

    #[derive(Debug)]
    struct StatusTestDaemon {
        paths: Paths,
        controls: mpsc::UnboundedReceiver<StatusConnectionControl>,
        active: Arc<AtomicUsize>,
        task: JoinHandle<()>,
        _env: TestEnv,
    }

    /// Keeps the private test root, and the socket inside it, alive.
    #[derive(Debug)]
    struct StdinTestSocket {
        _env: TestEnv,
    }

    #[derive(Debug)]
    struct StdinTestState {
        client: Client,
        stream_input: PendingStreamInput,
        stream_id: String,
        terminal: Option<RawTerminal>,
        modal: Option<ModalState>,
        menu: MenuRuntime,
        shortcuts: ShortcutDecoder,
        shortcut_deadline: Option<time::Instant>,
        control: AttachControlContext,
    }

    impl StdinTestState {
        fn new(client: Client, paths: Paths, menu_active: bool) -> Self {
            Self {
                client,
                stream_input: PendingStreamInput::default(),
                stream_id: "stream-test".to_owned(),
                terminal: None,
                modal: None,
                menu: MenuRuntime::new(menu_active),
                shortcuts: ShortcutDecoder::new(),
                shortcut_deadline: None,
                control: AttachControlContext {
                    host: PinnedHost::local(),
                    paths,
                    target: "local/s-42".parse().expect("test target"),
                },
            }
        }

        fn context<'a>(&'a mut self, stdout: &'a mut Vec<u8>) -> StdinInputContext<'a, Vec<u8>> {
            StdinInputContext {
                stream_input: &mut self.stream_input,
                stdout,
                client: &mut self.client,
                stream_id: &self.stream_id,
                terminal: &mut self.terminal,
                modal: &mut self.modal,
                menu: &mut self.menu,
                shortcuts: &mut self.shortcuts,
                shortcut_deadline: &mut self.shortcut_deadline,
                control: &self.control,
            }
        }
    }

    async fn connect_stdin_test_client() -> (Client, UnixStream, Paths, StdinTestSocket) {
        let (env, path) = test_socket();
        let listener = UnixListener::bind(&path).expect("bind stdin test daemon");
        let paths = status_test_paths(path);
        let client = Client::connect("local", &paths)
            .await
            .expect("connect stdin test client");
        let (server, _) = listener.accept().await.expect("accept stdin test client");
        (client, server, paths, StdinTestSocket { _env: env })
    }

    #[tokio::test]
    async fn stdin_event_reports_expired_shortcut_timeout() {
        let (mut stdin, _writer) = tokio::io::duplex(8);
        let mut buffer = [0_u8; 8];

        let event = read_stdin_event(&mut stdin, &mut buffer, Some(time::Instant::now()))
            .await
            .expect("wait for shortcut timeout");

        assert_eq!(event, StdinEvent::ShortcutTimeout);
    }

    #[test]
    fn shortcut_deadline_refreshes_after_each_pending_chunk() {
        let mut decoder = ShortcutDecoder::new();
        let first = decoder.push(b"\x1b[92;", MenuInputMode::Closed);
        assert!(first.bytes.is_empty());
        assert!(decoder.has_pending());
        let stale_deadline = time::Instant::now();
        let mut deadline = Some(stale_deadline);

        let second = decoder.push(b"5", MenuInputMode::Closed);
        update_shortcut_deadline(&decoder, &mut deadline);

        assert!(second.bytes.is_empty());
        assert!(decoder.has_pending());
        assert!(deadline.is_some_and(|deadline| deadline > stale_deadline));
    }

    #[tokio::test]
    async fn stdin_eof_queues_pending_input_and_closes_the_stream_input() {
        let (client, _server, paths, _socket) = connect_stdin_test_client().await;
        let mut state = StdinTestState::new(client, paths, false);
        let decoded = state
            .shortcuts
            .push(b"\x1b[92;", MenuInputMode::Unavailable);
        assert!(decoded.bytes.is_empty());
        state.shortcut_deadline = Some(time::Instant::now());
        let mut stdout = Vec::new();
        let mut buffer = [];

        let end = handle_stdin_read(0, &mut buffer, state.context(&mut stdout))
            .await
            .expect("handle stdin EOF");

        // The attach loop writes the queue and then shuts the stream's write
        // half down.
        assert_eq!(end, None);
        assert_eq!(state.stream_input.bytes, b"\x1b[92;");
        assert!(state.stream_input.closing);
        assert!(!state.shortcuts.has_pending());
        assert_eq!(state.shortcut_deadline, None);
    }

    #[tokio::test]
    async fn shortcut_timeout_routes_pending_input() {
        let (client, _server, paths, _socket) = connect_stdin_test_client().await;
        let mut state = StdinTestState::new(client, paths, false);
        let decoded = state
            .shortcuts
            .push(b"\x1b[92;", MenuInputMode::Unavailable);
        assert!(decoded.bytes.is_empty());
        state.shortcut_deadline = Some(time::Instant::now());
        let mut stdout = Vec::new();

        let end = flush_shortcut_input(state.context(&mut stdout))
            .await
            .expect("flush timed-out shortcut input");

        assert_eq!(end, None);
        assert_eq!(state.stream_input.bytes, b"\x1b[92;");
        assert!(!state.shortcuts.has_pending());
        assert_eq!(state.shortcut_deadline, None);
    }

    #[tokio::test]
    async fn csi_u_detach_marks_the_attach_for_detach() {
        let (client, _server, paths, _socket) = connect_stdin_test_client().await;
        let mut state = StdinTestState::new(client, paths, false);
        let mut stdout = Vec::new();

        let end = handle_stdin_input(b"\x1b[93;5u", state.context(&mut stdout))
            .await
            .expect("handle CSI-u detach");

        // The attach loop sends the detach request.
        assert_eq!(end, None);
        assert!(state.stream_input.detaching);
        assert!(state.stream_input.bytes.is_empty());
        assert!(!state.shortcuts.has_pending());
    }

    #[tokio::test]
    async fn input_typed_before_the_detach_shortcut_stays_queued_ahead_of_the_detach() {
        let (client, _server, paths, _socket) = connect_stdin_test_client().await;
        let mut state = StdinTestState::new(client, paths, false);
        let mut stdout = Vec::new();

        let end = handle_stdin_input(b"typed\x1b[93;5u", state.context(&mut stdout))
            .await
            .expect("handle input and the CSI-u detach");

        assert_eq!(end, None);
        assert_eq!(state.stream_input.bytes, b"typed");
        assert!(state.stream_input.detaching);
        assert!(!state.stream_input.accepts_stdin());
    }

    /// Test attach stream whose writes fail and whose reads never complete.
    #[derive(Debug)]
    struct UnwritableStream;

    impl AsyncRead for UnwritableStream {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Pending
        }
    }

    impl AsyncWrite for UnwritableStream {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// Typed input of [`DETACH_PREFIX_BYTES`] followed by the detach shortcut.
    fn typed_input_and_detach() -> (Vec<u8>, Vec<u8>) {
        let typed = vec![b'x'; DETACH_PREFIX_BYTES];
        let mut terminal_input = typed.clone();
        terminal_input.push(DETACH_SHORTCUT_BYTE);
        (typed, terminal_input)
    }

    /// Runs the attach loop on `stream` with the typed input and the detach
    /// shortcut in one terminal read, and checks that the daemon was asked to
    /// detach; its reply carries `detach_error`.
    async fn attach_until_detached<S>(
        stream: S,
        detach_error: Option<protocol::ProtocolError>,
    ) -> Result<AttachStreamEnd, CliError>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let (client, server, paths, _socket) = connect_stdin_test_client().await;
        let control = tokio::spawn(async move {
            let mut server = BufReader::new(server);
            let request = read_status_test_request(&mut server).await;
            assert_request(
                &request,
                method::SESSION_DETACH,
                json!({"stream_id": "stream-test"}),
            );
            write_status_test_response(
                &mut server,
                &request,
                json!({"detached": detach_error.is_none(), "error": detach_error}),
            )
            .await;
        });
        let (_typed, terminal_input) = typed_input_and_detach();
        let (mut terminal, stdin) = tokio::io::duplex(terminal_input.len());
        terminal
            .write_all(&terminal_input)
            .await
            .expect("type the input and the detach shortcut");
        let control_context = AttachControlContext {
            host: PinnedHost::local(),
            paths,
            target: "local/s-42".parse().expect("test target"),
        };

        let end = guard(
            "the attach loop ends after the detach shortcut",
            Box::pin(forward_attached_stream(
                AttachIo {
                    stream,
                    stdin,
                    stdout: tokio::io::sink(),
                    transport: AttachStreamTransport::Remote,
                },
                client,
                "stream-test".to_owned(),
                control_context,
                None,
                None,
                &mut ProgramStatus::new(false),
                None,
                &mut FramedResume::default(),
                &mut None,
                false,
                false,
                &mut false,
                &mut None,
            )),
        )
        .await;
        guard("the detach request is answered", control)
            .await
            .expect("detach test daemon");
        drop(terminal);
        end
    }

    /// Spawns a daemon end that reads the first byte of the client's input,
    /// which shows the detach shortcut was taken, then ends its output while
    /// it keeps its input open and unread.
    fn end_output_after_the_first_input_byte(
        mut daemon_end: DuplexStream,
    ) -> JoinHandle<DuplexStream> {
        tokio::spawn(async move {
            let mut first = [0_u8; 1];
            daemon_end
                .read_exact(&mut first)
                .await
                .expect("read the first input byte");
            daemon_end.shutdown().await.expect("end the stream output");
            daemon_end
        })
    }

    #[tokio::test]
    async fn a_detach_after_unread_input_delivers_what_the_stream_took_and_drops_the_rest() {
        let (stream, mut daemon_end) = tokio::io::duplex(STREAM_BUFFER_BYTES);

        let end = attach_until_detached(stream, None).await;

        assert!(matches!(end, Ok(AttachStreamEnd::Detached)), "{end:?}");
        // The program reads nothing while the client detaches. What the
        // stream took arrives in order; the remainder is dropped.
        let mut delivered = Vec::new();
        daemon_end
            .read_to_end(&mut delivered)
            .await
            .expect("read the client's input");
        let typed = typed_input_and_detach().0;
        assert_eq!(delivered.len(), STREAM_BUFFER_BYTES);
        assert_eq!(delivered, typed[..STREAM_BUFFER_BYTES]);
    }

    /// Terminal bytes shared between a gated terminal and the test.
    #[derive(Default)]
    struct TerminalState {
        taken: Vec<u8>,
        /// Bytes the terminal still accepts before it stops taking output.
        room: usize,
        /// A write found the terminal not taking output.
        full: bool,
        waker: Option<std::task::Waker>,
    }

    /// A terminal that accepts a set number of bytes and then waits for the
    /// test to open it further.
    #[derive(Clone)]
    struct GatedTerminal(Arc<std::sync::Mutex<TerminalState>>);

    impl GatedTerminal {
        fn with_room(room: usize) -> Self {
            Self(Arc::new(std::sync::Mutex::new(TerminalState {
                room,
                ..TerminalState::default()
            })))
        }

        fn open_fully(&self) {
            let mut state = self.0.lock().expect("terminal state");
            state.room = usize::MAX;
            if let Some(waker) = state.waker.take() {
                waker.wake();
            }
        }

        fn taken(&self) -> Vec<u8> {
            self.0.lock().expect("terminal state").taken.clone()
        }

        fn is_full(&self) -> bool {
            self.0.lock().expect("terminal state").full
        }
    }

    impl AsyncWrite for GatedTerminal {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            let mut state = self.0.lock().expect("terminal state");
            if state.room == 0 {
                state.full = true;
                state.waker = Some(cx.waker().clone());
                return std::task::Poll::Pending;
            }
            let taken = state.room.min(buf.len());
            state.room -= taken;
            state.taken.extend_from_slice(&buf[..taken]);
            std::task::Poll::Ready(Ok(taken))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// Scheduler turns that show a loop made no further progress.
    const SCHEDULER_YIELDS: usize = 4096;

    async fn settle() {
        for _ in 0..SCHEDULER_YIELDS {
            tokio::task::yield_now().await;
        }
    }

    fn dialog_modal() -> ModalState {
        ModalState {
            compositor: Compositor::new(80, 24),
            snapshot: AttachStatusSnapshot::unknown("local", "s-42"),
            pending_output: Vec::new(),
            active: false,
        }
    }

    /// Runs the attach loop on `stream` and `terminal_input` against `stdout`
    /// next to `scenario`, which ends the run.
    async fn run_attach_against<T>(
        stream: DuplexStream,
        terminal_input: DuplexStream,
        stdout: GatedTerminal,
        modal: Option<ModalState>,
        scenario: impl std::future::Future<Output = T>,
    ) -> T {
        run_attach_against_framed(
            stream,
            terminal_input,
            stdout,
            modal,
            false,
            false,
            scenario,
        )
        .await
    }

    async fn run_attach_against_framed<T>(
        stream: DuplexStream,
        terminal_input: DuplexStream,
        stdout: GatedTerminal,
        modal: Option<ModalState>,
        framed: bool,
        resumed: bool,
        scenario: impl std::future::Future<Output = T>,
    ) -> T {
        let (client, _server, paths, _socket) = connect_stdin_test_client().await;
        let mut test_resume = FramedResume::default();
        let mut test_shadow = None;
        let mut test_cleanup = false;
        let mut test_delivered: Option<Instant> = None;
        let mut test_program_status = ProgramStatus::new(false);
        let mut attach = Box::pin(forward_attached_stream(
            AttachIo {
                stream,
                stdin: terminal_input,
                stdout,
                transport: AttachStreamTransport::Remote,
            },
            client,
            "stream-test".to_owned(),
            AttachControlContext {
                host: PinnedHost::local(),
                paths,
                target: "local/s-42".parse().expect("test target"),
            },
            modal,
            None,
            &mut test_program_status,
            None,
            &mut test_resume,
            &mut test_shadow,
            framed,
            resumed,
            &mut test_cleanup,
            &mut test_delivered,
        ));
        tokio::select! {
            end = &mut attach => panic!("the attach loop ended: {end:?}"),
            out = guard("the attach scenario", scenario) => out,
        }
    }

    #[tokio::test]
    async fn stream_output_stops_being_read_once_the_terminal_holds_a_full_queue() {
        const FLOOD_BYTES: usize = 1024 * 1024;
        const WRITE_BYTES: usize = 1024;
        let (stream, daemon_end) = tokio::io::duplex(STREAM_BUFFER_BYTES);
        let (_daemon_input, mut daemon_output) = tokio::io::split(daemon_end);
        let (_typed, terminal_input) = tokio::io::duplex(1);
        let terminal = GatedTerminal::with_room(0);
        let written = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let flooding = Arc::clone(&written);
        let flood = tokio::spawn(async move {
            let chunk = [b'y'; WRITE_BYTES];
            for _ in 0..FLOOD_BYTES / WRITE_BYTES {
                if daemon_output.write_all(&chunk).await.is_err() {
                    return;
                }
                flooding.fetch_add(WRITE_BYTES, std::sync::atomic::Ordering::SeqCst);
            }
        });

        let probe = terminal.clone();
        let accepted = run_attach_against(stream, terminal_input, terminal, None, async move {
            pohunek_test_support::wait::wait_until("the terminal to be full", || async {
                probe.is_full().then_some(())
            })
            .await;
            settle().await;
            written.load(std::sync::atomic::Ordering::SeqCst)
        })
        .await;

        // The loop holds the queue, one more read and the stream's own buffer;
        // everything beyond stays with the stream's writer.
        let bound = OUTPUT_QUEUE_BYTES + IO_BUFFER_BYTES + STREAM_BUFFER_BYTES + WRITE_BYTES;
        assert!(
            accepted <= bound,
            "the loop kept reading stream output: {accepted} bytes read, at most {bound} expected"
        );
        assert!(!flood.is_finished(), "the whole flood was read");
        flood.abort();
    }

    #[tokio::test]
    async fn a_dialog_opened_over_a_partly_written_chunk_follows_the_whole_chunk() {
        const CHUNK: &[u8] = b"agent output that the terminal takes in pieces";
        const TAKEN_BYTES: usize = 7;
        let (stream, daemon_end) = tokio::io::duplex(STREAM_OUTPUT_BYTES);
        let (_daemon_input, mut daemon_output) = tokio::io::split(daemon_end);
        let (mut typed, terminal_input) = tokio::io::duplex(1);
        let terminal = GatedTerminal::with_room(TAKEN_BYTES);
        daemon_output
            .write_all(CHUNK)
            .await
            .expect("write the stream output");

        let probe = terminal.clone();
        let shown = run_attach_against(
            stream,
            terminal_input,
            terminal,
            Some(dialog_modal()),
            async move {
                pohunek_test_support::wait::wait_until("the terminal to be full", || async {
                    probe.is_full().then_some(())
                })
                .await;
                assert_eq!(probe.taken(), &CHUNK[..TAKEN_BYTES]);
                typed
                    .write_all(&[MENU_SHORTCUT_BYTE])
                    .await
                    .expect("type the menu shortcut");
                // The second byte fits the one-byte input pipe only once the
                // loop read the shortcut, with the chunk still half written.
                typed.write_all(b"j").await.expect("type a dialog key");
                settle().await;
                probe.open_fully();
                pohunek_test_support::wait::wait_until("the dialog frame", || async {
                    (probe.taken().len() > CHUNK.len()).then(|| probe.taken())
                })
                .await
            },
        )
        .await;

        assert!(
            shown.starts_with(CHUNK),
            "the dialog landed inside the chunk: {:?}",
            String::from_utf8_lossy(&shown[..CHUNK.len()])
        );
    }

    #[tokio::test]
    async fn an_open_dialog_waits_while_the_terminal_holds_a_full_queue() {
        const FLOOD_BYTES: usize = 256 * 1024;
        let (stream, daemon_end) = tokio::io::duplex(STREAM_BUFFER_BYTES);
        let (_daemon_input, mut daemon_output) = tokio::io::split(daemon_end);
        let (mut typed, terminal_input) = tokio::io::duplex(1);
        let terminal = GatedTerminal::with_room(0);
        let flood = tokio::spawn(async move {
            let _ = daemon_output.write_all(&vec![b'y'; FLOOD_BYTES]).await;
        });

        let probe = terminal.clone();
        let dialog_input_waits = run_attach_against(
            stream,
            terminal_input,
            terminal,
            Some(dialog_modal()),
            async move {
                pohunek_test_support::wait::wait_until("the terminal to be full", || async {
                    probe.is_full().then_some(())
                })
                .await;
                // The stream is no longer read once the queue holds its bound.
                settle().await;
                typed
                    .write_all(&[MENU_SHORTCUT_BYTE])
                    .await
                    .expect("type the menu shortcut");
                // Each key of an open dialog queues a frame, so they wait.
                let keys = async {
                    for _ in 0..4 {
                        typed.write_all(b"j").await.expect("type a dialog key");
                    }
                };
                tokio::select! {
                    () = keys => false,
                    () = settle() => true,
                }
            },
        )
        .await;

        assert!(
            dialog_input_waits,
            "the dialog keys were read while the queue was full"
        );
        flood.abort();
    }

    #[tokio::test]
    async fn a_detach_whose_stream_cannot_take_the_typed_input_still_detaches() {
        let end = attach_until_detached(UnwritableStream, None).await;

        assert!(matches!(end, Ok(AttachStreamEnd::Detached)), "{end:?}");
    }

    #[tokio::test]
    async fn a_detach_whose_stream_output_ends_before_the_typed_input_is_written_still_detaches() {
        let (stream, daemon_end) = tokio::io::duplex(STREAM_BUFFER_BYTES);
        let daemon = end_output_after_the_first_input_byte(daemon_end);

        let end = attach_until_detached(stream, None).await;

        assert!(matches!(end, Ok(AttachStreamEnd::Detached)), "{end:?}");
        let _daemon_end = guard("the stream test daemon ends its output", daemon)
            .await
            .expect("stream test daemon");
    }

    /// Typed stream failure the test daemon reports in its detach reply.
    fn stream_failure() -> protocol::ProtocolError {
        protocol::ProtocolError::new(
            protocol::ErrorClass::Transport,
            "worker_stream_failed",
            "worker data payload exceeded the frame limit",
            None,
        )
    }

    #[tokio::test]
    async fn a_detach_whose_stream_failed_and_cannot_take_the_typed_input_reports_the_failure() {
        let failure = stream_failure();

        let end = attach_until_detached(UnwritableStream, Some(failure.clone())).await;

        assert!(
            matches!(&end, Err(CliError::Protocol(error)) if error == &failure),
            "{end:?}"
        );
    }

    #[tokio::test]
    async fn a_detach_whose_stream_failed_before_the_typed_input_is_written_reports_the_failure() {
        let failure = stream_failure();
        let (stream, daemon_end) = tokio::io::duplex(STREAM_BUFFER_BYTES);
        let daemon = end_output_after_the_first_input_byte(daemon_end);

        let end = attach_until_detached(stream, Some(failure.clone())).await;

        assert!(
            matches!(&end, Err(CliError::Protocol(error)) if error == &failure),
            "{end:?}"
        );
        let _daemon_end = guard("the stream test daemon ends its output", daemon)
            .await
            .expect("stream test daemon");
    }

    #[tokio::test]
    async fn csi_u_escape_closes_open_menu_without_leaking_text() {
        let (client, _server, paths, _socket) = connect_stdin_test_client().await;
        let mut state = StdinTestState::new(client, paths, true);
        state.menu.state = Some(MenuState::open_root());
        let mut stdout = Vec::new();

        let end = handle_stdin_input(b"\x1b[27u", state.context(&mut stdout))
            .await
            .expect("handle CSI-u Escape");

        assert_eq!(end, None);
        assert_eq!(state.menu.state, Some(MenuState::Closed));
        assert!(state.stream_input.bytes.is_empty());
    }

    #[test]
    fn csi_u_escape_cancels_rename_without_appending_report_text() {
        let mut decoder = ShortcutDecoder::new();
        let mut state = MenuState::RenameInput {
            buffer: "kept".to_owned(),
        };

        let escape = decoder.push(b"\x1b[27u", MenuInputMode::Open);
        let effects = handle_menu_input_chunk(&mut state, &escape.bytes);

        assert_eq!(state, MenuState::open_root());
        assert!(effects.is_empty());
    }

    #[test]
    fn csi_u_enter_and_backspace_are_canonical_menu_keys() {
        let mut decoder = ShortcutDecoder::new();
        let mut state = MenuState::RenameInput {
            buffer: "ab".to_owned(),
        };

        let backspace = decoder.push(b"\x1b[127u", MenuInputMode::Open);
        let backspace_effects = handle_menu_input_chunk(&mut state, &backspace.bytes);
        assert_eq!(
            state,
            MenuState::RenameInput {
                buffer: "a".to_owned()
            }
        );
        assert!(backspace_effects.is_empty());

        let enter = decoder.push(b"\x1b[13u", MenuInputMode::Open);
        let enter_effects = handle_menu_input_chunk(&mut state, &enter.bytes);
        assert_eq!(
            state,
            MenuState::Busy {
                label: "Renaming session".to_owned()
            }
        );
        assert_eq!(enter_effects, vec![MenuEffect::RunRename("a".to_owned())]);
    }

    fn status_test_paths(socket: PathBuf) -> Paths {
        let root = socket
            .parent()
            .expect("test socket has a parent")
            .to_path_buf();
        Paths {
            runtime_dir: root.clone(),
            socket,
            data_dir: root.join("data"),
            log_dir: root.join("logs"),
            cache_dir: root.join("cache"),
            config_home: root.join("config-home"),
            config_dir: root.join("config"),
            origin_source: pohunek_client::OriginSource::Omitted,
        }
    }

    fn spawn_status_test_daemon(connection_count: usize) -> StatusTestDaemon {
        let (env, socket) = test_socket();
        let listener = UnixListener::bind(&socket).expect("bind status test daemon");
        let (controls_tx, controls) = mpsc::unbounded_channel();
        let active = Arc::new(AtomicUsize::new(0));
        let task_active = Arc::clone(&active);
        let task = tokio::spawn(async move {
            // Every status task opens a subscription and an inspect connection.
            let accepts = connection_count * 2;
            let mut connections = Vec::with_capacity(accepts);
            for _ in 0..accepts {
                let (stream, _) = listener.accept().await.expect("accept status client");
                let tx = controls_tx.clone();
                let active = Arc::clone(&task_active);
                connections.push(tokio::spawn(async move {
                    handle_status_test_connection(stream, tx, active).await;
                }));
            }
            drop(controls_tx);
            for connection in connections {
                connection.await.expect("status connection task");
            }
        });

        StatusTestDaemon {
            paths: status_test_paths(socket),
            controls,
            active,
            task,
            _env: env,
        }
    }

    /// A private test root and a socket path inside it that fits the `sun_path`
    /// limit; the root is removed with its socket when the value drops.
    fn test_socket() -> (TestEnv, PathBuf) {
        let env = TestEnv::new().expect("create the hermetic test environment");
        let path = env
            .socket_path("status.sock")
            .expect("socket path fits the sun_path limit");
        (env, path)
    }

    async fn handle_status_test_connection(
        stream: UnixStream,
        controls: mpsc::UnboundedSender<StatusConnectionControl>,
        active: Arc<AtomicUsize>,
    ) {
        let mut stream = BufReader::new(stream);
        // A status task shut down right after it connected sends nothing.
        let mut first_line = String::new();
        if stream.read_line(&mut first_line).await.unwrap_or(0) == 0 {
            return;
        }
        let first: Request = serde_json::from_str(&first_line).expect("decode status request");
        if first.method() == method::SESSION_INSPECT {
            // The inspect connection answers until the status task closes it;
            // a task shut down mid-request closes it before the answer.
            let mut request = first;
            loop {
                let line = serde_json::to_string(
                    &Response::ok(
                        request.version_range().maximum(),
                        request.id().to_owned(),
                        json!({
                            "id": "s-42",
                            "name": "test",
                            "agent": "claude",
                            "state": "running",
                            "activity": "idle"
                        }),
                    )
                    .expect("valid status response"),
                )
                .expect("serialize status response");
                if stream
                    .get_mut()
                    .write_all(format!("{line}\n").as_bytes())
                    .await
                    .is_err()
                {
                    return;
                }
                let mut line = String::new();
                if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                request = serde_json::from_str(&line).expect("decode status request");
            }
        }
        let subscribe = first;
        write_status_test_response(&mut stream, &subscribe, json!({"subscribed": true})).await;

        let (release_event, release_rx) = oneshot::channel();
        let (closed_tx, closed) = oneshot::channel();
        active.fetch_add(1, Ordering::SeqCst);
        controls
            .send(StatusConnectionControl {
                release_event,
                closed,
            })
            .expect("send status connection control");

        let mut eof = String::new();
        tokio::select! {
            _ = release_rx => {
                let event = serde_json::to_string(&json!({
                    "v": 1,
                    "event": event::AGENT_STATE,
                    "session_id": "s-42",
                    "activity": "working"
                }))
                .expect("serialize status event");
                let _ = stream.get_mut().write_all(event.as_bytes()).await;
                let _ = stream.get_mut().write_all(b"\n").await;
                let _ = stream.get_mut().flush().await;
                let _ = stream.read_line(&mut eof).await;
            }
            _ = stream.read_line(&mut eof) => {}
        }
        active.fetch_sub(1, Ordering::SeqCst);
        let _ = closed_tx.send(());
    }

    async fn read_status_test_request(stream: &mut BufReader<UnixStream>) -> Request {
        let mut line = String::new();
        stream
            .read_line(&mut line)
            .await
            .expect("read status request");
        serde_json::from_str(&line).expect("decode status request")
    }

    async fn write_status_test_response(
        stream: &mut BufReader<UnixStream>,
        request: &Request,
        value: serde_json::Value,
    ) {
        let line = serde_json::to_string(
            &Response::ok(
                request.version_range().maximum(),
                request.id().to_owned(),
                value,
            )
            .expect("valid status response"),
        )
        .expect("serialize status response");
        stream
            .get_mut()
            .write_all(line.as_bytes())
            .await
            .expect("write status response");
        stream
            .get_mut()
            .write_all(b"\n")
            .await
            .expect("write status response newline");
        stream
            .get_mut()
            .flush()
            .await
            .expect("flush status response");
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "test helper takes the json! literal by value to keep call sites terse"
    )]
    fn assert_request(request: &Request, method_name: &str, params: serde_json::Value) {
        assert_eq!(request.version_range(), protocol::CLIENT_PROTOCOL_VERSIONS);
        assert_eq!(request.method(), method_name, "method");
        assert_eq!(request.params(), &params, "params");
        // The id is a unique per-call SDK correlation id; assert only its
        // stable, log-greppable `sdk-<method>-` prefix.
        assert!(
            request.id().starts_with(&format!("sdk-{method_name}-")),
            "id {:?} must be prefixed by the method",
            request.id()
        );
    }

    #[test]
    fn attach_request_includes_origin_when_present() {
        let target: Target = "local/s-42".parse().expect("target");
        let request = build_attach_request(
            &target,
            Some(TerminalDimensions::new(120, 40).expect("valid dimensions")),
            Some(SessionId("s-42".to_owned())),
            Some("daemon-xyz".to_owned()),
            Some("worker-xyz".to_owned()),
            None,
            None,
            None,
            None,
        )
        .expect("request");

        assert_request(
            &request,
            method::SESSION_ATTACH,
            json!({
                "session_id": "s-42",
                "initial_dimensions": { "cols": 120, "rows": 40 },
                "origin_session_id": "s-42",
                "origin_daemon_id": "daemon-xyz",
                "origin_worker_id": "worker-xyz"
            }),
        );
    }

    #[test]
    fn self_feedback_origin_reports_stable_worker_when_present() {
        // Inside a session's PTY: report both so the daemon can pin the loop.
        assert_eq!(
            self_feedback_origin_from(
                Some("s-7".to_owned()),
                Some("daemon-1".to_owned()),
                Some("worker-1".to_owned())
            ),
            (
                Some(SessionId("s-7".to_owned())),
                Some("daemon-1".to_owned()),
                Some("worker-1".to_owned())
            )
        );
        // Not inside any session (env unset or empty): nothing to report.
        assert_eq!(
            self_feedback_origin_from(None, None, None),
            (None, None, None)
        );
        assert_eq!(
            self_feedback_origin_from(
                Some(String::new()),
                Some(String::new()),
                Some(String::new())
            ),
            (None, None, None)
        );
        // A session id without a daemon id cannot be pinned to an instance; it is
        // still forwarded, and the daemon declines to reject without a daemon id.
        assert_eq!(
            self_feedback_origin_from(Some("s-7".to_owned()), None, None),
            (Some(SessionId("s-7".to_owned())), None, None)
        );
    }

    #[test]
    fn attach_request_extracts_session_id_regardless_of_host() {
        // The attach request carries only the session id; the host selects
        // the transport and never enters the request body.
        let remote: Target = "host-b/s-42".parse().expect("target");
        let request = build_attach_request(&remote, None, None, None, None, None, None, None, None)
            .expect("request");

        assert_request(
            &request,
            method::SESSION_ATTACH,
            json!({
                "session_id": "s-42"
            }),
        );
    }

    #[test]
    fn resize_request_extracts_session_id_regardless_of_host() {
        let remote: Target = "host-b/s-42".parse().expect("target");
        let request = build_resize_request(&remote, 120, 40, None).expect("request");

        assert_request(
            &request,
            method::SESSION_RESIZE,
            json!({
                "session_id": "s-42",
                "cols": 120,
                "rows": 40
            }),
        );
    }

    #[test]
    fn resize_after_signal_registration_only_applies_changed_dimensions() {
        let initial = TerminalDimensions::new(120, 40).expect("initial dimensions");
        let changed = TerminalDimensions::new(100, 30).expect("changed dimensions");

        assert_eq!(
            resize_after_signal_registration(Some(initial), Some(initial)),
            None
        );
        assert_eq!(
            resize_after_signal_registration(Some(initial), Some(changed)),
            Some(changed)
        );
        assert_eq!(
            resize_after_signal_registration(None, Some(changed)),
            Some(changed)
        );
        assert_eq!(resize_after_signal_registration(Some(initial), None), None);
    }

    #[test]
    fn attach_config_reads_reconnect_values() {
        let guard = pohunek_test_support::tempdir().expect("create config dir");
        let root = guard.path().to_path_buf();
        std::fs::write(
            root.join(ATTACH_CONF_FILE),
            "attach_reconnect_seconds=12\n\
             attach_reconnect_interval_seconds=0.75\n\
             attach_reconnect_max_attempts=7\n",
        )
        .expect("write config");

        let config = AttachConfig::load_from_config_dir(&root).expect("load config");

        assert_eq!(config.reconnect.window, std::time::Duration::from_secs(12));
        assert_eq!(
            config.reconnect.interval,
            std::time::Duration::from_millis(750)
        );
        assert_eq!(config.reconnect.max_attempts, 7);
    }

    #[test]
    fn installed_attach_conf_template_parses_to_the_defaults() {
        let guard = pohunek_test_support::tempdir().expect("create config dir");
        let root = guard.path().to_path_buf();
        let uncommented = crate::commands::setup::ATTACH_CONF
            .lines()
            .map(|line| {
                line.strip_prefix('#')
                    .filter(|rest| rest.contains('='))
                    .unwrap_or(line)
            })
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(root.join(ATTACH_CONF_FILE), uncommented).expect("write config");

        let config = AttachConfig::load_from_config_dir(&root).expect("load config");

        assert_eq!(config, AttachConfig::defaults());
    }

    #[test]
    fn attach_config_rejects_zero_reconnect_attempts() {
        let guard = pohunek_test_support::tempdir().expect("create config dir");
        let root = guard.path().to_path_buf();
        std::fs::write(
            root.join(ATTACH_CONF_FILE),
            "attach_reconnect_max_attempts=0\n",
        )
        .expect("write config");

        let err = AttachConfig::load_from_config_dir(&root)
            .expect_err("zero reconnect attempts must fail configuration validation");

        assert!(
            err.to_string().contains("must be greater than zero"),
            "err: {err}"
        );
    }

    #[test]
    fn attach_config_reads_liveness_values() {
        let guard = pohunek_test_support::tempdir().expect("create config dir");
        let root = guard.path().to_path_buf();
        std::fs::write(
            root.join(ATTACH_CONF_FILE),
            "attach_liveness_timeout_seconds=6\n\
             attach_liveness_interval_seconds=2\n",
        )
        .expect("write config");

        let config = AttachConfig::load_from_config_dir(&root).expect("load config");

        assert_eq!(config.liveness.interval, Duration::from_secs(2));
        assert_eq!(config.liveness.timeout, Duration::from_secs(6));
    }

    #[test]
    fn attach_config_rejects_a_liveness_timeout_under_two_intervals() {
        let guard = pohunek_test_support::tempdir().expect("create config dir");
        let root = guard.path().to_path_buf();
        std::fs::write(
            root.join(ATTACH_CONF_FILE),
            "attach_liveness_interval_seconds=10\n\
             attach_liveness_timeout_seconds=15\n",
        )
        .expect("write config");

        let err = AttachConfig::load_from_config_dir(&root)
            .expect_err("a timeout under two intervals must fail validation");

        assert!(
            err.to_string()
                .contains("must be at least twice attach_liveness_interval_seconds"),
            "err: {err}"
        );
    }

    #[test]
    fn attach_config_accepts_a_disabled_or_unset_liveness_interval() {
        let guard = pohunek_test_support::tempdir().expect("create config dir");
        let root = guard.path().to_path_buf();
        // A zero timeout turns the detection off, so the interval is unused and
        // may stay at zero; a zero interval with a set timeout is refused.
        std::fs::write(
            root.join(ATTACH_CONF_FILE),
            "attach_liveness_interval_seconds=0\nattach_liveness_timeout_seconds=0\n",
        )
        .expect("write config");
        let disabled = AttachConfig::load_from_config_dir(&root).expect("load disabled config");
        assert!(!disabled.liveness.is_enabled());

        std::fs::write(
            root.join(ATTACH_CONF_FILE),
            "attach_liveness_interval_seconds=0\nattach_liveness_timeout_seconds=30\n",
        )
        .expect("write config");
        let err = AttachConfig::load_from_config_dir(&root)
            .expect_err("a zero interval with a set timeout must fail validation");
        assert!(
            err.to_string()
                .contains("attach_liveness_interval_seconds must be greater than zero"),
            "err: {err}"
        );
    }

    #[test]
    fn attach_liveness_probe_count_fills_the_timeout() {
        let liveness = |interval, timeout| AttachLivenessConfig {
            interval: Duration::from_secs(interval),
            timeout: Duration::from_secs(timeout),
        };

        assert_eq!(AttachLivenessConfig::default().probe_count(), 2);
        assert_eq!(liveness(1, 3).probe_count(), 2);
        assert_eq!(liveness(10, 20).probe_count(), 1);
        assert_eq!(liveness(5, 60).probe_count(), 11);
        assert_eq!(liveness(1, 128).probe_count(), MAX_KEEPALIVE_PROBES);
    }

    #[test]
    fn attach_liveness_recovery_bound_is_the_timeout_or_the_window() {
        let liveness = |interval, timeout| AttachLivenessConfig {
            interval: Duration::from_secs(interval),
            timeout: Duration::from_secs(timeout),
        };
        let window = Duration::from_secs(60);

        // With the detection on, the timeout bounds a healthy stream.
        assert_eq!(
            liveness(1, 3).recovery_bound(window),
            Duration::from_secs(3)
        );
        // With it off there is no timeout to measure against.
        assert_eq!(liveness(0, 0).recovery_bound(window), window);
    }

    /// Attach settings of the reset-cap tests.
    ///
    /// The production defaults keep every budget wide enough that nothing here
    /// races the host, and they make the default liveness timeout the recovery
    /// bound the tests compare against.
    fn cap_test_config(max_attempts: usize) -> AttachConfig {
        AttachConfig {
            reconnect: AttachReconnectConfig {
                window: DEFAULT_ATTACH_RECONNECT_WINDOW,
                interval: DEFAULT_ATTACH_RECONNECT_INTERVAL,
                max_attempts,
            },
            liveness: AttachLivenessConfig::default(),
            program_status: false,
        }
    }

    #[test]
    fn reset_reconnect_budget_caps_consecutive_short_streams() {
        let config = cap_test_config(1);
        let mut budget_resets = 0;
        let mut reconnect = AttachReconnectBudget::default();

        // Short-lived streams spend one reset each, and every one of them starts
        // a fresh budget, so the attempt cap never sees the spent attempt.
        for spent in 1..=MAX_RECONNECT_BUDGET_RESETS {
            reset_reconnect_budget(
                Duration::from_millis(10),
                &config,
                &mut budget_resets,
                &mut reconnect,
            );
            assert_eq!(budget_resets, spent);
            assert!(matches!(
                reconnect.next(&config.reconnect, time::Instant::now()),
                AttachReconnectPermit::Retry { attempt: 1, .. }
            ));
        }

        // A further short-lived stream leaves the count alone: the budget it was
        // handed stays spent, which is what ends a repaint-then-die path.
        let mut spent = AttachReconnectBudget::default();
        assert!(matches!(
            spent.next(&config.reconnect, time::Instant::now()),
            AttachReconnectPermit::Retry { attempt: 1, .. }
        ));
        let mut reconnect = spent;
        reset_reconnect_budget(
            Duration::from_millis(10),
            &config,
            &mut budget_resets,
            &mut reconnect,
        );
        assert_eq!(budget_resets, MAX_RECONNECT_BUDGET_RESETS);
        assert!(matches!(
            reconnect.next(&config.reconnect, time::Instant::now()),
            AttachReconnectPermit::AttemptsExhausted
        ));
    }

    #[test]
    fn reset_reconnect_budget_clears_the_cap_after_a_long_stream() {
        let config = cap_test_config(1);
        let mut budget_resets = 0;
        let mut reconnect = AttachReconnectBudget::default();
        for _ in 0..MAX_RECONNECT_BUDGET_RESETS {
            reset_reconnect_budget(
                Duration::from_millis(10),
                &config,
                &mut budget_resets,
                &mut reconnect,
            );
        }
        assert_eq!(budget_resets, MAX_RECONNECT_BUDGET_RESETS);

        // A stream that outlived the recovery bound clears the count, and the
        // attempt it spends starts a budget that grants again.
        reset_reconnect_budget(
            DEFAULT_ATTACH_LIVENESS_TIMEOUT,
            &config,
            &mut budget_resets,
            &mut reconnect,
        );
        assert_eq!(budget_resets, 1);
        assert!(matches!(
            reconnect.next(&config.reconnect, time::Instant::now()),
            AttachReconnectPermit::Retry { attempt: 1, .. }
        ));

        // One millisecond short of the bound is still a short-lived stream.
        let just_short = DEFAULT_ATTACH_LIVENESS_TIMEOUT
            .checked_sub(Duration::from_millis(1))
            .expect("the default timeout is longer than a millisecond");
        assert_eq!(
            config.liveness.recovery_bound(config.reconnect.window),
            DEFAULT_ATTACH_LIVENESS_TIMEOUT
        );
        reset_reconnect_budget(just_short, &config, &mut budget_resets, &mut reconnect);
        assert_eq!(budget_resets, 2);
    }

    #[test]
    fn attach_config_rejects_liveness_values_the_kernel_cannot_take() {
        let guard = pohunek_test_support::tempdir().expect("create config dir");
        let root = guard.path().to_path_buf();
        // A fractional value would be truncated before it reaches the kernel:
        // an idle time of 0.5 s sets TCP_KEEPIDLE=0, which Linux refuses.
        std::fs::write(
            root.join(ATTACH_CONF_FILE),
            "attach_liveness_interval_seconds=0.5\nattach_liveness_timeout_seconds=30\n",
        )
        .expect("write config");
        let err = AttachConfig::load_from_config_dir(&root)
            .expect_err("a fractional interval must fail validation");
        assert!(
            err.to_string()
                .contains("attach_liveness_interval_seconds must be a whole number of seconds"),
            "err: {err}"
        );

        // The kernel's range is 1..=32767 whole seconds.
        std::fs::write(
            root.join(ATTACH_CONF_FILE),
            "attach_liveness_interval_seconds=10\nattach_liveness_timeout_seconds=40000\n",
        )
        .expect("write config");
        let err = AttachConfig::load_from_config_dir(&root)
            .expect_err("a timeout above the kernel range must fail validation");
        assert!(
            err.to_string()
                .contains("attach_liveness_timeout_seconds must not ask for more than 32767"),
            "err: {err}"
        );

        // One keepalive setup carries at most 127 probes; asking for more is
        // refused instead of silently shortening the bound.
        std::fs::write(
            root.join(ATTACH_CONF_FILE),
            "attach_liveness_interval_seconds=1\nattach_liveness_timeout_seconds=1000\n",
        )
        .expect("write config");
        let err = AttachConfig::load_from_config_dir(&root)
            .expect_err("a probe count above the kernel ceiling must fail validation");
        assert!(
            err.to_string()
                .contains("for more than 127 keepalive probes"),
            "err: {err}"
        );
    }

    #[test]
    fn attach_reconnect_budget_keeps_one_deadline_and_caps_attempts() {
        let config = AttachReconnectConfig {
            window: Duration::from_secs(20),
            interval: Duration::from_millis(500),
            max_attempts: 3,
        };
        let now = time::Instant::now();
        let mut budget = AttachReconnectBudget::default();

        let first = budget.next(&config, now);
        let deadline = match first {
            AttachReconnectPermit::Retry {
                deadline,
                attempt: 1,
            } => deadline,
            other => panic!("expected first retry permit, got {other:?}"),
        };
        assert_eq!(
            budget.next(&config, now + Duration::from_secs(1)),
            AttachReconnectPermit::Retry {
                deadline,
                attempt: 2
            }
        );
        assert_eq!(
            budget.next(&config, now + Duration::from_secs(2)),
            AttachReconnectPermit::Retry {
                deadline,
                attempt: 3
            }
        );
        assert_eq!(
            budget.next(&config, now + Duration::from_secs(3)),
            AttachReconnectPermit::AttemptsExhausted
        );
    }

    #[test]
    fn attach_reconnect_budget_expires_original_window() {
        let config = AttachReconnectConfig {
            window: Duration::from_secs(2),
            interval: Duration::from_millis(500),
            max_attempts: 10,
        };
        let now = time::Instant::now();
        let mut budget = AttachReconnectBudget::default();
        assert!(matches!(
            budget.next(&config, now),
            AttachReconnectPermit::Retry { attempt: 1, .. }
        ));

        assert_eq!(
            budget.next(&config, now + config.window),
            AttachReconnectPermit::WindowExpired
        );
    }

    #[test]
    fn attach_reconnect_delay_backs_off_and_stays_within_window() {
        let interval = Duration::from_millis(500);

        assert_eq!(
            reconnect_attempt_delay(interval, 1, Duration::from_secs(20)),
            Duration::from_millis(500)
        );
        assert_eq!(
            reconnect_attempt_delay(interval, 3, Duration::from_secs(20)),
            Duration::from_millis(1_500)
        );
        assert_eq!(
            reconnect_attempt_delay(interval, 3, Duration::from_millis(800)),
            Duration::from_millis(800)
        );
    }

    #[test]
    fn attach_reconnect_decision_from_probe_state() {
        assert_eq!(
            reconnect_decision_from_state(protocol::SessionState::Running),
            AttachReconnectDecision::Reattach
        );
        assert_eq!(
            reconnect_decision_from_state(protocol::SessionState::Starting),
            AttachReconnectDecision::Retry
        );
        assert_eq!(
            reconnect_decision_from_state(protocol::SessionState::Done),
            AttachReconnectDecision::Finish
        );
        let local = |code: &str| {
            CliError::Protocol(protocol::ProtocolError::new(
                protocol::ErrorClass::Runtime,
                code,
                format!("test {code}"),
                None,
            ))
        };
        let remote = |code: &str| {
            CliError::Client(pohunek_client::ClientError::RemoteProtocol {
                host: "peer".to_owned(),
                source: protocol::ProtocolError::new(
                    protocol::ErrorClass::Runtime,
                    code,
                    format!("test {code}"),
                    None,
                ),
            })
        };
        for make in [local, remote] {
            assert_eq!(
                reconnect_decision_from_error(&make("session_not_running")),
                AttachReconnectDecision::Retry
            );
            assert_eq!(
                reconnect_decision_from_error(&make("session_not_found")),
                AttachReconnectDecision::Finish
            );
            assert_eq!(
                reconnect_decision_from_error(&make("daemon_shutting_down")),
                AttachReconnectDecision::Retry
            );
            assert!(is_session_ended_refusal(&make("session_not_found")));
            assert!(is_session_ended_refusal(&make("session_not_running")));
            assert!(!is_session_ended_refusal(&make("daemon_shutting_down")));
        }
        assert_eq!(
            reconnect_decision_from_error(&local("daemon_shutting_down")),
            AttachReconnectDecision::Retry
        );
    }

    #[test]
    fn detach_stream_error_is_typed_and_not_reconnectable() {
        let source = protocol::ProtocolError::new(
            protocol::ErrorClass::Transport,
            "worker_stream_failed",
            "worker data payload exceeded the frame limit",
            None,
        );
        let err = stream_error_from_detach(SessionDetachResult {
            detached: false,
            error: Some(source.clone()),
        })
        .expect("stream failure must surface");

        assert!(matches!(
            &err,
            CliError::Protocol(protocol_error) if protocol_error == &source
        ));
        assert_eq!(
            reconnect_decision_from_error(&err),
            AttachReconnectDecision::Fail
        );
    }

    #[tokio::test]
    async fn status_shutdown_returns_subscription_connections_to_baseline() {
        const ATTEMPTS: usize = 3;
        let mut daemon = spawn_status_test_daemon(ATTEMPTS);

        for _ in 0..ATTEMPTS {
            let updates = spawn_status_updates(
                PinnedHost::local(),
                daemon.paths.clone(),
                "s-42".to_owned(),
                AttachStatusSnapshot::unknown("local", "s-42"),
            );
            let control = time::timeout(Duration::from_secs(2), daemon.controls.recv())
                .await
                .expect("status subscription established promptly")
                .expect("status daemon control remains open");
            assert_eq!(daemon.active.load(Ordering::SeqCst), 1);

            updates.shutdown().await;
            time::timeout(Duration::from_secs(2), control.closed)
                .await
                .expect("status connection closes after shutdown")
                .expect("status connection reports close");
            assert_eq!(daemon.active.load(Ordering::SeqCst), 0);
        }

        time::timeout(Duration::from_secs(2), &mut daemon.task)
            .await
            .expect("status daemon exits after all attempts")
            .expect("status daemon task succeeds");
    }

    #[tokio::test]
    async fn dropping_status_receiver_terminates_subscription_task() {
        let mut daemon = spawn_status_test_daemon(1);
        let updates = spawn_status_updates(
            PinnedHost::local(),
            daemon.paths.clone(),
            "s-42".to_owned(),
            AttachStatusSnapshot::unknown("local", "s-42"),
        );
        let control = time::timeout(Duration::from_secs(2), daemon.controls.recv())
            .await
            .expect("status subscription established promptly")
            .expect("status daemon control remains open");
        let StatusUpdates {
            receiver,
            cancel,
            task,
        } = updates;
        drop(receiver);
        control
            .release_event
            .send(())
            .expect("release status event");

        time::timeout(Duration::from_secs(2), task)
            .await
            .expect("dropped receiver terminates status task")
            .expect("status task exits normally");
        drop(cancel);
        time::timeout(Duration::from_secs(2), control.closed)
            .await
            .expect("status connection closes after receiver drop")
            .expect("status connection reports close");
        assert_eq!(daemon.active.load(Ordering::SeqCst), 0);
        time::timeout(Duration::from_secs(2), &mut daemon.task)
            .await
            .expect("status daemon exits")
            .expect("status daemon task succeeds");
    }

    #[test]
    fn attach_dialog_header_lists_session_identity_then_live_state() {
        let mut snapshot = AttachStatusSnapshot::unknown("local", "s-42");
        snapshot.update_from_session_value(&json!({
            "id": "s-42",
            "name": "review branch",
            "agent": "claude",
            "state": "running",
            "activity": "blocked",
            "project_id": "p-abc123",
            "project_label": "ui",
            "branch": "feature/menu"
        }));

        assert_eq!(
            render_dialog_header(&snapshot),
            vec![
                "session: review branch (s-42)",
                "host: local",
                "project: ui",
                "branch: feature/menu",
                "agent: claude  state: running  activity: blocked",
            ]
        );
    }

    #[test]
    fn attach_dialog_header_omits_branch_for_sessions_without_one() {
        let mut snapshot = AttachStatusSnapshot::unknown("local", "s-37");
        snapshot.update_from_session_value(&json!({
            "id": "s-37",
            "agent": "codex",
            "state": "running",
            "activity": "idle",
            "project_id": "p-8d0114ca"
        }));

        let header = render_dialog_header(&snapshot);

        assert!(header.iter().all(|row| !row.starts_with("branch:")));
        assert_eq!(header[0], "session: s-37");
        assert_eq!(header[2], "project: p-8d0114ca");
    }

    #[test]
    fn attach_menu_open_state_swallows_mouse_reports() {
        let mut state = MenuState::open_root();

        let effects = handle_menu_input_chunk(&mut state, b"\x1b[<64;7;2M");

        assert_eq!(state, MenuState::Root { selected: 0 });
        assert!(effects.is_empty());
    }

    #[test]
    fn attach_menu_open_state_routes_keyboard_to_effects() {
        let mut state = MenuState::open_root();

        let effects = handle_menu_input_chunk(&mut state, b"d");

        assert_eq!(state, MenuState::Closed);
        assert_eq!(effects, vec![MenuEffect::RunDetach, MenuEffect::Close]);
    }

    fn placeholder_menu_task(generation: u64, action: MenuTaskAction) -> MenuTask {
        MenuTask {
            generation,
            action,
            handle: tokio::spawn(async { Ok(MenuOutcome::Killed) }),
        }
    }

    #[test]
    fn attach_menu_open_state_routes_remove_hotkey_through_confirmation() {
        let mut state = MenuState::open_root();

        let effects = handle_menu_input_chunk(&mut state, b"t");
        assert_eq!(state, MenuState::ConfirmRemove);
        assert!(effects.is_empty());

        let effects = handle_menu_input_chunk(&mut state, b"y");
        assert_eq!(effects, vec![MenuEffect::RunRemove]);
    }

    #[test]
    fn batched_input_cannot_confirm_a_destructive_action() {
        for (keys, confirm) in [
            (b"ty".as_slice(), MenuState::ConfirmRemove),
            (b"ky", MenuState::ConfirmKill),
        ] {
            let mut state = MenuState::open_root();

            let effects = handle_menu_input_chunk(&mut state, keys);

            assert_eq!(state, confirm);
            assert!(effects.is_empty(), "{keys:?}");
        }
    }

    /// A terminal shorter than the menu rows sends no resume point on the next
    /// attach; a taller or non-tty one keeps it. (#2536 R21)
    #[test]
    fn a_small_terminal_drops_the_resume_point() {
        assert!(!resume_allowed_for_terminal(Some(MIN_ROWS_FOR_MENU - 1)));
        assert!(resume_allowed_for_terminal(Some(MIN_ROWS_FOR_MENU)));
        assert!(resume_allowed_for_terminal(Some(40)));
        assert!(
            resume_allowed_for_terminal(None),
            "a non-tty keeps the resume"
        );
    }

    /// Only a framed stream that ended as a plain close with a resume point
    /// keeps the terminal across the reconnect; every other combination
    /// restores the modes as today. (#2536 R19, review finding 2)
    #[test]
    fn only_a_resumable_framed_close_keeps_the_terminal() {
        assert!(keeps_terminal_across_reconnect(true, true, true));
        assert!(!keeps_terminal_across_reconnect(true, true, false));
        assert!(!keeps_terminal_across_reconnect(true, false, true));
        assert!(!keeps_terminal_across_reconnect(false, true, true));
    }

    /// A reattach whose outcome is a snapshot resets the terminal modes before
    /// the repaint, so the repaint lands on a clean terminal: the cleanup
    /// bytes precede the repaint payload. (#2536 R20)
    #[tokio::test]
    async fn a_resume_that_falls_back_resets_modes_before_the_repaint() {
        let (stream, mut daemon_end) = tokio::io::duplex(STREAM_BUFFER_BYTES);
        let (_typed, terminal_input) = tokio::io::duplex(1);
        let terminal = GatedTerminal::with_room(1024 * 1024);
        let probe = terminal.clone();
        run_attach_against_framed(
            stream,
            terminal_input,
            terminal,
            None,
            true,
            true,
            async move {
                daemon_end
                    .write_all(&runtime_frame())
                    .await
                    .expect("send runtime frame");
                let snapshot = snapshot_frame(100, None, b"\x1b[2J\x1b[HREPAINT");
                daemon_end
                    .write_all(&snapshot)
                    .await
                    .expect("send snapshot frame");
                pohunek_test_support::wait::wait_until(
                    "the repaint arrives behind the mode reset",
                    || async {
                        let out = probe.taken();
                        let reset = out
                            .windows(ATTACH_TERMINAL_MODE_CLEANUP.len())
                            .position(|window| window == ATTACH_TERMINAL_MODE_CLEANUP);
                        reset.and_then(|at| {
                            out[at + ATTACH_TERMINAL_MODE_CLEANUP.len()..]
                                .windows(b"REPAINT".len())
                                .any(|window| window == b"REPAINT")
                                .then_some(())
                        })
                    },
                )
                .await;
            },
        )
        .await;
    }

    /// A repaint split over several frames and reads gets one mode reset in
    /// front of its first frame: a later reset would switch off the modes the
    /// first frames set. (#2715)
    #[tokio::test]
    async fn a_fragmented_repaint_resets_the_kept_modes_once() {
        let (stream, mut daemon_end) = tokio::io::duplex(STREAM_BUFFER_BYTES);
        let (_typed, terminal_input) = tokio::io::duplex(1);
        let terminal = GatedTerminal::with_room(1024 * 1024);
        let probe = terminal.clone();
        run_attach_against_framed(
            stream,
            terminal_input,
            terminal,
            None,
            true,
            true,
            async move {
                daemon_end
                    .write_all(&runtime_frame())
                    .await
                    .expect("send runtime frame");
                for (offset, payload) in [(0_u64, b"FIRST-HALF"), (10, b"SECOND-HLF")] {
                    let fragment = protocol::AttachRepaintFragment {
                        offset,
                        total_bytes: 20,
                    };
                    daemon_end
                        .write_all(&snapshot_frame(100, Some(fragment), payload))
                        .await
                        .expect("send snapshot fragment");
                    pohunek_test_support::wait::wait_until("the fragment arrives", || async {
                        probe
                            .taken()
                            .windows(payload.len())
                            .any(|window| window == payload)
                            .then_some(())
                    })
                    .await;
                }
                let out = probe.taken();
                let resets = out
                    .windows(ATTACH_TERMINAL_MODE_CLEANUP.len())
                    .filter(|window| *window == ATTACH_TERMINAL_MODE_CLEANUP)
                    .count();
                assert_eq!(resets, 1, "one reset: {}", String::from_utf8_lossy(&out));
            },
        )
        .await;
    }

    /// A repaint cut inside its fragments, then a `Gap` and a new repaint (the
    /// subscriber overflow of the worker), resets the modes again before the
    /// new repaint. (#2715)
    #[tokio::test]
    async fn a_gap_after_a_cut_repaint_rearms_the_mode_reset() {
        let (stream, mut daemon_end) = tokio::io::duplex(STREAM_BUFFER_BYTES);
        let (_typed, terminal_input) = tokio::io::duplex(1);
        let terminal = GatedTerminal::with_room(1024 * 1024);
        let probe = terminal.clone();
        run_attach_against_framed(
            stream,
            terminal_input,
            terminal,
            None,
            true,
            true,
            async move {
                daemon_end
                    .write_all(&runtime_frame())
                    .await
                    .expect("send runtime frame");
                let cut = protocol::AttachRepaintFragment {
                    offset: 0,
                    total_bytes: 20,
                };
                let gap =
                    protocol::AttachStreamFrame::metadata(protocol::AttachStreamFrameKind::Gap {
                        missing_start: protocol::OutputOffset::new(10),
                        missing_end: protocol::OutputOffset::new(100),
                        watermark: protocol::OutputOffset::new(100),
                    })
                    .expect("gap frame")
                    .encode()
                    .expect("encode gap frame");
                let frames = [
                    (
                        snapshot_frame(100, Some(cut), b"CUT-REPAINT"),
                        &b"CUT-REPAINT"[..],
                    ),
                    (gap, &b""[..]),
                    (
                        snapshot_frame(100, None, b"NEW-REPAINT"),
                        &b"NEW-REPAINT"[..],
                    ),
                ];
                for (frame, marker) in frames {
                    daemon_end.write_all(&frame).await.expect("send frame");
                    if marker.is_empty() {
                        continue;
                    }
                    pohunek_test_support::wait::wait_until("the repaint arrives", || async {
                        probe
                            .taken()
                            .windows(marker.len())
                            .any(|window| window == marker)
                            .then_some(())
                    })
                    .await;
                }
                let out = probe.taken();
                let resets = out
                    .windows(ATTACH_TERMINAL_MODE_CLEANUP.len())
                    .filter(|window| *window == ATTACH_TERMINAL_MODE_CLEANUP)
                    .count();
                assert_eq!(
                    resets,
                    2,
                    "one reset per repaint: {}",
                    String::from_utf8_lossy(&out)
                );
            },
        )
        .await;
    }

    /// A second complete repaint in one stream of a kept terminal gets its own
    /// mode reset. (#2715)
    #[tokio::test]
    async fn a_second_repaint_of_a_kept_terminal_resets_the_modes_again() {
        let (stream, mut daemon_end) = tokio::io::duplex(STREAM_BUFFER_BYTES);
        let (_typed, terminal_input) = tokio::io::duplex(1);
        let terminal = GatedTerminal::with_room(1024 * 1024);
        let probe = terminal.clone();
        run_attach_against_framed(
            stream,
            terminal_input,
            terminal,
            None,
            true,
            true,
            async move {
                daemon_end
                    .write_all(&runtime_frame())
                    .await
                    .expect("send runtime frame");
                for payload in [&b"FIRST-REPAINT"[..], &b"SECOND-REPNT"[..]] {
                    daemon_end
                        .write_all(&snapshot_frame(100, None, payload))
                        .await
                        .expect("send snapshot frame");
                    pohunek_test_support::wait::wait_until("the repaint arrives", || async {
                        probe
                            .taken()
                            .windows(payload.len())
                            .any(|window| window == payload)
                            .then_some(())
                    })
                    .await;
                }
                let out = probe.taken();
                let resets = out
                    .windows(ATTACH_TERMINAL_MODE_CLEANUP.len())
                    .filter(|window| *window == ATTACH_TERMINAL_MODE_CLEANUP)
                    .count();
                assert_eq!(
                    resets,
                    2,
                    "one reset per repaint: {}",
                    String::from_utf8_lossy(&out)
                );
            },
        )
        .await;
    }

    /// A repaint on a stream whose terminal was not kept does not write the
    /// mode reset before it: the reset belongs to a kept terminal only.
    /// (#2536 R20 control)
    #[tokio::test]
    async fn a_fresh_attach_repaint_does_not_reset_modes_first() {
        let (stream, mut daemon_end) = tokio::io::duplex(STREAM_BUFFER_BYTES);
        let (_typed, terminal_input) = tokio::io::duplex(1);
        let terminal = GatedTerminal::with_room(1024 * 1024);
        let probe = terminal.clone();
        run_attach_against_framed(
            stream,
            terminal_input,
            terminal,
            None,
            true,
            false,
            async move {
                daemon_end
                    .write_all(&runtime_frame())
                    .await
                    .expect("send runtime frame");
                let snapshot = snapshot_frame(100, None, b"\x1b[2J\x1b[HREPAINT");
                daemon_end
                    .write_all(&snapshot)
                    .await
                    .expect("send snapshot frame");
                pohunek_test_support::wait::wait_until("the repaint arrives", || async {
                    probe
                        .taken()
                        .windows(b"REPAINT".len())
                        .any(|window| window == b"REPAINT")
                        .then_some(())
                })
                .await;
                let out = probe.taken();
                assert!(
                    !out.windows(ATTACH_TERMINAL_MODE_CLEANUP.len())
                        .any(|window| window == ATTACH_TERMINAL_MODE_CLEANUP),
                    "a fresh attach writes no mode cleanup before its repaint: {}",
                    String::from_utf8_lossy(&out)
                );
            },
        )
        .await;
    }

    /// While the menu is open at the disconnect, replayed bytes go to the
    /// modal's pending output instead of the terminal, so closing the menu
    /// shows the exact screen. (#2536 R22)
    #[tokio::test]
    async fn a_resume_with_the_menu_open_buffers_the_replay_in_the_modal() {
        let (stream, mut daemon_end) = tokio::io::duplex(STREAM_BUFFER_BYTES);
        let (_typed, terminal_input) = tokio::io::duplex(1);
        let terminal = GatedTerminal::with_room(1024 * 1024);
        let mut modal = Some(ModalState {
            compositor: Compositor::new(80, 24),
            snapshot: AttachStatusSnapshot::unknown("local", "s-42"),
            pending_output: Vec::new(),
            active: true,
        });
        let probe = terminal.clone();
        run_attach_against_framed(
            stream,
            terminal_input,
            terminal,
            modal.take(),
            true,
            true,
            async move {
                daemon_end
                    .write_all(&runtime_frame())
                    .await
                    .expect("send runtime frame");
                let output = protocol::AttachStreamFrame::with_payload(
                    protocol::AttachStreamFrameKind::Output {
                        offset: protocol::OutputOffset::new(10),
                    },
                    b"REPLAYED-UNDER-MENU",
                )
                .expect("output frame")
                .encode()
                .expect("encode");
                daemon_end
                    .write_all(&output)
                    .await
                    .expect("send output frame");
                // The read loop shares this runtime: once it parks after the
                // frame, every applied byte is either in the modal's buffer or
                // on the tty, so a scheduler-quiescence barrier replaces a
                // wall-clock wait.
                settle().await;
                assert!(
                    !probe
                        .taken()
                        .windows(b"REPLAYED-UNDER-MENU".len())
                        .any(|window| window == b"REPLAYED-UNDER-MENU"),
                    "the open menu never receives the replayed bytes directly"
                );
            },
        )
        .await;
    }

    /// The framed decoder buffers split length prefixes, applies frames in
    /// order and fills the resume memory the next attach presents. (#2536)
    #[test]
    fn framed_decoder_buffers_and_applies_frames() {
        let identity = protocol::SessionRuntimeIdentity::new(
            "worker-resume",
            protocol::RuntimeGeneration::new(3),
        )
        .expect("runtime identity");
        let runtime =
            protocol::AttachStreamFrame::metadata(protocol::AttachStreamFrameKind::Runtime {
                runtime: identity.clone(),
            })
            .expect("runtime frame")
            .encode()
            .expect("encode runtime frame");
        let output = protocol::AttachStreamFrame::with_payload(
            protocol::AttachStreamFrameKind::Output {
                offset: protocol::OutputOffset::new(10),
            },
            b"hello",
        )
        .expect("output frame")
        .encode()
        .expect("encode output frame");
        let exit = protocol::AttachStreamFrame::metadata(protocol::AttachStreamFrameKind::Exit)
            .expect("exit frame")
            .encode()
            .expect("encode exit frame");

        let mut decoder = Some(FramedDecoder::new());
        let mut resume = FramedResume::default();
        assert!(resume.resume_point().is_none(), "nothing applied yet");

        // The length prefix may arrive split across reads.
        assert!(feed_framed_events(&runtime[..2], &mut decoder, &mut resume)
            .expect("prefix head")
            .is_empty());
        let events =
            feed_framed_events(&runtime[2..], &mut decoder, &mut resume).expect("prefix tail");
        assert_eq!(events.len(), 1);
        assert_eq!(resume.runtime.as_ref(), Some(&identity));
        assert!(resume.resume_point().is_none(), "no offset applied yet");

        let events = feed_framed_events(&output, &mut decoder, &mut resume).expect("output frame");
        assert_eq!(events.len(), 1);
        // The read loop records what it applied, exactly like this.
        let FramedEvent::Bytes {
            next: Some(next), ..
        } = events[0]
        else {
            panic!("expected applied bytes, got {:?}", events[0]);
        };
        resume.last_offset = Some(next);
        assert_eq!(resume.last_offset, Some(protocol::OutputOffset::new(15)));
        let point = resume.resume_point().expect("resume point");
        assert_eq!(point.worker_instance_id(), "worker-resume");
        assert_eq!(
            point.runtime_generation(),
            protocol::RuntimeGeneration::new(3)
        );
        assert_eq!(point.after_offset(), protocol::OutputOffset::new(15));

        let events = feed_framed_events(&exit, &mut decoder, &mut resume).expect("exit frame");
        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], FramedEvent::Exit));
    }

    /// A refused redeem's JSON line can arrive split across reads; the
    /// decoder waits for its newline instead of reading the partial line as a
    /// frame length, and gives up once the line outgrows its bound. (review
    /// round 4, `refusal-line-split`)
    #[test]
    fn a_split_refusal_line_is_reported_as_the_daemon_error() {
        let refusal = protocol::Response::err(
            protocol::PROTOCOL_VERSION,
            "attach-refused",
            protocol::ProtocolError::new(
                protocol::ErrorClass::Runtime,
                "session_not_running",
                "the session is not running",
                None,
            ),
        )
        .expect("encode the refusal response");
        let mut line = serde_json::to_vec(&refusal).expect("encode the refusal line");
        // The daemon writes the response followed by a newline.
        line.push(b'\n');
        let mut decoder = Some(FramedDecoder::new());
        let mut resume = FramedResume::default();

        let (head, tail) = line.split_at(line.len() / 2);
        assert!(
            feed_framed_events(head, &mut decoder, &mut resume)
                .expect("the partial line is buffered")
                .is_empty(),
            "a partial refusal line yields no events"
        );
        let error = feed_framed_events(tail, &mut decoder, &mut resume)
            .expect_err("the completed line is the daemon's refusal");
        match error {
            CliError::Protocol(error) => assert_eq!(error.code, "session_not_running"),
            other => panic!("expected the typed refusal, got {other:?}"),
        }

        // A stream that starts with `{` and never ends its line is not a
        // refusal and must not grow without bound.
        let mut decoder = Some(FramedDecoder::new());
        let mut resume = FramedResume::default();
        let flood = vec![b'{'; MAX_REFUSAL_LINE_BYTES + 1];
        let error = feed_framed_events(&flood, &mut decoder, &mut resume)
            .expect_err("an unbounded line fails");
        assert!(
            format!("{error:?}").contains("refusal line exceeds"),
            "the bound is reported: {error:?}"
        );
    }

    fn snapshot_frame(
        watermark: u64,
        fragment: Option<protocol::AttachRepaintFragment>,
        payload: &[u8],
    ) -> Vec<u8> {
        let snapshot = protocol::AttachSnapshot {
            watermark: protocol::OutputOffset::new(watermark),
            dimensions: protocol::TerminalDimensions::new(80, 24).expect("dimensions"),
            cursor: protocol::TerminalCursor {
                row: 0,
                col: 0,
                visible: true,
            },
            alternate_screen: false,
            model: None,
            format_version: None,
            title: None,
            progress: None,
            visible_lines: Vec::new(),
        };
        protocol::AttachStreamFrame::with_payload(
            protocol::AttachStreamFrameKind::Snapshot {
                snapshot: Box::new(snapshot),
                fragment,
            },
            payload,
        )
        .expect("snapshot frame")
        .encode()
        .expect("encode snapshot frame")
    }

    fn runtime_frame() -> Vec<u8> {
        protocol::AttachStreamFrame::metadata(protocol::AttachStreamFrameKind::Runtime {
            runtime: protocol::SessionRuntimeIdentity::new(
                "worker-resume",
                protocol::RuntimeGeneration::new(3),
            )
            .expect("runtime identity"),
        })
        .expect("runtime frame")
        .encode()
        .expect("encode runtime frame")
    }

    /// A multi-fragment repaint records the watermark only after its last
    /// fragment; a cut inside the repaint leaves no resume point. (#2536
    /// R14, R25, review finding 3)
    #[test]
    fn a_multi_fragment_repaint_records_the_watermark_at_its_end() {
        let mut decoder = Some(FramedDecoder::new());
        let mut resume = FramedResume::default();
        let runtime = runtime_frame();
        let events = feed_framed_events(&runtime, &mut decoder, &mut resume).expect("runtime");
        assert!(matches!(events[0], FramedEvent::Runtime(_)));

        // First fragment of a 6-byte repaint: not complete, no resume point.
        let first = snapshot_frame(
            100,
            Some(protocol::AttachRepaintFragment {
                offset: 0,
                total_bytes: 6,
            }),
            b"\x1b[2J",
        );
        let events = feed_framed_events(&first, &mut decoder, &mut resume).expect("fragment 1");
        let FramedEvent::Repaint {
            payload,
            watermark,
            complete: false,
            ..
        } = &events[0]
        else {
            panic!(
                "expected an incomplete repaint fragment, got {:?}",
                events[0]
            );
        };
        assert_eq!(payload, b"\x1b[2J");
        assert_eq!(*watermark, protocol::OutputOffset::new(100));
        // The read loop applies the fragment but records no resume point yet,
        // and clears any earlier one: a cut here must not resume.
        resume.last_offset = None;
        assert!(
            resume.resume_point().is_none(),
            "mid-repaint there is no resume point"
        );

        // Last fragment completes the repaint: the watermark becomes the point.
        let last = snapshot_frame(
            100,
            Some(protocol::AttachRepaintFragment {
                offset: 3,
                total_bytes: 6,
            }),
            b"abc",
        );
        let events = feed_framed_events(&last, &mut decoder, &mut resume).expect("fragment 2");
        let FramedEvent::Repaint {
            complete: true,
            watermark,
            ..
        } = &events[0]
        else {
            panic!("expected a complete repaint fragment, got {:?}", events[0]);
        };
        resume.last_offset = Some(*watermark);
        let point = resume
            .resume_point()
            .expect("resume point after the full repaint");
        assert_eq!(point.after_offset(), protocol::OutputOffset::new(100));
    }

    /// A connection cut inside an output frame keeps the previous resume
    /// point: the incomplete frame is buffered, never applied. (#2536 R15)
    #[test]
    fn a_cut_frame_keeps_the_previous_resume_point() {
        let mut decoder = Some(FramedDecoder::new());
        let mut resume = FramedResume::default();
        let runtime = runtime_frame();
        feed_framed_events(&runtime, &mut decoder, &mut resume).expect("runtime");
        let output = protocol::AttachStreamFrame::with_payload(
            protocol::AttachStreamFrameKind::Output {
                offset: protocol::OutputOffset::new(10),
            },
            b"hello",
        )
        .expect("output frame")
        .encode()
        .expect("encode");
        let events = feed_framed_events(&output, &mut decoder, &mut resume).expect("full frame");
        let FramedEvent::Bytes {
            next: Some(next), ..
        } = events[0]
        else {
            panic!("expected applied bytes");
        };
        resume.last_offset = Some(next);
        assert_eq!(resume.last_offset, Some(protocol::OutputOffset::new(15)));

        // The next frame arrives cut inside its payload: no event, the point
        // stays at the previous frame end.
        let bigger = protocol::AttachStreamFrame::with_payload(
            protocol::AttachStreamFrameKind::Output {
                offset: protocol::OutputOffset::new(15),
            },
            b"world!",
        )
        .expect("output frame")
        .encode()
        .expect("encode");
        let cut = &bigger[..bigger.len() - 3];
        let events = feed_framed_events(cut, &mut decoder, &mut resume).expect("cut frame");
        assert!(events.is_empty(), "a cut frame decodes to nothing");
        assert_eq!(
            resume.resume_point().map(|point| point.after_offset()),
            Some(protocol::OutputOffset::new(15)),
            "the resume point stays at the previous frame end"
        );
        // The tail completes the frame and advances the point.
        let events = feed_framed_events(&bigger[bigger.len() - 3..], &mut decoder, &mut resume)
            .expect("tail");
        let FramedEvent::Bytes {
            next: Some(next), ..
        } = events[0]
        else {
            panic!("expected applied bytes");
        };
        assert_eq!(next, protocol::OutputOffset::new(21));
    }

    /// A frame kind a newer daemon added decodes tolerantly to `Unknown`, is
    /// ignored whole, and later frames still apply. (#2536 R24, review
    /// finding 4)
    #[test]
    fn an_unknown_frame_kind_is_ignored_whole() {
        let mut decoder = Some(FramedDecoder::new());
        let mut resume = FramedResume::default();
        let runtime = runtime_frame();
        feed_framed_events(&runtime, &mut decoder, &mut resume).expect("runtime");

        // A future frame kind with a payload this build does not know.
        let mut unknown_document =
            br#"{"kind":"rewrite-all","offset":"30","bytes":"eHl6"}"#.to_vec();
        let mut unknown = u32::try_from(unknown_document.len())
            .expect("length")
            .to_be_bytes()
            .to_vec();
        unknown.append(&mut unknown_document);

        let output = protocol::AttachStreamFrame::with_payload(
            protocol::AttachStreamFrameKind::Output {
                offset: protocol::OutputOffset::new(30),
            },
            b"after",
        )
        .expect("output frame")
        .encode()
        .expect("encode");

        let mut stream = unknown;
        stream.extend_from_slice(&output);
        let events = feed_framed_events(&stream, &mut decoder, &mut resume).expect("mixed stream");
        assert_eq!(events.len(), 1, "the unknown frame produced no event");
        let FramedEvent::Bytes {
            payload,
            next: Some(next),
        } = &events[0]
        else {
            panic!(
                "expected the later output frame to apply, got {:?}",
                events[0]
            );
        };
        assert_eq!(payload, b"after");
        assert_eq!(*next, protocol::OutputOffset::new(35));
        // Plain strict decode still refuses the unknown kind.
        let document = br#"{"kind":"rewrite-all","offset":"30","bytes":"eHl6"}"#;
        assert!(
            protocol::AttachStreamFrame::decode_document(document).is_err(),
            "plain decode stays strict"
        );
    }

    #[test]
    fn bracketed_paste_never_reaches_the_menu() {
        let mut state = MenuState::open_root();
        let mut decoder = MenuInputDecoder::new();

        let outcome =
            handle_menu_input_chunk_with_decoder(&mut state, &mut decoder, b"\x1b[200~ty\x1b[201~");

        assert_eq!(state, MenuState::open_root());
        assert!(outcome.effects.is_empty());
        assert!(!decoder.in_paste);
    }

    #[test]
    fn bracketed_paste_split_across_reads_never_reaches_the_menu() {
        let input = b"\x1b[200~ty\x1b[201~";
        // A lone leading Escape byte is the Escape key by design, so splits
        // start after the two-byte CSI introducer.
        for split in 2..input.len() {
            let mut state = MenuState::open_root();
            let mut decoder = MenuInputDecoder::new();

            let mut effects = Vec::new();
            for chunk in [&input[..split], &input[split..]] {
                effects.extend(
                    handle_menu_input_chunk_with_decoder(&mut state, &mut decoder, chunk).effects,
                );
            }

            assert_eq!(state, MenuState::open_root(), "split={split}");
            assert!(effects.is_empty(), "split={split}");
            assert!(!decoder.in_paste, "split={split}");
        }
    }

    #[test]
    fn menu_keys_work_again_after_a_paste() {
        let mut state = MenuState::open_root();
        let mut decoder = MenuInputDecoder::new();

        handle_menu_input_chunk_with_decoder(&mut state, &mut decoder, b"\x1b[200~x\x1b[201~");
        handle_menu_input_chunk_with_decoder(&mut state, &mut decoder, b"t");

        assert_eq!(state, MenuState::ConfirmRemove);
    }

    fn removed_outcome() -> MenuOutcome {
        MenuOutcome::Removed {
            worktrees_removed: 1,
            worktrees_failed: 2,
        }
    }

    #[tokio::test]
    async fn successful_remove_ends_the_attach_as_removed() {
        let mut menu_task = Some(placeholder_menu_task(
            FIRST_MENU_GENERATION,
            MenuTaskAction::Remove,
        ));
        let mut menu_state = Some(MenuState::open_root());
        let target: Target = "host-a/s-42".parse().expect("target");

        let end = handle_menu_task_result(
            Some(MenuTaskResult {
                generation: FIRST_MENU_GENERATION,
                action: MenuTaskAction::Remove,
                outcome: Ok(removed_outcome()),
            }),
            &target,
            &mut menu_task,
            &mut menu_state,
            &mut None,
            &mut None,
            &mut Vec::new(),
        )
        .await
        .expect("handle task result");

        assert_eq!(
            end,
            Some(AttachStreamEnd::SessionRemoved {
                worktrees_failed: 2
            })
        );
    }

    #[tokio::test]
    async fn failed_remove_is_shown_in_the_dialog_and_keeps_the_attach() {
        let mut menu_task = Some(placeholder_menu_task(
            FIRST_MENU_GENERATION,
            MenuTaskAction::Remove,
        ));
        let mut menu_state = Some(MenuState::Busy {
            label: "Terminating and deleting session".to_owned(),
        });
        let target: Target = "host-a/s-42".parse().expect("target");

        let end = handle_menu_task_result(
            Some(MenuTaskResult {
                generation: FIRST_MENU_GENERATION,
                action: MenuTaskAction::Remove,
                outcome: Err("unconfirmed cleanup".to_owned()),
            }),
            &target,
            &mut menu_task,
            &mut menu_state,
            &mut None,
            &mut None,
            &mut Vec::new(),
        )
        .await
        .expect("handle task result");

        assert_eq!(end, None);
        assert_eq!(
            menu_state,
            Some(MenuState::Result {
                message: "Error: unconfirmed cleanup".to_owned()
            })
        );
    }

    #[tokio::test]
    async fn stream_close_during_remove_settles_to_removed_instead_of_reconnecting() {
        let mut menu = MenuRuntime::new(true);
        menu.task = Some(MenuTask {
            generation: FIRST_MENU_GENERATION,
            action: MenuTaskAction::Remove,
            handle: tokio::spawn(async { Ok(removed_outcome()) }),
        });
        let target: Target = "host-a/s-42".parse().expect("target");

        let end = settle_stream_close(
            AttachStreamEnd::StreamClosed,
            &target,
            &mut menu,
            &mut None,
            &mut None,
            &mut Vec::new(),
        )
        .await
        .expect("settle");

        assert_eq!(
            end,
            AttachStreamEnd::SessionRemoved {
                worktrees_failed: 2
            }
        );
    }

    #[tokio::test]
    async fn stream_close_during_a_failed_remove_reports_the_failure() {
        let mut menu = MenuRuntime::new(true);
        menu.task = Some(MenuTask {
            generation: FIRST_MENU_GENERATION,
            action: MenuTaskAction::Remove,
            handle: tokio::spawn(async { Err("cleanup unconfirmed".to_owned()) }),
        });
        let target: Target = "host-a/s-42".parse().expect("target");

        let err = settle_stream_close(
            AttachStreamEnd::StreamClosed,
            &target,
            &mut menu,
            &mut None,
            &mut None,
            &mut Vec::new(),
        )
        .await
        .expect_err("a failed termination must not look like an ordinary close");

        let text = err.to_string();
        assert!(
            text.contains("remove failed") && text.contains("cleanup unconfirmed"),
            "{text}"
        );
        assert!(menu.task.is_none());
    }

    #[tokio::test]
    async fn stream_close_without_a_terminating_task_stays_a_stream_loss() {
        let mut menu = MenuRuntime::new(true);
        let target: Target = "host-a/s-42".parse().expect("target");

        let end = settle_stream_close(
            AttachStreamEnd::StreamClosed,
            &target,
            &mut menu,
            &mut None,
            &mut None,
            &mut Vec::new(),
        )
        .await
        .expect("settle");

        assert_eq!(end, AttachStreamEnd::StreamClosed);
    }

    #[tokio::test]
    async fn menu_task_result_from_abandoned_generation_resolves_reopened_busy() {
        let old_generation = FIRST_MENU_GENERATION;
        let mut menu_task = Some(placeholder_menu_task(
            old_generation,
            MenuTaskAction::NewSession,
        ));
        let mut menu_state = Some(MenuState::Busy {
            label: "Starting session".to_owned(),
        });
        let mut modal = None;
        let mut terminal = None;
        let mut stdout = Vec::new();
        let target: Target = "host-a/s-42".parse().expect("target");

        let end = handle_menu_task_result(
            Some(MenuTaskResult {
                generation: old_generation,
                action: MenuTaskAction::NewSession,
                outcome: Ok(MenuOutcome::NewSession {
                    id: "s-created".to_owned(),
                }),
            }),
            &target,
            &mut menu_task,
            &mut menu_state,
            &mut modal,
            &mut terminal,
            &mut stdout,
        )
        .await
        .expect("handle task result");

        assert_eq!(end, None);
        assert_eq!(
            menu_state,
            Some(MenuState::Result {
                message: "New session created: s-created".to_owned()
            })
        );
        assert!(
            menu_task.is_none(),
            "completed menu task must clear the slot"
        );
    }

    #[tokio::test]
    async fn closed_menu_task_failure_keeps_modal_closed_and_clears_task() {
        let generation = FIRST_MENU_GENERATION;
        let mut menu_task = Some(placeholder_menu_task(generation, MenuTaskAction::Rename));
        let mut menu_state = Some(MenuState::Closed);
        let mut modal = None;
        let mut terminal = None;
        let mut stdout = Vec::new();
        let target: Target = "host-a/s-42".parse().expect("target");

        let end = handle_menu_task_result(
            Some(MenuTaskResult {
                generation,
                action: MenuTaskAction::Rename,
                outcome: Err("rename failed".to_owned()),
            }),
            &target,
            &mut menu_task,
            &mut menu_state,
            &mut modal,
            &mut terminal,
            &mut stdout,
        )
        .await
        .expect("handle task result");

        assert_eq!(end, None);
        assert_eq!(menu_state, Some(MenuState::Closed));
        assert!(
            menu_task.is_none(),
            "failed abandoned task must clear the slot"
        );
    }

    #[tokio::test]
    async fn dismissed_termination_failure_is_shown_again_in_the_dialog() {
        for action in [MenuTaskAction::Kill, MenuTaskAction::Remove] {
            let mut menu_task = Some(placeholder_menu_task(FIRST_MENU_GENERATION, action));
            let mut menu_state = Some(MenuState::Closed);
            let target: Target = "host-a/s-42".parse().expect("target");

            let end = handle_menu_task_result(
                Some(MenuTaskResult {
                    generation: FIRST_MENU_GENERATION,
                    action,
                    outcome: Err("refused".to_owned()),
                }),
                &target,
                &mut menu_task,
                &mut menu_state,
                &mut None,
                &mut None,
                &mut Vec::new(),
            )
            .await
            .expect("handle task result");

            assert_eq!(end, None);
            assert_eq!(
                menu_state,
                Some(MenuState::Result {
                    message: "Error: refused".to_owned()
                }),
                "{action:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stream_close_with_an_unanswered_remove_reports_the_unknown_outcome() {
        let mut menu = MenuRuntime::new(true);
        menu.task = Some(MenuTask {
            generation: FIRST_MENU_GENERATION,
            action: MenuTaskAction::Remove,
            handle: tokio::spawn(std::future::pending()),
        });
        let target: Target = "host-a/s-42".parse().expect("target");

        let err = settle_stream_close(
            AttachStreamEnd::StreamClosed,
            &target,
            &mut menu,
            &mut None,
            &mut None,
            &mut Vec::new(),
        )
        .await
        .expect_err("an unanswered remove must not look like an ordinary close");

        let text = err.to_string();
        assert!(
            text.contains("remove failed") && text.contains("no reply"),
            "{text}"
        );
        assert!(menu.task.is_none());
    }

    #[tokio::test]
    async fn menu_task_result_surfaces_when_modal_is_open_but_not_busy() {
        let generation = FIRST_MENU_GENERATION;
        let mut menu_task = Some(placeholder_menu_task(generation, MenuTaskAction::Rename));
        let mut menu_state = Some(MenuState::open_root());
        let mut modal = None;
        let mut terminal = None;
        let mut stdout = Vec::new();
        let target: Target = "host-a/s-42".parse().expect("target");

        let end = handle_menu_task_result(
            Some(MenuTaskResult {
                generation,
                action: MenuTaskAction::Rename,
                outcome: Ok(MenuOutcome::Renamed {
                    name: Some("renamed".to_owned()),
                }),
            }),
            &target,
            &mut menu_task,
            &mut menu_state,
            &mut modal,
            &mut terminal,
            &mut stdout,
        )
        .await
        .expect("handle task result");

        assert_eq!(end, None);
        assert_eq!(
            menu_state,
            Some(MenuState::Result {
                message: "Session renamed: renamed".to_owned()
            })
        );
        assert!(
            menu_task.is_none(),
            "completed menu task must clear the slot"
        );
    }

    #[test]
    fn menu_new_session_request_reuses_source_worktree_and_agent() {
        let target: Target = "host-a/s-42".parse().expect("target");
        let source: SessionInfo = serde_json::from_value(json!({
            "id": "s-42",
            "external": false,
            "agent": "claude",
            "agent_base": "claude",
            "cwd": "/work/tree",
            "pid": 4242,
            "cols": 120,
            "rows": 39,
            "state": "running",
            "state_source": "process",
            "created_at": "2026-07-07T00:00:00Z",
            "updated_at": "2026-07-07T00:00:00Z"
        }))
        .expect("session info");

        let request = build_menu_new_session_request(&target, &source, 100, 30).expect("request");

        assert_request(
            &request,
            method::SESSION_NEW,
            json!({
                "agent": "claude",
                "cwd": "/work/tree",
                "cols": 100,
                "rows": 30
            }),
        );
    }

    /// Daemon-side duration of a menu stop or remove, above the 5 s default
    /// response timeout of a shared connection.
    const SLOW_MENU_ACTION: Duration = Duration::from_secs(6);

    #[tokio::test(start_paused = true)]
    async fn menu_stop_and_remove_wait_on_a_dedicated_budget() {
        use pohunek_test_support::time::AutoAdvanceInhibitor;

        let removed = json!({
            "removed": true,
            "stopped": true,
            "worktrees_removed": 1,
            "worktrees_failed": 2
        });
        let cases = [
            (
                MenuTaskAction::Kill,
                MenuTaskArgs::Kill,
                method::SESSION_STOP,
                json!({"stopped": true}),
                MenuOutcome::Killed,
            ),
            (
                MenuTaskAction::Remove,
                MenuTaskArgs::Remove,
                method::SESSION_REMOVE,
                removed,
                removed_outcome(),
            ),
        ];
        let inhibitor = AutoAdvanceInhibitor::new();
        for (action, args, expected_method, result, expected_outcome) in cases {
            let mut daemon = crate::test_daemon::HeldDaemon::start(result);
            let control = AttachControlContext {
                host: PinnedHost::local(),
                paths: daemon.paths.clone(),
                target: "local/s-42".parse().expect("target"),
            };
            let task = spawn_menu_task(FIRST_MENU_GENERATION, action, &control, args);

            let received = daemon.request().await;
            assert_eq!(received.request.method(), expected_method);
            assert!(
                !received.on_shared_connection,
                "{expected_method} must not use the shared 5 s connection"
            );
            tokio::time::advance(SLOW_MENU_ACTION).await;
            daemon.release();

            let outcome = task.handle.await.expect("menu task");
            assert_eq!(outcome, Ok(expected_outcome), "{expected_method}");
        }
        inhibitor.release().await;
    }

    #[tokio::test]
    async fn attach_modal_buffers_and_replays_agent_output() {
        let mut modal = Some(ModalState {
            compositor: Compositor::new(80, 24),
            snapshot: AttachStatusSnapshot::unknown("local", "s-42"),
            pending_output: Vec::new(),
            active: false,
        });
        let mut stdout = Vec::new();
        let mut menu = MenuRuntime::new(true);

        handle_socket_output(b"before", &mut stdout, &mut modal, &mut menu)
            .await
            .expect("forward passthrough output");
        assert_eq!(stdout, b"before");

        {
            let state = modal.as_mut().expect("modal state");
            state
                .compositor
                .set_overlay(MenuState::open_root().to_overlay_frame());
            open_modal(&mut stdout, Some(state))
                .await
                .expect("open modal");
        };
        stdout.clear();

        let during = b"\x1b[?1049h\x1b[2;20r\x1b[?1006hduring";
        handle_socket_output(during, &mut stdout, &mut modal, &mut menu)
            .await
            .expect("buffer modal output");
        assert!(
            stdout.is_empty(),
            "agent output must stay hidden during modal"
        );

        let state = modal.as_mut().expect("modal state");
        close_modal(&mut stdout, Some(state))
            .await
            .expect("close modal");
        assert!(
            stdout.ends_with(during),
            "buffered screen, margin, and mouse modes must replay byte-for-byte"
        );
        assert!(state.pending_output.is_empty());
        assert!(!state.active);
    }

    #[tokio::test]
    async fn unexpected_attach_eof_emits_terminal_mode_cleanup() {
        let mut stdout = Vec::new();
        let mut modal = None;
        let mut menu = MenuRuntime::new(false);
        let mut output = TerminalOutputGuard::new(true);

        let end = handle_socket_output(&[], &mut stdout, &mut modal, &mut menu)
            .await
            .expect("handle attach EOF");
        assert_eq!(end, Some(AttachStreamEnd::StreamClosed));
        output
            .restore(&mut stdout)
            .await
            .expect("restore terminal modes");

        assert_eq!(stdout, ATTACH_TERMINAL_MODE_CLEANUP);
        for disabled_mode in [
            b"\x1b[?1003l".as_slice(),
            b"\x1b[?1006l".as_slice(),
            b"\x1b[?1004l".as_slice(),
            b"\x1b[?2004l".as_slice(),
            b"\x1b[?1049l".as_slice(),
        ] {
            assert!(
                stdout
                    .windows(disabled_mode.len())
                    .any(|window| window == disabled_mode),
                "cleanup must contain {disabled_mode:?}"
            );
        }
    }

    #[tokio::test]
    async fn manual_detach_cleanup_follows_buffered_modal_output() {
        let mut stdout = Vec::new();
        let mut modal = ModalState {
            compositor: Compositor::new(80, 24),
            snapshot: AttachStatusSnapshot::unknown("local", "s-42"),
            pending_output: b"\x1b[?1003h\x1b[?1049hbuffered".to_vec(),
            active: true,
        };
        let mut output = TerminalOutputGuard::new(true);

        close_modal(&mut stdout, Some(&mut modal))
            .await
            .expect("replay modal output");
        output
            .restore(&mut stdout)
            .await
            .expect("restore after detach");

        assert!(
            stdout.ends_with(ATTACH_TERMINAL_MODE_CLEANUP),
            "terminal cleanup must follow buffered mode-enabling output"
        );
    }

    #[tokio::test]
    async fn non_tty_output_guard_emits_no_cleanup() {
        let mut stdout = Vec::new();
        let mut output = TerminalOutputGuard::new(false);

        output.restore(&mut stdout).await.expect("non-TTY no-op");

        assert!(stdout.is_empty());
    }

    #[tokio::test]
    async fn attach_modal_buffer_cap_resumes_passthrough_without_dropping_input() {
        let mut modal = Some(ModalState {
            compositor: Compositor::new(80, 24),
            snapshot: AttachStatusSnapshot::unknown("local", "s-42"),
            pending_output: Vec::new(),
            active: false,
        });
        let mut stdout = Vec::new();
        let mut menu = MenuRuntime::new(true);
        *menu.state.as_mut().expect("menu state") = MenuState::open_root();
        {
            let state = modal.as_mut().expect("modal state");
            state
                .compositor
                .set_overlay(MenuState::open_root().to_overlay_frame());
            open_modal(&mut stdout, Some(state))
                .await
                .expect("open modal");
            state.pending_output.resize(MAX_MODAL_BUFFER_BYTES, b'x');
        };
        stdout.clear();

        handle_socket_output(b"latest", &mut stdout, &mut modal, &mut menu)
            .await
            .expect("resume passthrough at buffer cap");

        assert!(stdout.ends_with(b"latest"));
        assert_eq!(menu.state, Some(MenuState::Closed));
        let state = modal.as_ref().expect("modal state");
        assert!(!state.active);
        assert!(state.pending_output.is_empty());
    }

    #[test]
    fn attach_status_snapshot_updates_from_inspect_and_event_payloads() {
        let mut snapshot = AttachStatusSnapshot::unknown("local", "s-42");

        snapshot.update_from_session_value(&json!({
            "id": "s-42",
            "name": "review branch",
            "agent": "claude",
            "active_agent": "codex",
            "state": "running",
            "activity": "working",
            "project_id": "p-abc123",
            "project_label": "ui"
        }));
        assert!(
            render_dialog_header(&snapshot).contains(&"project: ui".to_owned()),
            "header should include the project label"
        );
        assert_eq!(snapshot.agent, "claude->codex");
        assert_eq!(snapshot.state, "running");
        assert_eq!(snapshot.activity, "working");

        snapshot.update_from_event_value(&json!({
            "event": "agent_state",
            "session_id": "s-42",
            "activity": "blocked"
        }));
        assert_eq!(snapshot.activity, "blocked");

        snapshot.update_from_event_value(&json!({
            "event": "session_updated",
            "session": {
                "id": "s-42",
                "agent": "shell",
                "active_agent": "claude",
                "state": "done"
            }
        }));
        assert_eq!(snapshot.agent, "shell->claude");
        assert_eq!(snapshot.state, "done");
        assert_eq!(snapshot.activity, "blocked");

        snapshot.update_from_event_value(&json!({
            "event": "agent_state",
            "session_id": "s-99",
            "activity": "idle"
        }));
        assert_eq!(snapshot.activity, "blocked");
    }
}
