//! Closed classification of a program-reported provider error.
//!
//! A program that reports `state=error` on OSC 7501 may name the failure in its
//! `msg` pair. That text is provider prose: it is not a stable contract, may
//! quote a credential back, and must never reach the wire. This module maps it
//! to the few closed [`AgentErrorClass`] values a manager routes on, and the
//! text is dropped with the record.
//!
//! The vocabulary is the provider-facing HTTP status a failed request returns
//! and the stable error names the supported runtimes print next to it. The
//! classifier is deliberately biased towards a named class only on an
//! unambiguous token: everything it does not recognize is
//! [`AgentErrorClass::Other`].

// Rust guideline compliant 2026-11-02

use protocol::AgentErrorClass;

/// HTTP statuses that mean the request's credential was rejected.
///
/// A provider answers 401 for a missing or invalid key and 403 for a key
/// without access to the model; the owner fixes both the same way.
const CREDENTIAL_STATUSES: [&str; 2] = ["401", "403"];

/// Stable error names providers print for a rejected credential.
///
/// A name decides only after neither status shape decided (see [`classify`]); a
/// status anywhere else is prose.
const CREDENTIAL_TOKENS: [&str; 9] = [
    "authentication_error",
    "authentication error",
    "invalid_api_key",
    "invalid api key",
    "invalid x-api-key",
    "unauthorized",
    "permission_error",
    "permission denied",
    "api key",
];

/// HTTP statuses that mean the provider's rate, quota or usage limit stopped
/// the turn.
const RATE_LIMIT_STATUSES: [&str; 1] = ["429"];

/// Stable error names providers print for a rate or quota limit.
const RATE_LIMIT_TOKENS: [&str; 6] = [
    "rate_limit",
    "rate limit",
    "rate_limited",
    "rate limited",
    "too many requests",
    "quota",
];

/// HTTP statuses that mean the provider was overloaded or unavailable: 502 and
/// 504 are gateway failures, 503 is unavailability and 529 is Anthropic's
/// overloaded status.
const OVERLOADED_STATUSES: [&str; 4] = ["502", "503", "504", "529"];

/// Stable error names providers print for an overloaded or unavailable
/// upstream.
const OVERLOADED_TOKENS: [&str; 7] = [
    "overloaded",
    "overloaded_error",
    "bad gateway",
    "service unavailable",
    "upstream",
    "server_error",
    "internal server error",
];

/// Words providers put in front of the HTTP status of a failed request, so
/// `Error: 401 …`, `API error 401` and `status=401` read as the status while
/// prose that merely mentions a number (`messages.401: …`) does not.
const LEADING_PREFIX_WORDS: [&str; 7] = [
    "error", "api", "http", "status", "code", "response", "request",
];

/// Classifies a program-reported error text into one closed reason class.
///
/// Two shapes name the failure's HTTP status, and either wins over the error
/// names because the status is the provider's own classification:
///
/// - the status leads the text, as in `Error: 401 authentication_error` or
///   `API error 429`;
/// - the status sits in parentheses before a colon, as in
///   `Azure OpenAI API error (401): …` and `Mistral API error (503): …`, the
///   shape Pi writes whenever a provider hands it a prefix, also when Pi wraps
///   the failure again (`Compaction failed: Summarization failed: … (401): …`).
///
/// Only when no shape names a status do the error names decide, and everything
/// else is [`AgentErrorClass::Other`].
///
/// The check is case-insensitive. A numeric HTTP status is recognized only as a
/// whole token, so a request id or a token count that contains the same digits
/// is not mistaken for the status; a parenthesized number counts only when a
/// colon follows it and the number names a closed class, so `messages.401:` and
/// `(400):` stay prose.
#[must_use]
pub(crate) fn classify(text: &str) -> AgentErrorClass {
    let lower = text.to_ascii_lowercase();
    if let Some(class) = leading_status_class(&lower).or_else(|| labelled_status_class(&lower)) {
        return class;
    }
    if contains_any(&lower, &CREDENTIAL_TOKENS) {
        return AgentErrorClass::Credential;
    }
    if contains_any(&lower, &RATE_LIMIT_TOKENS) {
        return AgentErrorClass::RateLimit;
    }
    if contains_any(&lower, &OVERLOADED_TOKENS) {
        return AgentErrorClass::Overloaded;
    }
    AgentErrorClass::Other
}

/// The class of the HTTP status that leads `lower`, when it leads one.
///
/// The first numeric word counts as the status only when every word before it
/// is one providers put in front of a status. A number anywhere else is prose.
fn leading_status_class(lower: &str) -> Option<AgentErrorClass> {
    let mut words = lower
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty());
    for word in words.by_ref() {
        if word.bytes().all(|byte| byte.is_ascii_digit()) {
            return status_class(word);
        }
        if !LEADING_PREFIX_WORDS.contains(&word) {
            return None;
        }
    }
    None
}

/// The class of a status a provider writes in parentheses before its message.
///
/// Pi writes `"<prefix> (<status>): <message>"` whenever a provider passes a
/// prefix (`OpenAI API error`, `Azure OpenAI API error`, `Cloudflare Workers AI
/// error`, …), and it wraps a summarization failure again
/// (`Compaction failed: Summarization failed: <prefix> (<status>): …`), so the
/// status is neither the leading word nor before the message's first `:`. A
/// parenthesized number a colon follows names the failure wherever it sits, as
/// long as it is a status a closed class defines; any other number stays prose
/// and the error names decide.
fn labelled_status_class(lower: &str) -> Option<AgentErrorClass> {
    let mut rest = lower;
    while let Some((_, after)) = rest.split_once('(') {
        let (inner, tail) = after.split_once(')')?;
        let status = inner.trim();
        if !status.is_empty()
            && status.bytes().all(|byte| byte.is_ascii_digit())
            && tail.trim_start().starts_with(':')
        {
            if let Some(class) = status_class(status) {
                return Some(class);
            }
        }
        rest = tail;
    }
    None
}

/// The class of one HTTP status token, when it names a class.
fn status_class(status: &str) -> Option<AgentErrorClass> {
    if CREDENTIAL_STATUSES.contains(&status) {
        Some(AgentErrorClass::Credential)
    } else if RATE_LIMIT_STATUSES.contains(&status) {
        Some(AgentErrorClass::RateLimit)
    } else if OVERLOADED_STATUSES.contains(&status) {
        Some(AgentErrorClass::Overloaded)
    } else {
        None
    }
}

fn contains_any(text: &str, tokens: &[&str]) -> bool {
    tokens.iter().any(|token| text.contains(token))
}
