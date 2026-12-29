//! Durable retirement tracking and teardown for launchd worker jobs.
//!
//! Before `launchctl bootout` runs, the job's captured process-group members
//! (PID and same-boot start identity) and `ExitTimeOut` are written atomically
//! to `<definitions>/.<label>.retirement` (`0o600`). If the daemon exits,
//! crashes, or fails between `bootout` and finishing the group, the next
//! `retire` of the same job reads that record first, merges it with any live
//! group members still matched, finishes signalling every surviving member
//! (checking start identity immediately before every signal so a reused PID is
//! never signalled), and removes the record only once every member is confirmed
//! gone.
//!
//! A corrupt, partial, mismatched, oversized, or unsafe record fails closed
//! before `bootout` or any signal is attempted, leaving the record and job
//! definition intact for inspection.
//!
//! The module only needs a [`Launchctl`] runner, a [`TrustedDir`], and a
//! [`ProcessControl`] implementation, so it is target-neutral and exercised on
//! every host.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::future::Future;
use std::time::Duration;

use rustix::process::{Pid as NativePid, Signal};
use tokio::time::Instant;

use super::super::{Error, MAX_JOB_TIMEOUT};
use super::launchctl::{Launchctl, Status};
use super::registration::{fs_error, probe, remove_file};
use super::{run_error, status_error, Presence};
use crate::filesystem::{AtomicReplaceError, FsError, TrustedDir};
use crate::process::{Pid, ProcessIdentity, StartIdentity};

// Rust guideline compliant 2026-06-26

/// Mode of every durable retirement record; owner-only like definition files.
pub(super) const RETIREMENT_MODE: u32 = 0o600;

/// File-name suffix of a job's durable retirement record.
///
/// The record is `.<label>.retirement`: hidden and never ending in `.plist`
/// or `.replaced`, so launchd ignores it while discovery recognizes valid
/// records as pending retirements and rejects invalid ones.
const RETIREMENT_SUFFIX: &str = ".retirement";

/// Prefix of the temporary file an atomic retirement-record write uses.
///
/// Starts with `.` and never ends in `.plist`, `.replaced`, or `.retirement`,
/// so neither discovery nor a later retirement reads an interrupted write.
const TEMPORARY_PREFIX: &str = ".pohunek-launchd-retire-";

/// Random bytes in a temporary retirement-record file name.
const TEMPORARY_RANDOM_BYTES: usize = 8;

/// Format header and schema version of a durable retirement record.
const RECORD_HEADER: &str = "pohunek-launchd-retirement 1";

/// Most members accepted in one retirement record.
///
/// Matches the Darwin process-table bound used by the runtime sweep; more
/// entries cannot come from one process group and indicate corruption.
const MAX_RETIREMENT_MEMBERS: usize = 65_536;

/// Largest retirement record read back from disk.
///
/// At 65,536 members and roughly 36 bytes per line plus the header, a valid
/// record stays well under 3 MiB; 4 MiB rejects corrupt or hostile files while
/// keeping full-table capacity.
const MAX_RECORD_BYTES: usize = 4 * 1024 * 1024;

/// Extra time after a job's `ExitTimeOut` for launchd to reap it and drop the
/// label, and for `SIGKILL`ed group members to leave the process table.
///
/// launchd sends `SIGKILL` when `ExitTimeOut` expires; unregistering follows
/// within milliseconds, and the margin absorbs scheduling delays on loaded
/// hosts. Shorter margins turn a slow reap into a spurious timeout.
#[cfg_attr(
    not(target_os = "macos"),
    expect(dead_code, reason = "only the macOS backend uses production timings")
)]
pub(super) const ABSENCE_MARGIN: Duration = Duration::from_secs(5);

/// Delay between `print` or liveness probes while waiting for exit.
///
/// Each `print` probe spawns `launchctl`; 100 ms keeps a 30 s wait under 300
/// spawns while adding at most a tenth of a second to retirement.
#[cfg_attr(
    not(target_os = "macos"),
    expect(dead_code, reason = "only the macOS backend uses production timings")
)]
pub(super) const ABSENCE_POLL: Duration = Duration::from_millis(100);

/// Polling interval and post-kill reap margin for one retirement.
#[derive(Debug, Clone, Copy)]
pub(super) struct Timing {
    /// Delay between `print` and process liveness probes.
    pub(super) poll: Duration,
    /// Grace after `ExitTimeOut` or `SIGKILL` before reporting a timeout.
    pub(super) absence_margin: Duration,
}

impl Timing {
    /// Production timings matching launchd's reap behaviour.
    #[cfg_attr(
        not(target_os = "macos"),
        expect(dead_code, reason = "only the macOS backend uses production timings")
    )]
    pub(super) const PRODUCTION: Self = Self {
        poll: ABSENCE_POLL,
        absence_margin: ABSENCE_MARGIN,
    };
}

/// Process liveness and signalling boundary used during group teardown.
pub(super) trait ProcessControl {
    /// Returns whether `identity` (both PID and start identity) is still
    /// running.
    fn is_running(&self, operation: &'static str, identity: ProcessIdentity)
        -> Result<bool, Error>;

    /// Sends `signal` to `pid`; returns `Ok(false)` when the process already
    /// exited (`ESRCH`).
    fn send_signal(
        &self,
        operation: &'static str,
        pid: NativePid,
        signal: Signal,
    ) -> Result<bool, Error>;
}

/// Outcome of [`end_job`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct EndOutcome {
    /// Whether the label was loaded when `bootout` ran.
    pub(super) presence: Presence,
    /// Whether a durable retirement record existed before this attempt.
    pub(super) had_pending: bool,
}

/// Persisted state of one in-flight job retirement.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Record {
    /// `ExitTimeOut` bound captured for escalating `SIGTERM` to `SIGKILL`.
    exit_timeout: Duration,
    /// Unique captured process-group members, in stable order.
    members: Vec<ProcessIdentity>,
}

/// Classification of a durable retirement record file on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RecordCheck {
    /// The record file is absent.
    Missing,
    /// The record is a private regular file and parses for the expected label.
    Valid,
    /// The record is corrupt, mismatched, oversized, or not a private regular
    /// file.
    Rejected,
}

/// Returns the durable retirement record file name for `label`.
pub(super) fn record_name(label: &str) -> String {
    format!(".{label}{RETIREMENT_SUFFIX}")
}

/// Returns the label whose durable retirement record waits under `name`, or
/// `None` when `name` is not a retirement record name.
pub(super) fn record_label(name: &str) -> Option<&str> {
    name.strip_prefix('.')?.strip_suffix(RETIREMENT_SUFFIX)
}

/// Classifies `.<label>.retirement` without modifying it.
///
/// # Errors
///
/// Returns [`Error::Operation`] when reading fails for a reason other than
/// the file being absent or unsafe.
pub(super) fn classify_record(
    directory: &TrustedDir,
    label: &str,
    operation: &'static str,
) -> Result<RecordCheck, Error> {
    let file_name = record_name(label);
    match directory.read_file(&file_name, RETIREMENT_MODE, MAX_RECORD_BYTES) {
        Ok(bytes) => Ok(if parse_record(&bytes, label).is_ok() {
            RecordCheck::Valid
        } else {
            RecordCheck::Rejected
        }),
        Err(error) if error.io_kind() == Some(std::io::ErrorKind::NotFound) => {
            Ok(RecordCheck::Missing)
        }
        Err(
            FsError::UnsafeType { .. }
            | FsError::UnsafeOwner { .. }
            | FsError::UnsafeMode { .. }
            | FsError::UnsafeAcl { .. }
            | FsError::UnsafeLinkCount { .. }
            | FsError::FileTooLarge { .. },
        ) => Ok(RecordCheck::Rejected),
        Err(error) => Err(fs_error(operation)(error)),
    }
}

/// Returns whether a valid durable retirement record exists for `label`.
///
/// # Errors
///
/// Fails closed with [`Error::InvalidData`] for a corrupt, mismatched, or
/// oversized record, and [`Error::Operation`] for an unsafe file or I/O error.
pub(super) fn has_pending_record(
    directory: &TrustedDir,
    label: &str,
    operation: &'static str,
) -> Result<bool, Error> {
    Ok(read_record(directory, label, operation)?.is_some())
}

/// Boots `label` out and waits until `print` reports it absent.
///
/// Returns whether the label was loaded when `bootout` ran.
pub(super) async fn unload(
    launchctl: &Launchctl,
    domain: &str,
    operation: &'static str,
    label: &str,
    exit_timeout: Duration,
    timing: Timing,
) -> Result<Presence, Error> {
    let target = format!("{domain}/{label}");
    // `bootout` waits for the job to exit, which launchd bounds by
    // `ExitTimeOut` before it sends `SIGKILL`.
    let completion = launchctl
        .run_within(
            "bootout",
            &[OsStr::new(&target)],
            launchctl.deadline() + exit_timeout,
        )
        .await
        .map_err(|error| run_error(operation, error))?;
    let before = match completion.status {
        Status::Success => Presence::Loaded,
        Status::NoSuchProcess | Status::NoSuchService => Presence::Absent,
        Status::InputOutput | Status::InProgress | Status::NoSuchDomain | Status::Unmapped => {
            return Err(status_error(operation, domain, &completion));
        }
    };
    let deadline = Instant::now() + exit_timeout + timing.absence_margin;
    while probe(launchctl, domain, label, operation).await? == Presence::Loaded {
        if Instant::now() >= deadline {
            return Err(Error::Timeout { operation });
        }
        tokio::time::sleep(timing.poll).await;
    }
    Ok(before)
}

/// Boots `label` out and ends its captured and durably recorded process-group
/// members, removing the durable record only once every member is confirmed
/// gone.
///
/// A corrupt, partial, mismatched, oversized, or unsafe record fails before
/// capturing live members, calling `bootout`, or signalling anything. A
/// `bootout`, signalling, or timeout failure keeps the durable record so the
/// next retirement finishes it.
#[expect(
    clippy::too_many_arguments,
    reason = "retirement coordinates launchctl, durable storage, timing, process control, and live capture without bundling unrelated owners"
)]
pub(super) async fn end_job<C, F, Fut>(
    launchctl: &Launchctl,
    domain: &str,
    operation: &'static str,
    directory: Option<&TrustedDir>,
    label: &str,
    stored_exit_timeout: Option<Duration>,
    timing: Timing,
    control: &C,
    capture_group: F,
) -> Result<EndOutcome, Error>
where
    C: ProcessControl + ?Sized,
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Vec<ProcessIdentity>, Error>>,
{
    let existing = match directory {
        Some(directory) => read_record(directory, label, operation)?,
        None => None,
    };
    let had_pending = existing.is_some();
    let captured = if stored_exit_timeout.is_some() {
        capture_group().await?
    } else {
        Vec::new()
    };
    let exit_timeout = stored_exit_timeout
        .or_else(|| existing.as_ref().map(|record| record.exit_timeout))
        .unwrap_or(MAX_JOB_TIMEOUT)
        .min(MAX_JOB_TIMEOUT);
    let timeout_ms = exit_timeout_ms(exit_timeout);
    let effective_timeout = Duration::from_millis(timeout_ms);
    let (members, members_changed) = merge_members(existing.as_ref(), &captured);
    if !members.is_empty() {
        validate_members(operation, &members)?;
        let timeout_changed = existing
            .as_ref()
            .is_none_or(|record| exit_timeout_ms(record.exit_timeout) != timeout_ms);
        if let Some(directory) = directory {
            if members_changed || timeout_changed {
                let record = Record {
                    exit_timeout: effective_timeout,
                    members: members.clone(),
                };
                write_record(directory, label, &record, operation)?;
            }
        }
    }
    let stopping = Instant::now();
    let presence = unload(
        launchctl,
        domain,
        operation,
        label,
        effective_timeout,
        timing,
    )
    .await?;
    if !members.is_empty() {
        end_group(
            operation,
            &members,
            stopping + effective_timeout,
            timing,
            control,
        )
        .await?;
        if let Some(directory) = directory {
            remove_file(directory, &record_name(label), operation)?;
        }
    }
    Ok(EndOutcome {
        presence,
        had_pending,
    })
}

/// Ends captured process-group members that outlived their job.
///
/// Survivors get `SIGTERM`, then `SIGKILL` at `kill_at`, and must be gone
/// within `timing.absence_margin` after that.
async fn end_group<C: ProcessControl + ?Sized>(
    operation: &'static str,
    members: &[ProcessIdentity],
    kill_at: Instant,
    timing: Timing,
    control: &C,
) -> Result<(), Error> {
    if signal_running(operation, members, Signal::TERM, control)? == 0 {
        return Ok(());
    }
    while Instant::now() < kill_at {
        tokio::time::sleep(timing.poll).await;
        if running(operation, members, control)? == 0 {
            return Ok(());
        }
    }
    signal_running(operation, members, Signal::KILL, control)?;
    let deadline = Instant::now() + timing.absence_margin;
    while running(operation, members, control)? > 0 {
        if Instant::now() >= deadline {
            return Err(Error::Timeout { operation });
        }
        tokio::time::sleep(timing.poll).await;
    }
    Ok(())
}

/// Counts the members that are still running with their recorded identity.
fn running<C: ProcessControl + ?Sized>(
    operation: &'static str,
    members: &[ProcessIdentity],
    control: &C,
) -> Result<usize, Error> {
    let mut count = 0;
    for member in members {
        if control.is_running(operation, *member)? {
            count += 1;
        }
    }
    Ok(count)
}

/// Signals every member that is still running with its recorded start
/// identity; returns how many signals were sent.
///
/// Darwin has no process descriptors, so the start identity is checked
/// immediately before every signal; a reused PID with a different start
/// identity is skipped and never signalled.
fn signal_running<C: ProcessControl + ?Sized>(
    operation: &'static str,
    members: &[ProcessIdentity],
    signal: Signal,
    control: &C,
) -> Result<usize, Error> {
    let mut signalled = 0;
    for member in members {
        if !control.is_running(operation, *member)? {
            continue;
        }
        let pid = native_pid(operation, member.pid)?;
        if control.send_signal(operation, pid, signal)? {
            signalled += 1;
        }
    }
    Ok(signalled)
}

/// Converts a validated PID to `NativePid`, rejecting zero and values outside
/// `1..=i32::MAX` so negative group signals can never be sent.
fn native_pid(operation: &'static str, pid: Pid) -> Result<NativePid, Error> {
    i32::try_from(pid)
        .ok()
        .and_then(NativePid::from_raw)
        .ok_or_else(|| Error::InvalidData {
            operation,
            detail: format!("process id {pid} is out of range"),
        })
}

/// Validates member count and PID ranges before persisting or signalling.
fn validate_members(operation: &'static str, members: &[ProcessIdentity]) -> Result<(), Error> {
    if members.len() > MAX_RETIREMENT_MEMBERS {
        return Err(Error::InvalidData {
            operation,
            detail: format!(
                "retirement record holds {} members; maximum is {MAX_RETIREMENT_MEMBERS}",
                members.len()
            ),
        });
    }
    for member in members {
        let _ = native_pid(operation, member.pid)?;
    }
    Ok(())
}

/// Merges existing recorded members with newly captured ones without
/// duplicates, returning whether any new member was added.
fn merge_members(
    existing: Option<&Record>,
    captured: &[ProcessIdentity],
) -> (Vec<ProcessIdentity>, bool) {
    let mut merged = Vec::new();
    let mut seen = HashSet::new();
    if let Some(record) = existing {
        for member in &record.members {
            if seen.insert(*member) {
                merged.push(*member);
            }
        }
    }
    let existing_len = merged.len();
    for member in captured {
        if seen.insert(*member) {
            merged.push(*member);
        }
    }
    let changed = existing.is_none() && !merged.is_empty() || merged.len() > existing_len;
    (merged, changed)
}

/// Converts a positive duration to milliseconds, rounding up sub-millisecond
/// remainders so a positive timeout never becomes zero.
fn exit_timeout_ms(duration: Duration) -> u64 {
    let rounded =
        duration.as_millis() + u128::from(!duration.subsec_nanos().is_multiple_of(1_000_000));
    let max = MAX_JOB_TIMEOUT.as_millis();
    u64::try_from(rounded.clamp(1, max)).expect("MAX_JOB_TIMEOUT fits in u64 milliseconds")
}

/// Reads and validates a durable retirement record; a missing file is `None`.
fn read_record(
    directory: &TrustedDir,
    label: &str,
    operation: &'static str,
) -> Result<Option<Record>, Error> {
    let file_name = record_name(label);
    let bytes = match directory.read_file(&file_name, RETIREMENT_MODE, MAX_RECORD_BYTES) {
        Ok(bytes) => bytes,
        Err(error) if error.io_kind() == Some(std::io::ErrorKind::NotFound) => return Ok(None),
        Err(FsError::FileTooLarge { .. }) => {
            return Err(Error::InvalidData {
                operation,
                detail: format!("retirement record `{file_name}` exceeds {MAX_RECORD_BYTES} bytes"),
            });
        }
        Err(error) => return Err(fs_error(operation)(error)),
    };
    parse_record(&bytes, label)
        .map(Some)
        .map_err(|detail| Error::InvalidData {
            operation,
            detail: format!("retirement record `{file_name}` is invalid: {detail}"),
        })
}

/// Atomically writes and synchronizes a durable retirement record.
fn write_record(
    directory: &TrustedDir,
    label: &str,
    record: &Record,
    operation: &'static str,
) -> Result<(), Error> {
    let bytes = encode_record(label, record);
    let file_name = record_name(label);
    let temporary = temporary_name(operation)?;
    match directory.replace_file(&file_name, &temporary, &bytes, RETIREMENT_MODE) {
        Ok(()) => Ok(()),
        Err(
            AtomicReplaceError::BeforeCommit(error)
            | AtomicReplaceError::CommittedDurabilityUncertain(error),
        ) => Err(fs_error(operation)(error)),
    }
}

/// Encodes a validated record as strict line-oriented UTF-8 with a trailing
/// newline.
fn encode_record(label: &str, record: &Record) -> Vec<u8> {
    use std::fmt::Write as _;

    let mut out = String::new();
    writeln!(out, "{RECORD_HEADER}").expect("writing to String cannot fail");
    writeln!(out, "label {label}").expect("writing to String cannot fail");
    writeln!(
        out,
        "exit_timeout_ms {}",
        exit_timeout_ms(record.exit_timeout)
    )
    .expect("writing to String cannot fail");
    for member in &record.members {
        writeln!(out, "member {} {}", member.pid, member.start_identity.get())
            .expect("writing to String cannot fail");
    }
    out.into_bytes()
}

/// Parses and validates a durable retirement record for `expected_label`.
fn parse_record(bytes: &[u8], expected_label: &str) -> Result<Record, String> {
    let text = std::str::from_utf8(bytes).map_err(|error| format!("not valid UTF-8: {error}"))?;
    let body = text
        .strip_suffix('\n')
        .ok_or_else(|| "missing trailing newline".to_owned())?;
    let mut lines = body.split('\n');
    let header = lines
        .next()
        .ok_or_else(|| "missing format header".to_owned())?;
    if header != RECORD_HEADER {
        return Err(format!("unexpected format header `{header}`"));
    }
    let mut label = None;
    let mut timeout_ms = None;
    let mut members = Vec::new();
    let max_timeout_ms =
        u64::try_from(MAX_JOB_TIMEOUT.as_millis()).expect("MAX_JOB_TIMEOUT fits in u64 ms");
    for line in lines {
        if let Some(value) = line.strip_prefix("label ") {
            if label.is_some() {
                return Err("duplicate `label` line".to_owned());
            }
            if value != expected_label {
                return Err(format!("label mismatch: found `{value}`"));
            }
            label = Some(value);
        } else if let Some(value) = line.strip_prefix("exit_timeout_ms ") {
            if timeout_ms.is_some() {
                return Err("duplicate `exit_timeout_ms` line".to_owned());
            }
            let parsed = parse_ascii_u64(value)
                .ok_or_else(|| format!("invalid `exit_timeout_ms` value `{value}`"))?;
            if parsed == 0 || parsed > max_timeout_ms {
                return Err(format!("`exit_timeout_ms` value {parsed} is out of range"));
            }
            timeout_ms = Some(parsed);
        } else if let Some(value) = line.strip_prefix("member ") {
            if members.len() >= MAX_RETIREMENT_MEMBERS {
                return Err(format!(
                    "more than {MAX_RETIREMENT_MEMBERS} recorded members"
                ));
            }
            let (pid_text, start_text) = value
                .split_once(' ')
                .ok_or_else(|| format!("malformed `member` line `{value}`"))?;
            let pid = parse_ascii_u32(pid_text)
                .ok_or_else(|| format!("invalid member pid `{pid_text}`"))?;
            if pid == 0 || i32::try_from(pid).is_err() {
                return Err(format!("member pid {pid} is out of range"));
            }
            let start = parse_ascii_u64(start_text)
                .ok_or_else(|| format!("invalid member start identity `{start_text}`"))?;
            members.push(ProcessIdentity {
                pid,
                start_identity: StartIdentity::new(start),
            });
        } else {
            return Err(format!("unexpected line `{line}`"));
        }
    }
    if label.is_none() {
        return Err("missing `label` line".to_owned());
    }
    let exit_timeout = Duration::from_millis(timeout_ms.ok_or("missing `exit_timeout_ms` line")?);
    if members.is_empty() {
        return Err("record lists no members".to_owned());
    }
    Ok(Record {
        exit_timeout,
        members,
    })
}

fn parse_ascii_u32(value: &str) -> Option<u32> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse::<u32>().ok()
}

fn parse_ascii_u64(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse::<u64>().ok()
}

fn temporary_name(operation: &'static str) -> Result<String, Error> {
    let mut random = [0_u8; TEMPORARY_RANDOM_BYTES];
    getrandom::getrandom(&mut random).map_err(|error| Error::Unavailable {
        operation,
        source: Box::new(std::io::Error::other(error.to_string())),
    })?;
    let mut name = String::from(TEMPORARY_PREFIX);
    for byte in random {
        use std::fmt::Write as _;
        write!(name, "{byte:02x}").expect("writing hexadecimal to String cannot fail");
    }
    name.push_str(".tmp");
    Ok(name)
}
