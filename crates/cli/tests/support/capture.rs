//! Capture helpers shared by the real-agent package tests.
//!
//! A capture writes the visible rows and the terminal title of a session as
//! `<name>.txt` / `<name>.title`, and the ordered OSC 7501 root records of its
//! retained raw output as `<name>.program-status`. The helpers are plain
//! functions over rows and bytes, so each package keeps its own fixture.

#![allow(
    dead_code,
    reason = "each test binary uses a different subset of these helpers"
)]

// Rust guideline compliant 2026-10-13

use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use base64::Engine as _;
use pohunek_terminal::{parse_program_status, ProgramStatusReport, PROGRAM_STATUS_COMMAND};
use serde_json::Value;

/// Terminal widths every captured state is also recorded at.
pub(crate) const CAPTURE_WIDTHS: [u16; 9] = [20, 30, 40, 60, 80, 100, 120, 160, 200];

/// Rows of every captured screen.
pub(crate) const CAPTURE_ROWS: &str = "24";

/// Replacement for the random part of the throwaway root in captured text, so
/// the files are reproducible.
// hermetic-allowed: #146 the text is a fixed replacement for the random fixture root in captured screens, never a host path
pub(crate) const NEUTRAL_ROOT: &str = "/tmp/ph-sample";

/// Directory below which a recording launches its sessions.
///
/// Agents print their working directory in a footer or a question and clip or
/// wrap it at narrow widths, so a random fixture root would leak a host path
/// into the captures that [`write_capture`] cannot neutralise. A recording
/// launches its sessions in directories of this fixed, short root instead. It
/// is `/dev/shm/ph-<name>` and is removed when the value is dropped. The root
/// is shared by every recording of one runtime, so creating it takes an
/// exclusive lock on `/dev/shm/ph-<name>.lock` that the value holds until it is
/// dropped; recordings of one runtime therefore run one after the other, in
/// separate test processes too.
pub(crate) struct RecordingRoot {
    path: std::path::PathBuf,
    /// Holds the lock; released when the file closes, after the root is removed.
    _lock: fs::File,
}

impl RecordingRoot {
    /// Creates an empty, owner-private root for the recording of runtime `name`.
    ///
    /// A leftover root of the current user is replaced. The call refuses a
    /// root that is a symlink or belongs to another user: `/dev/shm` is shared
    /// and sticky, so such a directory is not ours to remove or to run in.
    ///
    /// # Panics
    ///
    /// Panics when an existing root is not a directory of the current user,
    /// cannot be removed, or the new directory cannot be created with mode
    /// 0700.
    // hermetic-allowed: #1525 a fixed short path under tmpfs keeps recorded screens reproducible; recording is an opt-in run, never part of the gates
    pub(crate) fn new(name: &str) -> Self {
        use std::os::unix::fs::{
            DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
        };

        let path = std::path::PathBuf::from(format!("/dev/shm/ph-{name}"));
        // The owner of the current process, read from its own `/proc` entry.
        let me = fs::metadata("/proc/self")
            .expect("read the current user")
            .uid();
        // hermetic-allowed: #1525 the lock beside the fixed recording root serialises recordings of one runtime; recording is an opt-in run, never part of the gates
        let lock_path = std::path::PathBuf::from(format!("/dev/shm/ph-{name}.lock"));
        match fs::symlink_metadata(&lock_path) {
            Ok(existing) => assert!(
                existing.is_file() && existing.uid() == me,
                "{} exists and is not a file of the current user",
                lock_path.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("inspect {}: {error}", lock_path.display()),
        }
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(&lock_path)
            .expect("open the recording lock");
        lock.lock().expect("lock the recording root");
        match fs::symlink_metadata(&path) {
            Ok(existing) => {
                assert!(
                    existing.is_dir() && existing.uid() == me,
                    "{} exists and is not a directory of the current user",
                    path.display()
                );
                fs::remove_dir_all(&path).expect("remove the previous recording root");
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("inspect {}: {error}", path.display()),
        }
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .expect("create the recording root");
        let created = fs::symlink_metadata(&path).expect("inspect the recording root");
        assert!(
            created.is_dir()
                && created.uid() == me
                && created.permissions().mode() & 0o777 == 0o700,
            "{} is not an owner-private directory",
            path.display()
        );
        Self { path, _lock: lock }
    }

    /// A fresh directory `name` below the root.
    ///
    /// # Panics
    ///
    /// Panics when the directory cannot be created.
    pub(crate) fn directory(&self, name: &str) -> std::path::PathBuf {
        let path = self.path.join(name);
        fs::create_dir_all(&path).expect("create a recording directory");
        path
    }

    /// The root itself, for a caller that has to inspect or reap what runs
    /// below it.
    pub(crate) fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for RecordingRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Extension of the program-status sequence golden.
pub(crate) const PROGRAM_STATUS_EXTENSION: &str = "program-status";

/// Writes one captured screen: `<name>.txt` holds the rows and `<name>.title`
/// the terminal title when the agent had set one. `root` is replaced by
/// [`NEUTRAL_ROOT`] in both.
pub(crate) fn write_capture(
    directory: &Path,
    name: &str,
    root: &str,
    title: Option<&str>,
    rows: &[String],
) {
    fs::create_dir_all(directory).expect("create the capture directory");
    let text = rows.iter().fold(String::new(), |mut text, row| {
        text.push_str(&row.replace(root, NEUTRAL_ROOT));
        text.push('\n');
        text
    });
    fs::write(directory.join(format!("{name}.txt")), text).expect("write the screen");
    if let Some(title) = title {
        fs::write(
            directory.join(format!("{name}.title")),
            format!("{}\n", title.replace(root, NEUTRAL_ROOT)),
        )
        .expect("write the title");
    }
}

/// Writes one captured startup dialog as `<name>.json`: the release it was
/// captured from, the terminal width, the visible rows and the raw PTY bytes
/// that drew them (`raw_hex`), so a scenario can replay exactly what the agent
/// wrote. `root` is replaced by [`NEUTRAL_ROOT`] in the rows and the bytes.
pub(crate) fn write_dialog_capture(
    directory: &Path,
    name: &str,
    version: &str,
    columns: u16,
    root: &str,
    rows: &[String],
    raw: &[u8],
) {
    fs::create_dir_all(directory).expect("create the capture directory");
    let rows: Vec<String> = rows
        .iter()
        .map(|row| row.replace(root, NEUTRAL_ROOT))
        .collect();
    let raw = replace_bytes(raw, root.as_bytes(), NEUTRAL_ROOT.as_bytes());
    let mut raw_hex = String::with_capacity(raw.len() * 2);
    for byte in &raw {
        write!(raw_hex, "{byte:02x}").expect("write into a string");
    }
    let capture = serde_json::json!({
        "codex_version": version,
        "columns": columns,
        "rows": rows,
        "raw_hex": raw_hex,
    });
    fs::write(
        directory.join(format!("{name}.json")),
        format!(
            "{}\n",
            serde_json::to_string_pretty(&capture).expect("serialize the capture")
        ),
    )
    .expect("write the captured dialog");
}

/// The raw bytes of a `session output --json` result (its `ok` object or the
/// whole document).
///
/// # Panics
///
/// Panics when the document holds no valid `data_base64`.
pub(crate) fn output_bytes(result: &Value) -> Vec<u8> {
    let ok = result.get("ok").unwrap_or(result);
    let encoded = ok["data_base64"]
        .as_str()
        .unwrap_or_else(|| panic!("a session output result: {result}"));
    base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .expect("standard base64 output")
}

/// Every program-status report of raw terminal output with its payload text,
/// in stream order. Both terminators (BEL and `ESC \`) are accepted.
fn program_status_reports(raw: &[u8]) -> Vec<(Option<ProgramStatusReport>, String)> {
    let mut prefix = b"\x1b]".to_vec();
    prefix.extend_from_slice(PROGRAM_STATUS_COMMAND);
    prefix.push(b';');
    let mut reports = Vec::new();
    let mut rest = raw;
    while let Some(start) = find(rest, &prefix) {
        let body = &rest[start + prefix.len()..];
        let Some((end, terminator)) = terminator(body) else {
            break;
        };
        reports.push((
            parse_program_status(&body[..end]),
            String::from_utf8_lossy(&body[..end]).into_owned(),
        ));
        rest = &body[end + terminator..];
    }
    reports
}

/// The ordered root program-status records of raw terminal output, one per
/// line, consecutive repeats removed.
///
/// A root record reads `app=<app>:state=<state>[:kind=<kind>]`, a root clear
/// reads `clear`. Probes, child (`id=`) records and discarded reports are
/// left out, and so are `msg`, `title` and `progress`, which the parser never
/// returns. Timing-dependent frames are not part of the result.
pub(crate) fn program_status_records(raw: &[u8]) -> Vec<String> {
    let mut records: Vec<String> = Vec::new();
    for (report, _payload) in program_status_reports(raw) {
        let line = match report {
            Some(ProgramStatusReport::Record(record)) => Some(record.canonical()),
            Some(ProgramStatusReport::Clear) => Some("clear".to_owned()),
            Some(ProgramStatusReport::Probe | ProgramStatusReport::Child) | None => None,
        };
        if let Some(line) = line {
            if records.last() != Some(&line) {
                records.push(line);
            }
        }
    }
    records
}

/// The payloads of the child (`id=`) program-status records of raw terminal
/// output, in stream order.
pub(crate) fn child_records(raw: &[u8]) -> Vec<String> {
    program_status_reports(raw)
        .into_iter()
        .filter_map(|(report, payload)| {
            matches!(report, Some(ProgramStatusReport::Child)).then_some(payload)
        })
        .collect()
}

/// Writes `<name>.program-status` below `directory`: the records of
/// [`program_status_records`], one per line.
pub(crate) fn write_program_status(directory: &Path, name: &str, raw: &[u8]) {
    fs::create_dir_all(directory).expect("create the capture directory");
    let text = program_status_records(raw)
        .iter()
        .fold(String::new(), |mut text, line| {
            text.push_str(line);
            text.push('\n');
            text
        });
    fs::write(
        directory.join(format!("{name}.{PROGRAM_STATUS_EXTENSION}")),
        text,
    )
    .expect("write the program-status golden");
}

/// `bytes` with every occurrence of `from` replaced by `to`, so a captured PTY
/// stream stays byte-exact around a replaced path.
fn replace_bytes(bytes: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let mut replaced = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if !from.is_empty() && bytes[index..].starts_with(from) {
            replaced.extend_from_slice(to);
            index += from.len();
        } else {
            replaced.push(bytes[index]);
            index += 1;
        }
    }
    replaced
}

/// Offset of the first occurrence of `needle` in `haystack`.
fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Offset and length of the first OSC terminator (BEL or `ESC \`) in `body`.
fn terminator(body: &[u8]) -> Option<(usize, usize)> {
    body.iter()
        .enumerate()
        .find_map(|(index, byte)| match byte {
            0x07 => Some((index, 1)),
            0x1b if body.get(index + 1) == Some(&b'\\') => Some((index, 2)),
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_bytes_rewrites_every_occurrence_and_leaves_the_rest() {
        assert_eq!(
            replace_bytes(b"/a/x and /a/y", b"/a", b"/b"),
            b"/b/x and /b/y"
        );
        assert_eq!(replace_bytes(b"keep /x/y", b"/a", b"/b"), b"keep /x/y");
        assert_eq!(replace_bytes(b"nothing", b"", b"/b"), b"nothing");
        // Bytes that are not UTF-8 survive the replacement untouched.
        assert_eq!(replace_bytes(b"\xff/a\xfe", b"/a", b"/b"), b"\xff/b\xfe");
    }

    #[test]
    fn a_dialog_capture_round_trips_through_its_json() {
        let root = pohunek_test_support::tempdir().expect("tempdir");
        let rows = [
            String::from("  /dev/shm/ph-codex/cwd"),
            String::from("text"),
        ];
        write_dialog_capture(
            root.path(),
            "trust-80",
            "0.164.0",
            80,
            "/dev/shm/ph-codex",
            &rows,
            b"drew /dev/shm/ph-codex/cwd",
        );
        let document = fs::read_to_string(root.path().join("trust-80.json"))
            .expect("read the written capture");
        let capture: serde_json::Value =
            serde_json::from_str(&document).expect("parse the capture");
        assert_eq!(capture["codex_version"], "0.164.0");
        assert_eq!(capture["columns"], 80);
        assert_eq!(capture["rows"][0], format!("  {NEUTRAL_ROOT}/cwd"));
        assert_eq!(capture["rows"][1], "text");
        let raw_hex = capture["raw_hex"].as_str().expect("raw_hex");
        let raw: Vec<u8> = (0..raw_hex.len())
            .step_by(2)
            .map(|offset| u8::from_str_radix(&raw_hex[offset..offset + 2], 16).expect("hex"))
            .collect();
        assert_eq!(raw, format!("drew {NEUTRAL_ROOT}/cwd").as_bytes());
    }
}
