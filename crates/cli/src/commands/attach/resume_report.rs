//! Reports the attach itself to the terminal through OSC 7577, the Program
//! Resume Protocol (issue #2541, spec rev 0.5).
//!
//! A terminal that implements the protocol sets `OSC7577_TOKEN` in the
//! environment of the first process of each pseudo terminal. `pohunek attach`
//! then reports itself as its own resume command right after the attach is
//! up, so the terminal can bring the attach back after it restarts, and sends
//! `clear=1` when the user detaches on purpose. It sends nothing when the
//! variable is absent, so terminals without the protocol see no byte, and it
//! never sends the token itself: only the mac proves it was read.
//!
//! The report is a hint: a terminal may ignore or reject it for any reason.

// Rust guideline compliant 2026-11-29

use base64::Engine as _;
use sha2::{Digest, Sha256};

use super::Target;

/// The environment variable a protocol terminal sets, and the only signal the
/// attach reads to decide whether to report.
pub(super) const TOKEN_VARIABLE: &str = "OSC7577_TOKEN";

/// The OSC opener and command of a report.
const OSC_7577: &[u8] = b"\x1b]7577;";
/// The string terminator of the sequence.
const ST: &[u8] = b"\x1b\\";

/// Whether `token` is shaped the way the protocol requires a terminal token
/// to be: 22 to 64 characters of `A-Za-z0-9_-`.
///
/// A variable of another shape is not a protocol token (an old or renamed
/// variable of the same terminal, or a test value), so the attach reports
/// nothing instead of sending a report no terminal can verify.
fn token_is_shaped(token: &[u8]) -> bool {
    (22..=64).contains(&token.len())
        && token
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

/// The plain SHA-256 mac of a report body and the token, as lowercase hex.
///
/// The protocol specifies a plain hash with the token appended, not an HMAC:
/// the token enters through standard input of a hash tool, never a command
/// line, and a mac must not enable forging the mac of a longer body.
fn mac(body: &[u8], token: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(body);
    hasher.update(b":");
    hasher.update(token);
    hasher.finalize().into()
}

/// The digest as the lowercase hex the protocol requires.
fn hex_digest(digest: &[u8]) -> String {
    digest.iter().fold(String::new(), |mut hex, byte| {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
        hex
    })
}

/// Builds one complete sequence for `body`: `ESC ] 7577 ; <body>:mac=<hex> ST`.
fn sequence(body: &str, token: &[u8]) -> Vec<u8> {
    let digest = mac(body.as_bytes(), token);
    let mut out = Vec::with_capacity(OSC_7577.len() + body.len() + 64 + ST.len() + 5);
    out.extend_from_slice(OSC_7577);
    out.extend_from_slice(body.as_bytes());
    out.extend_from_slice(b":mac=");
    out.extend_from_slice(hex_digest(&digest).as_bytes());
    out.extend_from_slice(ST);
    out
}

/// Encodes the resume command of the attach: `[<this binary>, attach, <target>]`.
///
/// The binary is reported by its absolute path, so the resume works whatever
/// `PATH` the restarted terminal's shell ends up with. The target keeps its
/// `<host>/` prefix when the attach named one, so the resume reaches the same
/// host.
fn resume_argv(target: &Target) -> Option<Vec<String>> {
    let program = std::env::current_exe().ok()?;
    Some(vec![
        program.to_string_lossy().into_owned(),
        "attach".to_owned(),
        target.to_string(),
    ])
}

/// The report the attach sends once it is up, or `None` when it reports
/// nothing: no shaped token in the environment, or a resume command that
/// could not be named.
pub(super) fn attach_report(target: &Target) -> Option<Vec<u8>> {
    let token = std::env::var_os(TOKEN_VARIABLE)?;
    let token = token.to_string_lossy();
    if !token_is_shaped(token.as_bytes()) {
        return None;
    }
    let resume_argv = resume_argv(target)?;
    let args = resume_argv
        .iter()
        .map(|argument| base64::engine::general_purpose::STANDARD.encode(argument))
        .collect::<Vec<_>>()
        .join(",");
    let pid = std::process::id();
    let time = now();
    Some(sequence(
        &format!("pid={pid}:time={time}:argv={args}"),
        token.as_bytes(),
    ))
}

/// The report the attach sends when the user detaches on purpose: it removes
/// the record, so the terminal does not resume an attach the user ended.
///
/// The attach sends nothing when the stream ends for any other reason: the
/// terminal ending is exactly when the record is still needed, and a failed
/// or stopped session has nothing to resume anyway.
pub(super) fn detach_report() -> Option<Vec<u8>> {
    let token = std::env::var_os(TOKEN_VARIABLE)?;
    let token = token.to_string_lossy();
    if !token_is_shaped(token.as_bytes()) {
        return None;
    }
    let pid = std::process::id();
    let time = now();
    Some(sequence(
        &format!("pid={pid}:time={time}:clear=1"),
        token.as_bytes(),
    ))
}

/// The report time, in seconds since the Unix epoch, as the protocol requires.
fn now() -> u64 {
    // A clock before the epoch makes the terminal ignore the report, which
    // is the honest outcome for a broken clock.
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

// The specification's mac vectors and the token-shape rule are covered
// behaviourally by `crates/cli/tests/attach_resume_report.rs`: the E2E
// recomputes the mac of the real reports from the spec formula with the
// spec's example token, and runs shaped, unshaped and absent tokens through
// the real attach path.
