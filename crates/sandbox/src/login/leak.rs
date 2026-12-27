//! Streaming response-body scanner that withholds bytes of a leaked credential.
//!
//! The real upstream credential must never reach the guest. A response body is
//! checked chunk by chunk while it streams: only the tail that could still be a
//! prefix of the credential is held back, so an SSE stream stays prompt and a
//! credential split across two reads never slips through.

// Rust guideline compliant 2026-12-22

/// Result marker of a credential found in scanned bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Leak;

/// Response headers a guest may see.
///
/// Everything else is a host or provider detail that could carry cookies,
/// redirects or session state, so it is stripped.
pub const ALLOWED_RESPONSE_HEADERS: &[&str] = &[
    "cache-control",
    "content-length",
    "content-type",
    "date",
    "openai-processing-ms",
    "openai-version",
    "request-id",
    "retry-after",
    "transfer-encoding",
    "x-request-id",
];

/// Header name prefixes a guest may see.
const ALLOWED_RESPONSE_HEADER_PREFIXES: &[&str] = &["anthropic-ratelimit-", "x-ratelimit-"];

/// Whether a response header may reach the guest.
#[must_use]
pub fn response_header_allowed(name: &str) -> bool {
    ALLOWED_RESPONSE_HEADERS
        .iter()
        .any(|allowed| name.eq_ignore_ascii_case(allowed))
        || ALLOWED_RESPONSE_HEADER_PREFIXES
            .iter()
            .any(|prefix| has_prefix_ignore_ascii_case(name, prefix))
}

fn has_prefix_ignore_ascii_case(value: &str, prefix: &str) -> bool {
    value
        .as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
}

/// Whether `bytes` contains the `token` byte for byte.
#[must_use]
pub fn contains(token: &[u8], bytes: &[u8]) -> bool {
    !token.is_empty() && bytes.windows(token.len()).any(|window| window == token)
}

/// A streaming scanner over one response body.
///
/// An empty token disables the scanner: every byte is passed through at once.
/// A non-empty token holds back at most `token.len() - 1` bytes, the longest
/// suffix that could still become the token with the next read.
#[derive(Clone, Debug)]
pub struct Scanner {
    token: Vec<u8>,
    tail: Vec<u8>,
}

impl Scanner {
    /// Builds a scanner for `token`; an empty token disables it.
    #[must_use]
    pub fn new(token: &str) -> Self {
        Self {
            token: token.as_bytes().to_vec(),
            tail: Vec::new(),
        }
    }

    /// Whether the scanner checks for a token.
    #[must_use]
    pub fn enabled(&self) -> bool {
        !self.token.is_empty()
    }

    /// Scans the next chunk and returns the bytes safe to forward.
    ///
    /// # Errors
    ///
    /// Returns [`Leak`] as soon as the token is complete anywhere in the
    /// stream. Nothing of the chunk is returned then.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<u8>, Leak> {
        if self.token.is_empty() || chunk.is_empty() {
            return Ok(chunk.to_vec());
        }
        let mut combined = Vec::with_capacity(self.tail.len() + chunk.len());
        combined.extend_from_slice(&self.tail);
        combined.extend_from_slice(chunk);
        if contains(&self.token, &combined) {
            self.tail.clear();
            return Err(Leak);
        }
        let mut split = 0;
        while split < combined.len() && !self.is_token_prefix(&combined[split..]) {
            split += 1;
        }
        let safe = combined[..split].to_vec();
        self.tail = combined[split..].to_vec();
        Ok(safe)
    }

    /// Returns the held tail at end of stream; it holds no complete token.
    #[must_use]
    pub fn finish(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.tail)
    }

    fn is_token_prefix(&self, suffix: &[u8]) -> bool {
        self.token
            .get(..suffix.len())
            .is_some_and(|prefix| prefix == suffix)
    }
}
