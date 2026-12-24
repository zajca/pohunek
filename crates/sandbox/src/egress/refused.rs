//! One refusal as egress reports it: a line of JSON of at most `PIPE_BUF`
//! bytes, so the reports of two connections never mix.

// Rust guideline compliant 2026-12-23

use serde::{Deserialize, Serialize};

use super::MAX_NAME_BYTES;

/// Longest line of a report.
pub(crate) const MAX_REFUSED_LINE_BYTES: usize = 4096;
/// Longest reason of a report.
const MAX_REASON_BYTES: usize = 200;

/// A destination egress refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Refused {
    /// The name or address the guest asked for, as it wrote it.
    host: String,
    /// The port, when a connection was asked for.
    port: Option<u16>,
    /// Why it was refused.
    reason: String,
}

impl Refused {
    /// A refusal of `host`, cut to the longest name.
    pub(crate) fn new(host: &str, port: Option<u16>, reason: &str) -> Self {
        Self {
            host: cut(host, MAX_NAME_BYTES),
            port,
            reason: cut(reason, MAX_REASON_BYTES),
        }
    }

    /// The report, with its newline. Only Linux has an egress process to write
    /// one.
    #[cfg(target_os = "linux")]
    pub(crate) fn line(&self) -> Option<Vec<u8>> {
        let mut line = serde_json::to_vec(self).ok()?;
        line.push(b'\n');
        (line.len() <= MAX_REFUSED_LINE_BYTES).then_some(line)
    }

    /// The refusal a whole line reports; anything else is none.
    pub(crate) fn from_line(line: &[u8]) -> Option<Self> {
        let read: Self = serde_json::from_slice(line.strip_suffix(b"\n")?).ok()?;
        Some(Self::new(&read.host, read.port, &read.reason))
    }
}

/// `text` up to the last whole character within `bytes`.
fn cut(text: &str, bytes: usize) -> String {
    let end = (0..=bytes.min(text.len()))
        .rev()
        .find(|&end| text.is_char_boundary(end))
        .unwrap_or(0);
    text[..end].to_owned()
}
