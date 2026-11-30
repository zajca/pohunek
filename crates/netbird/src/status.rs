//! Parsing of `netbird status --json` and the subprocess that produces it.
//!
//! `NetBird`'s JSON output drifts across versions. Two shapes appear in the wild
//! and the types here tolerate both:
//!
//! - Shape A (current source: `OutputOverview` / `PeerStateDetailOutput`): the
//!   self IP is a root-level `netbirdIp` (no CIDR mask), peers live under
//!   `peers.details`, and each peer uses `status` / `connectionType`.
//! - Shape B (legacy/docs): the self IP is `localPeerState.IP` (which may carry
//!   a CIDR mask), `peers` is a bare array, and each peer uses
//!   `connectionStatus` / `connType`.
//!
//! Defensive parsing rules: unknown fields are ignored, all fields are
//! optional and default, and the parser never panics on real-world drift.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use pohunek_platform::bounded_command::BoundedError;
use pohunek_platform::shell_env::{
    fallback_search_path, resolve_executable, resolve_executable_in_path_value,
    untrusted_candidate, ExecutableError, SearchPathError, DARWIN_FALLBACK_DIRECTORIES,
};
use serde::de::Deserializer;
use serde::Deserialize;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use tokio::sync::Semaphore;

use crate::{is_netbird_ip, parse_addr_strip_cidr};

/// Subcommand and flag used to ask `NetBird` for machine-readable status.
const NETBIRD_STATUS_ARGS: [&str; 2] = ["status", "--json"];
/// Program name of the `NetBird` CLI, resolved with the shared
/// trusted-executable policy: first against the process `PATH`, then (macOS
/// only) in the fixed install directories. A Finder-launched app carries a
/// minimal `PATH` that omits the Homebrew and package-installer prefixes.
const NETBIRD_PROGRAM: &str = "netbird";
/// Maximum number of bytes of captured CLI output to surface in an error
/// message. Bounds the size of a [`NetbirdError::StateUnavailable`] detail so a
/// misbehaving CLI cannot flood logs or the agent context.
const MAX_ERROR_DETAIL_BYTES: usize = 512;

/// Errors raised while reading or interpreting `NetBird`'s local state.
#[derive(Debug, thiserror::Error)]
pub enum NetbirdError {
    /// No executable `netbird` that the shared trusted-executable policy accepts
    /// was found. `refused` names the candidate that was found and failed a
    /// check, when there was one.
    #[error("{}", .refused.as_deref().unwrap_or("the `netbird` CLI was not found on PATH"))]
    CliMissing {
        /// The refused candidate and the check it failed.
        refused: Option<String>,
    },
    /// `NetBird` is installed but its local state could not be read (daemon down,
    /// not logged in, or a non-zero exit). Carries a short, bounded detail.
    #[error("NetBird local state is unavailable: {0}")]
    StateUnavailable(String),
    /// `NetBird` answered with its owner-restricted overview: this account does
    /// not own the active `NetBird` profile, so no peers and no own address are
    /// reported (`NetBird` 0.83 and later).
    #[error("NetBird detailed status is restricted to the owner of the NetBird connection (daemon status: {daemon_status})")]
    DetailRestricted {
        /// The daemon status the overview reports.
        daemon_status: String,
    },
    /// The `netbird status --json` output could not be parsed.
    #[error("failed to parse `netbird status --json`: {0}")]
    Parse(String),
    /// The requested host name did not match any `NetBird` peer.
    #[error("host '{0}' was not found among NetBird peers")]
    HostUnknown(String),
    /// The selector matched more than one current peer.
    #[error("host '{host}' is ambiguous among NetBird peers")]
    HostAmbiguous {
        /// The selector that matched several hosts.
        host: String,
        /// The hosts it matched.
        candidates: Vec<overlay::CandidateIdentity>,
    },
}

/// Management state (root `management` of shape A); only the URL is parsed.
/// Unknown keys are ignored, as everywhere in this file.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
struct ManagementState {
    /// The configured management URL, when reported.
    url: Option<String>,
}

/// This host's local peer state (shape B: `localPeerState`).
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct LocalPeerState {
    /// This host's `NetBird` IP. The wire key is uppercase `IP`; a lowercase
    /// `ip` alias is accepted defensively. May carry a CIDR mask.
    #[serde(rename = "IP", alias = "ip")]
    ip: Option<String>,
    /// This host's fully qualified `NetBird` name, when present.
    fqdn: Option<String>,
}

/// A single `NetBird` peer (another host on the mesh).
///
/// Field names are stable across both documented shapes; serde attributes
/// capture the differing wire keys. Unknown per-peer keys are ignored.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Peer {
    /// Stable provider identity. Current status uses publicKey; legacy status
    /// may use pubKey.
    #[serde(rename = "publicKey", alias = "pubKey")]
    pub public_key: Option<String>,
    /// The peer's fully qualified `NetBird` name (e.g. `host-b.netbird.cloud`).
    pub fqdn: Option<String>,
    /// The peer's `NetBird` IP as a string (wire key `netbirdIp` in both shapes).
    pub netbird_ip: Option<String>,
    /// Connection state. Shape A spells this `status`; shape B spells it
    /// `connectionStatus`. The rust field is named `connection_status` and
    /// renamed to `status` (shape A) with an alias for shape B.
    #[serde(rename = "status", alias = "connectionStatus")]
    pub connection_status: Option<String>,
    /// Connection type (e.g. `P2P`, `Relayed`). Shape A spells this
    /// `connectionType`; shape B spells it `connType`.
    #[serde(rename = "connectionType", alias = "connType")]
    pub connection_type: Option<String>,
    /// When the provider last reported this peer's state. Shape A spells this
    /// `lastStatusUpdate`; shape B spells it `lastSeen`. It bounds how long a
    /// `Connecting` peer may stay that way before a caller fails fast.
    #[serde(rename = "lastStatusUpdate", alias = "lastSeen")]
    pub last_status_update: Option<String>,
}

impl Peer {
    /// Return the non-empty stable provider identity.
    #[must_use]
    pub fn peer_id(&self) -> Option<&str> {
        self.public_key.as_deref().filter(|value| !value.is_empty())
    }

    /// The provider's connection state as it spells it, when reported.
    #[must_use]
    pub fn connection_status(&self) -> Option<&str> {
        self.connection_status
            .as_deref()
            .filter(|value| !value.is_empty())
    }

    /// True when this peer's connection status equals `"Connected"`
    /// (case-insensitive). Absent status is treated as not connected.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.connection_status
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("Connected"))
    }

    /// When the provider last reported this peer's state, parsed from RFC 3339.
    ///
    /// A timestamp the provider does not report, or one this parser does not
    /// understand, is `None`; callers must then keep today's behaviour instead
    /// of guessing how long a state has lasted.
    #[must_use]
    pub fn last_status_update_time(&self) -> Option<SystemTime> {
        self.last_status_update.as_deref().and_then(parse_timestamp)
    }

    /// The peer's `NetBird` IP, parsed and with any CIDR mask stripped.
    ///
    /// Lenient: returns whatever parses as an [`std::net::IpAddr`] (the range
    /// check is left to callers such as [`resolve_host`](crate::resolve_host)),
    /// or `None` if absent/unparseable.
    #[must_use]
    pub fn ip(&self) -> Option<std::net::IpAddr> {
        self.netbird_ip.as_deref().and_then(parse_addr_strip_cidr)
    }
}

/// A flat list of peers tolerant of both `NetBird` shapes.
///
/// Shape A nests peers under `{ "details": [...] }`; shape B is a bare array.
/// This newtype deserializes from either via an untagged representation and
/// always yields a flat `Vec<Peer>` (empty when absent).
#[derive(Debug, Clone, Default)]
struct PeersField(Vec<Peer>);

/// Internal untagged representation distinguishing the two `peers` encodings.
#[derive(Deserialize)]
#[serde(untagged)]
enum PeersRepr {
    /// Shape B: `peers` is a bare array of peer objects.
    List(Vec<Peer>),
    /// Shape A: `peers` is an object whose `details` holds the array. Other
    /// sibling keys (`connected`, `total`, ...) are ignored. `details` may be
    /// `null` when there are no peers: `NetBird` marshals a nil slice as
    /// `null`, so a connected owner with zero peers prints `"details":null`.
    Object {
        #[serde(default)]
        details: Option<Vec<Peer>>,
    },
}

impl<'de> Deserialize<'de> for PeersField {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        // `null` (or an absent value routed here) collapses to an empty list so
        // the struct-level default and an explicit `"peers": null` agree.
        let repr = Option::<PeersRepr>::deserialize(deserializer)?;
        Ok(match repr {
            None => PeersField(Vec::new()),
            Some(PeersRepr::List(peers)) => PeersField(peers),
            Some(PeersRepr::Object { details }) => PeersField(details.unwrap_or_default()),
        })
    }
}

/// A parsed `netbird status --json` snapshot.
///
/// Construct via [`parse_status`] or [`run_status`]. All fields are optional
/// and default; the accessors paper over the two `NetBird` shapes.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct NetbirdStatus {
    /// Shape A self IP: root-level `netbirdIp` (no CIDR mask).
    netbird_ip: Option<String>,
    /// This host's `NetBird` public key (root `publicKey` of shape A).
    public_key: Option<String>,
    /// Management state (root `management` of shape A).
    management: Option<ManagementState>,
    /// Shape B self IP source: `localPeerState` (the `IP` may carry a mask).
    local_peer_state: Option<LocalPeerState>,
    /// `NetBird` daemon version string, when reported.
    daemon_version: Option<String>,
    /// Daemon/root status string. Shape A reports `daemonStatus`; shape B
    /// reports a root `status`, captured via the alias.
    #[serde(alias = "status")]
    daemon_status: Option<String>,
    /// This host's fully qualified `NetBird` name, when present at the root.
    fqdn: Option<String>,
    /// Peers across both shapes, flattened to a single list.
    peers: PeersField,
}

impl NetbirdStatus {
    /// This host's `NetBird` IP with any CIDR mask stripped.
    ///
    /// Tries the shape A root `netbirdIp` first, then the shape B
    /// `localPeerState.IP`. The result is validated to parse as an
    /// [`std::net::IpAddr`] inside `100.64.0.0/10`; returns `None` if absent or
    /// outside the `NetBird` range (fail closed for the bind-address path).
    #[must_use]
    pub fn self_netbird_ip(&self) -> Option<std::net::IpAddr> {
        let candidate = self
            .netbird_ip
            .as_deref()
            .or_else(|| self.local_peer_state.as_ref().and_then(|s| s.ip.as_deref()));
        candidate
            .and_then(parse_addr_strip_cidr)
            .filter(|ip| is_netbird_ip(*ip))
    }

    /// All peers, flattened across both `NetBird` shapes.
    #[must_use]
    pub fn peers(&self) -> &[Peer] {
        &self.peers.0
    }

    /// Return this host's provider-qualified name, when available.
    #[must_use]
    pub fn self_fqdn(&self) -> Option<&str> {
        self.fqdn.as_deref().or_else(|| {
            self.local_peer_state
                .as_ref()
                .and_then(|state| state.fqdn.as_deref())
        })
    }

    /// The daemon/root status string, if present (for doctor messaging).
    #[must_use]
    pub fn status_text(&self) -> Option<&str> {
        self.daemon_status.as_deref()
    }

    /// True when the snapshot is the owner-restricted overview `NetBird` 0.83
    /// and later prints for a caller that does not own the active profile
    /// (root, the profile owner, or everyone with
    /// `NB_DISABLE_PROFILE_OWNERSHIP` get the full status instead): the
    /// overview reports a daemon status but no peers, no shape B local state,
    /// and a present-but-empty `management.url`, `netbirdIp`, `publicKey`,
    /// with no `fqdn`. A lone `"details": null` is not a restriction signal:
    /// a connected owner with zero peers prints one too.
    #[must_use]
    pub fn is_detail_restricted(&self) -> bool {
        let has_daemon_status = self
            .daemon_status
            .as_deref()
            .is_some_and(|status| !status.trim().is_empty());
        let empty = |value: &Option<String>| {
            value
                .as_deref()
                .is_some_and(|value| value.trim().is_empty())
        };
        has_daemon_status
            && self.local_peer_state.is_none()
            && self.peers().is_empty()
            && empty(&self.netbird_ip)
            && empty(&self.public_key)
            && self
                .management
                .as_ref()
                .is_some_and(|management| empty(&management.url))
            && self
                .fqdn
                .as_deref()
                .is_none_or(|fqdn| fqdn.trim().is_empty())
    }
}

/// Parse the JSON text of `netbird status --json` into a [`NetbirdStatus`].
///
/// Pure and fixture-tested. Never panics on malformed input.
///
/// # Errors
///
/// Returns [`NetbirdError::Parse`] when `json` is not valid `netbird status`
/// output.
pub fn parse_status(json: &str) -> Result<NetbirdStatus, NetbirdError> {
    serde_json::from_str(json).map_err(|e| NetbirdError::Parse(e.to_string()))
}

/// Run `netbird status --json` (resolved on `PATH`) and parse it.
///
/// The program is the first trusted `netbird` on the process `PATH` or, on
/// macOS, in the trusted fixed install directories, and that absolute path is
/// what runs, so the kernel does no second `PATH` search.
///
/// Errors:
/// - [`NetbirdError::CliMissing`] when no trusted `netbird` is found.
/// - [`NetbirdError::StateUnavailable`] on a non-zero exit (daemon down / not
///   logged in), carrying a short trimmed detail from stderr/stdout.
/// - [`NetbirdError::DetailRestricted`] when `NetBird` 0.83+ answers with its
///   owner-restricted overview instead of the full status.
/// - [`NetbirdError::Parse`] when the output is not valid status JSON.
pub fn run_status() -> Result<NetbirdStatus, NetbirdError> {
    run_status_at(&resolve_host_program()?)
}

/// Asynchronously run `netbird status --json` and parse its output.
///
/// The spawned command is killed if this future is dropped. Daemons can thus
/// stop a pending status probe during shutdown instead of waiting for an
/// unresponsive external `NetBird` CLI. A command still running after
/// `deadline` is killed and reaped, and the call fails.
///
/// # Errors
///
/// Returns the same errors as [`run_status`], and
/// [`NetbirdError::StateUnavailable`] when the command outlasts `deadline`.
pub async fn run_status_async(deadline: Duration) -> Result<NetbirdStatus, NetbirdError> {
    run_status_async_resolving(
        &LOOKUP_GATE,
        resolve_host_program,
        deadline,
        ProbeRunner::Supervised,
    )
    .await
}

/// Like [`run_status_async`], but the probe runs as a direct child.
///
/// The CLI's read paths use this so one invocation costs one probe without a
/// shell in between. The deadline and drop paths still kill the probe's process
/// group; only the shell supervisor's abrupt-caller-death watchdog is missing
/// (see [`pohunek_platform::bounded_command::run_bounded_direct`]). Callers with
/// an unbounded lifetime keep the supervised form.
pub async fn run_status_async_direct(deadline: Duration) -> Result<NetbirdStatus, NetbirdError> {
    run_status_async_resolving(
        &LOOKUP_GATE,
        resolve_host_program,
        deadline,
        ProbeRunner::Direct,
    )
    .await
}

/// How the status probe is spawned.
#[derive(Copy, Clone)]
pub(crate) enum ProbeRunner {
    /// Through the `/bin/sh` supervisor, which outlives an abrupt caller death
    /// and ends the probe then.
    Supervised,
    /// As a direct child of this process.
    Direct,
}

/// Admits one lookup thread at a time.
///
/// A lookup stuck in a filesystem call cannot be cancelled, so at most one such
/// thread exists. Later callers wait for the permit, cancellably and without a
/// thread of their own, and proceed as soon as the earlier lookup ends.
static LOOKUP_GATE: Semaphore = Semaphore::const_new(1);

/// Resolves the program on a dedicated thread, then runs it.
///
/// The lookup stats and opens files along every `PATH` entry, so a stalled
/// filesystem must not hold the caller's task. The future stays cancellable
/// while it waits for the gate and while the lookup runs, and an abandoned
/// lookup finishes on its own thread: unlike a Tokio blocking-pool task, it
/// never delays the runtime's shutdown.
async fn run_status_async_resolving<R>(
    gate: &'static Semaphore,
    resolve: R,
    deadline: Duration,
    runner: ProbeRunner,
) -> Result<NetbirdStatus, NetbirdError>
where
    R: FnOnce() -> Result<PathBuf, NetbirdError> + Send + 'static,
{
    let permit = gate.acquire().await.map_err(|_closed| {
        NetbirdError::StateUnavailable("the netbird lookup gate is closed".to_owned())
    })?;
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("netbird-lookup".to_owned())
        .spawn(move || {
            // The permit is released when the lookup ends, even after the
            // caller stopped waiting.
            let _permit = permit;
            // The receiver is gone when the caller's future was dropped.
            let _ = sender.send(resolve());
        })
        .map_err(|err| {
            NetbirdError::StateUnavailable(format!("cannot start the netbird lookup: {err}"))
        })?;
    let program = receiver.await.map_err(|_closed| {
        NetbirdError::StateUnavailable("the netbird lookup ended without a result".to_owned())
    })??;
    run_status_async_at(&program, deadline, runner).await
}

/// Resolves the `netbird` CLI for this host's environment.
fn resolve_host_program() -> Result<PathBuf, NetbirdError> {
    let fallback: &[&str] = if cfg!(target_os = "macos") {
        DARWIN_FALLBACK_DIRECTORIES
    } else {
        &[]
    };
    let home = std::env::var_os("HOME").map(PathBuf::from);
    resolve_program(
        std::env::var_os("PATH").as_deref(),
        fallback,
        home.as_deref(),
    )
}

/// Resolves the `netbird` CLI against a raw `PATH` value, then against the
/// trusted directories of `fallback` (`~/` entries expand against `home`).
fn resolve_program(
    path: Option<&OsStr>,
    fallback: &[&str],
    home: Option<&Path>,
) -> Result<PathBuf, NetbirdError> {
    let program = OsStr::new(NETBIRD_PROGRAM);
    let path_refusal = match resolve_executable_in_path_value(program, path) {
        Ok(found) => return Ok(found),
        Err(error) => refused_detail(&error),
    };
    let (search, dropped) = match fallback_search_path(fallback, home) {
        Ok(sanitized) => (Some(sanitized.path), sanitized.untrusted),
        Err(SearchPathError::AllUntrusted { untrusted }) => (None, untrusted),
        Err(_unresolved) => (None, Vec::new()),
    };
    let dropped_detail = untrusted_candidate(program, &dropped);
    let Some(search) = search else {
        return Err(NetbirdError::CliMissing {
            refused: path_refusal.or(dropped_detail),
        });
    };
    resolve_executable(program, &search).map_err(|error| NetbirdError::CliMissing {
        refused: path_refusal
            .or_else(|| refused_detail(&error))
            .or(dropped_detail),
    })
}

/// The detail of a candidate that was found and refused, if `error` names one.
fn refused_detail(error: &ExecutableError) -> Option<String> {
    matches!(error, ExecutableError::Refused { .. }).then(|| error.to_string())
}

async fn run_status_async_at(
    program: &Path,
    deadline: Duration,
    runner: ProbeRunner,
) -> Result<NetbirdStatus, NetbirdError> {
    let bounded = match runner {
        ProbeRunner::Supervised => {
            pohunek_platform::bounded_command::run_bounded(program, &NETBIRD_STATUS_ARGS, deadline)
                .await
        }
        ProbeRunner::Direct => {
            pohunek_platform::bounded_command::run_bounded_direct(
                program,
                &NETBIRD_STATUS_ARGS,
                deadline,
            )
            .await
        }
    };
    let output = bounded.map_err(|err| match err {
        BoundedError::Io(err) => command_error(program, &err),
        BoundedError::Expired(deadline) => NetbirdError::StateUnavailable(format!(
            "`netbird status` did not answer within {deadline:?}"
        )),
    })?;
    status_from_output(&output)
}

/// Parse an RFC 3339 timestamp as `NetBird` reports it.
fn parse_timestamp(value: &str) -> Option<SystemTime> {
    let parsed = OffsetDateTime::parse(value.trim(), &Rfc3339).ok()?;
    let seconds = u64::try_from(parsed.unix_timestamp()).ok()?;
    SystemTime::UNIX_EPOCH.checked_add(Duration::new(seconds, parsed.nanosecond()))
}

/// Like [`run_status`] but with an explicit program name.
///
/// Useful for tests (pass a non-existent program to deterministically hit
/// [`NetbirdError::CliMissing`]).
pub fn run_status_with_program(program: &str) -> Result<NetbirdStatus, NetbirdError> {
    run_status_at(Path::new(program))
}

fn run_status_at(program: &Path) -> Result<NetbirdStatus, NetbirdError> {
    let output = Command::new(program)
        .args(NETBIRD_STATUS_ARGS)
        .output()
        .map_err(|err| command_error(program, &err))?;

    status_from_output(&output)
}

fn command_error(program: &Path, err: &std::io::Error) -> NetbirdError {
    match err.kind() {
        std::io::ErrorKind::NotFound => NetbirdError::CliMissing { refused: None },
        _ => NetbirdError::StateUnavailable(format!(
            "failed to run `{} status`: {err}",
            program.display()
        )),
    }
}

fn status_from_output(output: &std::process::Output) -> Result<NetbirdStatus, NetbirdError> {
    if !output.status.success() {
        return Err(NetbirdError::StateUnavailable(non_zero_detail(output)));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let status = parse_status(&stdout)?;
    if status.is_detail_restricted() {
        let daemon_status = clamp(
            status.status_text().unwrap_or_default().trim(),
            MAX_ERROR_DETAIL_BYTES,
        );
        return Err(NetbirdError::DetailRestricted { daemon_status });
    }
    Ok(status)
}

/// Build a bounded, human-readable detail for a non-zero `netbird` exit.
///
/// Prefers stderr, falling back to stdout; trims whitespace and clamps the
/// length so a misbehaving CLI cannot flood the error path.
fn non_zero_detail(output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr = stderr.trim();
    let detail = if stderr.is_empty() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        stdout.trim().to_owned()
    } else {
        stderr.to_owned()
    };

    let code = output
        .status
        .code()
        .map_or_else(|| "signal".to_owned(), |c| c.to_string());

    let detail = if detail.is_empty() {
        format!("exit {code}")
    } else {
        clamp(&detail, MAX_ERROR_DETAIL_BYTES)
    };
    detail
}

/// Clamp `s` to at most `max` bytes on a char boundary, appending an ellipsis
/// marker when truncated.
fn clamp(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stalled_lookup_neither_holds_the_future_nor_the_runtime() {
        const LOOKUP_STALL: std::time::Duration = std::time::Duration::from_secs(5);
        const DEADLINE: std::time::Duration = std::time::Duration::from_millis(50);
        static GATE: Semaphore = Semaphore::const_new(1);
        let (release, stalled) = std::sync::mpsc::channel::<()>();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let started = std::time::Instant::now();
        let outcome = runtime.block_on(async {
            let status = run_status_async_resolving(
                &GATE,
                move || {
                    // Stands in for a lookup stuck in a filesystem call.
                    let _ = stalled.recv_timeout(LOOKUP_STALL);
                    Err(NetbirdError::CliMissing { refused: None })
                },
                // timing-allowed: #2629 the test-local DEADLINE arms the timer; DEFAULT_STATUS_DEADLINE is only an argument the early Err return never lets the callee reach.
                overlay::DEFAULT_STATUS_DEADLINE,
                ProbeRunner::Supervised,
            );
            tokio::time::timeout(DEADLINE, status).await
        });
        assert!(outcome.is_err(), "the caller's deadline must fire");
        // A second caller queues behind the stuck lookup and is cancellable too.
        let queued = runtime.block_on(async {
            tokio::time::timeout(
                DEADLINE,
                run_status_async_resolving(
                    &GATE,
                    || Err(NetbirdError::CliMissing { refused: None }),
                    // timing-allowed: #2629 the test-local DEADLINE arms the queued timer; DEFAULT_STATUS_DEADLINE is only an argument the early Err return never lets the callee reach.
                    overlay::DEFAULT_STATUS_DEADLINE,
                    ProbeRunner::Supervised,
                ),
            )
            .await
        });
        assert!(queued.is_err(), "the queued caller's deadline must fire");
        // Dropping the runtime must not wait for the stuck lookup.
        drop(runtime);
        assert!(
            started.elapsed() < LOOKUP_STALL,
            "shutdown waited for the lookup"
        );
        drop(release);
    }
}
