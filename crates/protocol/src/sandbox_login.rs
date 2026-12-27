// Rust guideline compliant 2026-12-25

//! Protocol types and error codes for `sandbox.login.*`.
//!
//! A sandbox login names one upstream API credential a sandboxed session may
//! reach. These types are the wire contract between the CLI and the daemon:
//! [`SandboxSecret`] never prints or serializes anything but its value, and
//! [`SandboxLoginSummary`] never carries the secret or its length.

use std::fmt;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use zeroize::Zeroizing;

/// Error code when the host does not enable sandbox logins.
pub const SANDBOX_LOGIN_NOT_ENABLED_CODE: &str = "sandbox_login_not_enabled";
/// Error code when a sandbox login request is refused.
pub const SANDBOX_LOGIN_REFUSED_CODE: &str = "sandbox_login_refused";
/// Error code when a sandbox login needs the owner's confirmation first.
pub const SANDBOX_LOGIN_NEEDS_CONFIRMATION_CODE: &str = "sandbox_login_needs_confirmation";
/// Error code when a sandbox login of that name already exists.
pub const SANDBOX_LOGIN_EXISTS_CODE: &str = "sandbox_login_exists";

/// Minimum length of a sandbox login secret, in bytes.
pub const MIN_SANDBOX_SECRET_BYTES: usize = 6;
/// Maximum length of a sandbox login secret, in bytes.
pub const MAX_SANDBOX_SECRET_BYTES: usize = 8 * 1024;

/// A validated upstream credential.
///
/// The value is zeroized on drop, `Debug` shows only that it is redacted, and
/// validation refuses anything but 6..=8192 visible ASCII bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct SandboxSecret(Zeroizing<String>);

impl SandboxSecret {
    /// Validates `value` and wraps it.
    ///
    /// # Errors
    ///
    /// Returns an error when the value is shorter than
    /// [`MIN_SANDBOX_SECRET_BYTES`], longer than [`MAX_SANDBOX_SECRET_BYTES`]
    /// or holds a byte that is not visible ASCII.
    pub fn new(value: impl Into<String>) -> Result<Self, &'static str> {
        let value = value.into();
        let bytes = value.as_bytes();
        if bytes.len() < MIN_SANDBOX_SECRET_BYTES || bytes.len() > MAX_SANDBOX_SECRET_BYTES {
            return Err("secret length must be between 6 and 8192 bytes");
        }
        if !bytes.iter().all(u8::is_ascii_graphic) {
            return Err("secret must contain only visible ASCII characters");
        }
        Ok(Self(Zeroizing::new(value)))
    }

    /// The credential, for the one place that must send it.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// The length of the credential in bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the credential is empty; always false for a validated value.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for SandboxSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SandboxSecret(<redacted>)")
    }
}

impl Serialize for SandboxSecret {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for SandboxSecret {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::new(value).map_err(D::Error::custom)
    }
}

#[cfg(feature = "ts")]
impl ts_rs::TS for SandboxSecret {
    type WithoutGenerics = Self;
    type OptionInnerType = Self;

    fn name(cfg: &ts_rs::Config) -> String {
        <String as ts_rs::TS>::name(cfg)
    }

    fn inline(cfg: &ts_rs::Config) -> String {
        <String as ts_rs::TS>::inline(cfg)
    }
}

/// Where a sandbox login credential comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxLoginSource.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum SandboxLoginSource {
    /// A personal API key.
    ApiKey,
    /// A gateway-issued credential.
    Gateway,
    /// A Claude subscription credential.
    ClaudeSubscription,
    /// An `OpenAI` plan credential.
    OpenaiPlan,
    /// A value from a newer daemon.
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(SandboxLoginSource);

/// The wire protocol a sandbox login speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxLoginProtocol.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum SandboxLoginProtocol {
    /// The Anthropic Messages API.
    Anthropic,
    /// The `OpenAI` Responses API.
    OpenaiResponses,
    /// The `OpenAI` Chat Completions API.
    OpenaiChat,
    /// The Google Gemini `generateContent` API.
    Gemini,
    /// A value from a newer daemon.
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(SandboxLoginProtocol);

/// How an upstream request carries the credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxLoginAuth.ts"))]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum SandboxLoginAuth {
    /// The `x-api-key` header.
    XApiKey,
    /// The `Authorization: Bearer` header.
    Bearer,
    /// No credential header.
    None,
    /// A value from a newer daemon.
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(SandboxLoginAuth);

/// Parameters of `sandbox.login.add`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxLoginAddParams.ts"))]
#[serde(deny_unknown_fields)]
pub struct SandboxLoginAddParams {
    /// The name of the login.
    pub name: String,
    /// Where the credential comes from.
    pub source: SandboxLoginSource,
    /// The wire protocol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub protocol: Option<SandboxLoginProtocol>,
    /// The upstream origin, a bare `https://` origin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub origin: Option<String>,
    /// Extra paths beyond the protocol routes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<Vec<String>>", optional))]
    pub extra_paths: Vec<String>,
    /// How the upstream request carries the credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub auth: Option<SandboxLoginAuth>,
    /// Models advertised by this login.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<Vec<String>>", optional))]
    pub models: Vec<String>,
    /// Save the login without a credential.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub no_key: bool,
    /// Replace an existing login of that name.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub replace: bool,
    /// The credential to store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub secret: Option<SandboxSecret>,
    /// The digest of the proposal the caller confirmed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub expect: Option<String>,
    /// Accept the Claude subscription terms risk.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub accept_claude_terms_risk: bool,
    /// Resolve origin, protocol and extra paths from a runtime package's
    /// `[[sandbox.proposal]]` entry instead of explicit flags.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub from_package: Option<String>,
}

/// What adding a login would do, before the owner confirms it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxLoginProposal.ts"))]
pub struct SandboxLoginProposal {
    /// The upstream origin.
    pub origin: String,
    /// The addresses the daemon would reach.
    pub addresses: Vec<String>,
    /// The paths the daemon would write.
    pub paths: Vec<String>,
    /// The digest the confirmation names.
    pub digest: String,
    /// The terms version, when the source shows terms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub terms_version: Option<String>,
    /// The terms text, when the source shows terms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub terms_text: Option<String>,
}

/// One saved login, without the secret or its length.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxLoginSummary.ts"))]
pub struct SandboxLoginSummary {
    /// The stable login identifier.
    pub id: String,
    /// The login name.
    pub name: String,
    /// Where the credential comes from.
    pub source: SandboxLoginSource,
    /// The wire protocol.
    pub protocol: SandboxLoginProtocol,
    /// The upstream origin.
    pub origin: String,
    /// Models advertised by this login.
    pub models: Vec<String>,
    /// When the login was created.
    pub created_at: String,
    /// When the login was last used, if ever.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub last_used_at: Option<String>,
}

/// Result of `sandbox.login.add`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxLoginAddResult.ts"))]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum SandboxLoginAddResult {
    /// The add needs the owner's confirmation.
    Proposed(SandboxLoginProposal),
    /// The login was saved.
    Saved(SandboxLoginSummary),
}

/// Result of `sandbox.login.list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxLoginListResult.ts"))]
pub struct SandboxLoginListResult {
    /// The saved logins.
    pub logins: Vec<SandboxLoginSummary>,
}

/// Parameters of `sandbox.login.remove`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxLoginRemoveParams.ts"))]
#[serde(deny_unknown_fields)]
pub struct SandboxLoginRemoveParams {
    /// The login name.
    pub name: String,
}

/// Result of `sandbox.login.remove`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxLoginRemoveResult.ts"))]
pub struct SandboxLoginRemoveResult {
    /// The login name.
    pub name: String,
    /// Whether a login was removed.
    pub removed: bool,
}

/// How often a session used one login, reported by `session.inspect`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "SandboxLoginUse.ts"))]
pub struct SandboxLoginUse {
    /// Requests forwarded for the session.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub requests: u64,
    /// Requests the login refused.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub refused: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_accepts_visible_ascii_and_refuses_everything_else() {
        assert_eq!("123456".len(), MIN_SANDBOX_SECRET_BYTES);
        assert_eq!(
            "a".repeat(MAX_SANDBOX_SECRET_BYTES).len(),
            MAX_SANDBOX_SECRET_BYTES
        );
        for valid in ["123456", "sk-abc_DEF.123~", "!\"#$%&'"] {
            let secret = SandboxSecret::new(valid).expect("visible ASCII secret is valid");
            assert_eq!(secret.as_str(), valid);
            assert_eq!(secret.len(), valid.len());
            assert!(!secret.is_empty());
        }
        for invalid in [
            String::new(),
            "12345".to_owned(),
            "a".repeat(MAX_SANDBOX_SECRET_BYTES + 1),
            "abc def".to_owned(),
            "abc\ndef".to_owned(),
            "abc\tdef".to_owned(),
            "abc\u{7f}def".to_owned(),
            "abc\u{0}def".to_owned(),
            "příliš".to_owned(),
        ] {
            assert!(
                SandboxSecret::new(invalid).is_err(),
                "secret must be refused"
            );
        }
    }

    #[test]
    fn secret_debug_never_shows_the_value_or_its_length() {
        let value = "sk-supersecret-42";
        let secret = SandboxSecret::new(value).expect("valid secret");
        let debug = format!("{secret:?}");
        assert_eq!(debug, "SandboxSecret(<redacted>)");
        assert!(!debug.contains(value));
        assert!(!debug.contains(&value.len().to_string()));
    }

    #[test]
    fn secret_serde_error_does_not_echo_the_value() {
        let bad = "bad value!";
        let error = serde_json::from_value::<SandboxSecret>(serde_json::json!(bad))
            .expect_err("an invalid secret is refused");
        assert!(!error.to_string().contains(bad));
    }

    #[test]
    fn secret_serde_round_trip() {
        let secret = SandboxSecret::new("sk-abc_DEF.123").expect("valid secret");
        let json = serde_json::to_string(&secret).expect("secret serializes");
        let back: SandboxSecret = serde_json::from_str(&json).expect("secret deserializes");
        assert_eq!(secret, back);
    }

    #[test]
    fn gemini_protocol_uses_the_gemini_wire_value() {
        let encoded = serde_json::to_string(&SandboxLoginProtocol::Gemini).expect("serialize");
        assert_eq!(encoded, "\"gemini\"");
        let decoded: SandboxLoginProtocol = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(decoded, SandboxLoginProtocol::Gemini);
    }

    #[test]
    fn add_params_round_trip() {
        let params = SandboxLoginAddParams {
            name: "work".to_owned(),
            source: SandboxLoginSource::ApiKey,
            protocol: Some(SandboxLoginProtocol::Anthropic),
            origin: Some("https://api.example.test".to_owned()),
            extra_paths: vec!["/v1/extra".to_owned()],
            auth: Some(SandboxLoginAuth::XApiKey),
            models: vec!["claude".to_owned()],
            no_key: false,
            replace: true,
            secret: Some(SandboxSecret::new("sk-abc_DEF.123").expect("valid secret")),
            expect: Some("digest".to_owned()),
            accept_claude_terms_risk: true,
            from_package: None,
        };
        let json = serde_json::to_string(&params).expect("params serialize");
        let back: SandboxLoginAddParams = serde_json::from_str(&json).expect("params deserialize");
        assert_eq!(params, back);
    }

    #[test]
    fn add_params_refuse_unknown_fields() {
        let error = serde_json::from_value::<SandboxLoginAddParams>(serde_json::json!({
            "name": "work",
            "source": "api_key",
            "surprise": true,
        }))
        .expect_err("an unknown field is refused");
        assert!(error.to_string().contains("surprise"));
    }

    #[test]
    fn add_result_proposed_round_trip() {
        let result = SandboxLoginAddResult::Proposed(SandboxLoginProposal {
            origin: "https://api.example.test".to_owned(),
            addresses: vec!["192.0.2.10:443".to_owned()],
            paths: vec!["logins/work.json".to_owned()],
            digest: "digest".to_owned(),
            terms_version: Some("v1".to_owned()),
            terms_text: Some("terms".to_owned()),
        });
        let json = serde_json::to_string(&result).expect("result serializes");
        let back: SandboxLoginAddResult = serde_json::from_str(&json).expect("result deserializes");
        assert_eq!(result, back);
    }

    #[test]
    fn add_result_saved_round_trip() {
        let result = SandboxLoginAddResult::Saved(SandboxLoginSummary {
            id: "login-1".to_owned(),
            name: "work".to_owned(),
            source: SandboxLoginSource::Gateway,
            protocol: SandboxLoginProtocol::OpenaiResponses,
            origin: "https://api.example.test".to_owned(),
            models: vec!["gpt".to_owned()],
            created_at: "2026-12-25T00:00:00Z".to_owned(),
            last_used_at: None,
        });
        let json = serde_json::to_string(&result).expect("result serializes");
        let back: SandboxLoginAddResult = serde_json::from_str(&json).expect("result deserializes");
        assert_eq!(result, back);
    }

    #[test]
    fn list_result_round_trip() {
        let result = SandboxLoginListResult {
            logins: vec![SandboxLoginSummary {
                id: "login-1".to_owned(),
                name: "work".to_owned(),
                source: SandboxLoginSource::ClaudeSubscription,
                protocol: SandboxLoginProtocol::OpenaiChat,
                origin: "https://api.example.test".to_owned(),
                models: Vec::new(),
                created_at: "2026-12-25T00:00:00Z".to_owned(),
                last_used_at: Some("2026-12-25T01:00:00Z".to_owned()),
            }],
        };
        let json = serde_json::to_string(&result).expect("result serializes");
        let back: SandboxLoginListResult =
            serde_json::from_str(&json).expect("result deserializes");
        assert_eq!(result, back);
    }

    #[test]
    fn remove_params_round_trip() {
        let params = SandboxLoginRemoveParams {
            name: "work".to_owned(),
        };
        let json = serde_json::to_string(&params).expect("params serialize");
        let back: SandboxLoginRemoveParams =
            serde_json::from_str(&json).expect("params deserialize");
        assert_eq!(params, back);
    }

    #[test]
    fn use_round_trip() {
        let value = SandboxLoginUse {
            requests: 12,
            refused: 3,
        };
        let json = serde_json::to_string(&value).expect("use serializes");
        let back: SandboxLoginUse = serde_json::from_str(&json).expect("use deserializes");
        assert_eq!(value, back);
    }

    #[test]
    fn unknown_variants_deserialize_to_unknown() {
        let wire = serde_json::json!("from_a_newer_daemon");
        let source: SandboxLoginSource = crate::tolerant::from_value(wire.clone())
            .expect("a tolerant decode maps an unknown source to Unknown");
        assert_eq!(source, SandboxLoginSource::Unknown);
        let protocol: SandboxLoginProtocol = crate::tolerant::from_value(wire.clone())
            .expect("a tolerant decode maps an unknown protocol to Unknown");
        assert_eq!(protocol, SandboxLoginProtocol::Unknown);
        let auth: SandboxLoginAuth = crate::tolerant::from_value(wire)
            .expect("a tolerant decode maps an unknown auth to Unknown");
        assert_eq!(auth, SandboxLoginAuth::Unknown);
    }

    #[test]
    fn unknown_variants_are_refused_outside_tolerant_decoding() {
        for error in [
            serde_json::from_str::<SandboxLoginSource>("\"from_a_newer_daemon\"").err(),
            serde_json::from_str::<SandboxLoginProtocol>("\"from_a_newer_daemon\"").err(),
            serde_json::from_str::<SandboxLoginAuth>("\"from_a_newer_daemon\"").err(),
        ] {
            assert!(error.is_some(), "a plain decode refuses an unknown value");
        }
    }
}
