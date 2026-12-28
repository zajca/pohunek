//! Login grants, exact guest route matching and request header filtering.
//!
//! A login file describes one upstream API credential a sandbox may reach. The
//! route matcher is intentionally conservative: methods and raw request targets
//! are compared byte for byte, without URL decoding or path normalisation, so a
//! request cannot smuggle an unauthorised target past the allowlist.

// Rust guideline compliant 2026-12-22

use std::fmt;
use std::net::IpAddr;

use serde::de::Error as _;
use serde::ser::Serializer;
use serde::{Deserialize, Deserializer, Serialize};
use zeroize::Zeroizing;

pub mod store;

#[cfg(feature = "roles")]
pub mod http;
#[cfg(feature = "roles")]
pub mod jail;
#[cfg(feature = "roles")]
pub mod leak;
#[cfg(feature = "roles")]
pub mod serve;
#[cfg(feature = "roles")]
pub mod upstream;

pub use store::{list, read, remove, write};

/// Marker compiled into every binary linking this crate with `stand-in-origins`,
/// even without `roles`, so release checks detect the test-only origin override
/// regardless of which roles a binary links.
#[cfg(feature = "stand-in-origins")]
#[used]
pub static STAND_IN_ORIGINS_MARKER: [u8; 24] = *b"pohunek-stand-in-origins";

/// Where the upstream credential comes from.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
    /// A personal API key.
    ApiKey,
    /// A gateway-issued credential.
    Gateway,
    /// A Claude subscription credential.
    ClaudeSubscription,
}

/// The wire protocol of an upstream login.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Protocol {
    /// The Responses API.
    Responses,
    /// The Chat Completions API.
    Chat,
    /// Anthropic Messages API.
    Anthropic,
    /// Google Gemini generateContent API.
    Gemini,
}

impl Protocol {
    /// The path prefix the sandbox guest uses for this protocol.
    #[must_use]
    pub const fn guest_prefix(self) -> &'static str {
        match self {
            Self::Gemini => "/v1beta",
            Self::Responses | Self::Chat | Self::Anthropic => "/v1",
        }
    }
}

/// How the upstream request carries the credential.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuthHeader {
    /// The protocol's default credential header.
    Default,
    /// Always use `Authorization: Bearer <credential>`.
    Bearer,
}

impl AuthHeader {
    /// The lower-case HTTP header name that receives the credential.
    #[must_use]
    pub const fn header_name(self, source: Source, protocol: Protocol) -> &'static str {
        match self {
            Self::Bearer => "authorization",
            Self::Default => {
                if matches!(source, Source::ClaudeSubscription) {
                    "authorization"
                } else {
                    match protocol {
                        Protocol::Anthropic => "x-api-key",
                        Protocol::Gemini => "x-goog-api-key",
                        Protocol::Responses | Protocol::Chat => "authorization",
                    }
                }
            }
        }
    }
}

/// A validated credential for a login grant.
#[derive(Clone, Eq, PartialEq)]
pub struct SandboxSecret(Zeroizing<String>);

impl SandboxSecret {
    /// Validates a credential as 6..=8192 bytes of visible ASCII and wraps it.
    ///
    /// # Errors
    ///
    /// Returns an error when the value is empty, too short, too long or holds
    /// anything but visible ASCII.
    pub fn new(value: impl Into<String>) -> Result<Self, LoginError> {
        let value = Zeroizing::new(value.into());
        let bytes = value.as_bytes();
        if bytes.len() < 6 || bytes.len() > 8192 {
            return Err(LoginError::InvalidSecret(
                "credential length must be between 6 and 8192 bytes",
            ));
        }
        if !bytes.iter().all(|byte| (0x21..=0x7e).contains(byte)) {
            return Err(LoginError::InvalidSecret(
                "credential must contain only visible ASCII characters",
            ));
        }
        Ok(Self(value))
    }

    /// Borrows the credential for the one place that must send it.
    #[must_use]
    pub fn expose_secret(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SandboxSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SandboxSecret(<redacted>)")
    }
}

impl Serialize for SandboxSecret {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.expose_secret())
    }
}

impl<'de> Deserialize<'de> for SandboxSecret {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(D::Error::custom)
    }
}

/// A parsed login file as stored on disk.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LoginFile {
    /// Format version; only `1` is accepted.
    pub format: u32,
    /// Stable login identifier.
    pub id: String,
    /// File stem of the login store entry.
    pub name: String,
    /// Credential source.
    pub source: Source,
    /// Upstream protocol.
    pub protocol: Protocol,
    /// Upstream origin, for example `https://api.openai.com`.
    pub origin: String,
    /// Path prefix below the origin.
    pub base_path: String,
    /// Extra paths the grant allows beyond the protocol routes.
    pub extra_paths: Vec<String>,
    /// Resolved addresses this login may reach.
    pub addresses: Vec<IpAddr>,
    /// Credential header selection.
    pub auth: AuthHeader,
    /// Models advertised by this login.
    pub models: Vec<String>,
    /// Credential; absent only in an unacknowledged or incomplete entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<SandboxSecret>,
    /// When the login was created.
    pub created_at: String,
    /// Owner acknowledgement marker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acknowledgement: Option<String>,
    /// Test-only stand-in origin, available with `stand-in-origins`.
    #[cfg(feature = "stand-in-origins")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_origin: Option<String>,
    /// Test-only stand-in CA, available with `stand-in-origins`.
    #[cfg(feature = "stand-in-origins")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_ca: Option<String>,
}

impl LoginFile {
    /// Checks the format version, name, required strings and protocol pairing.
    ///
    /// # Errors
    ///
    /// Returns an error when the entry is malformed or uses an unsupported
    /// format version or source/protocol pairing.
    pub fn validate(&self) -> Result<(), LoginError> {
        if self.format != 1 {
            return Err(LoginError::UnsupportedFormat(self.format));
        }
        if !valid_login_name(&self.name) {
            return Err(LoginError::InvalidName);
        }
        if self.id.is_empty() {
            return Err(LoginError::InvalidField("id"));
        }
        if self.origin.is_empty() {
            return Err(LoginError::InvalidField("origin"));
        }
        if !self.base_path.is_empty() && !self.base_path.starts_with('/') {
            return Err(LoginError::InvalidField("base_path"));
        }
        self.route_matcher().map(|_| ())
    }

    /// Compiles the exact guest route allowlist of this entry.
    ///
    /// # Errors
    ///
    /// Returns an error for an unsupported source/protocol pairing.
    pub fn route_matcher(&self) -> Result<RouteMatcher, LoginError> {
        RouteMatcher::compile_with_extra_paths(
            self.source,
            self.protocol,
            self.auth,
            &self.extra_paths,
        )
    }

    /// Builds the grant a sandbox uses to reach the upstream.
    ///
    /// # Errors
    ///
    /// Returns an error when the entry is invalid or a non-gateway entry has
    /// no secret.
    pub fn grant(&self) -> Result<Grant, LoginError> {
        self.validate()?;
        if self.secret.is_none() && self.source != Source::Gateway {
            return Err(LoginError::MissingSecret);
        }
        let credential = self.secret.clone();
        Ok(Grant {
            origin: self.origin.clone(),
            base_path: self.base_path.clone(),
            routes: self.route_matcher()?,
            credential,
            addresses: self.addresses.clone(),
        })
    }
}

/// The resolved permission a sandbox receives from one login.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Grant {
    /// Upstream origin.
    pub origin: String,
    /// Upstream base path.
    pub base_path: String,
    /// Exact guest route matcher.
    pub routes: RouteMatcher,
    /// Resolved upstream credential, absent for a gateway login without a key.
    pub credential: Option<SandboxSecret>,
    /// Addresses the sandbox may reach.
    pub addresses: Vec<IpAddr>,
}

/// The result of classifying a guest request target.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RouteDecision {
    /// The request matches an allowed route.
    Allowed(AllowedRoute),
    /// A known Hermes probe, answered with 404 and never forwarded.
    ProbeNotFound,
    /// Anything else, answered with 403.
    Forbidden,
}

/// An allowed route matched by [`RouteMatcher::classify`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AllowedRoute {
    /// Required HTTP method.
    pub method: String,
    /// Guest path template.
    pub template: String,
    /// Lower-case header that receives the credential.
    pub credential_header: &'static str,
}

/// Exact method and raw-target route allowlist.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RouteMatcher {
    routes: Vec<RoutePattern>,
    extra_routes: Vec<ExactRoute>,
    credential_header: &'static str,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ExactRoute {
    method: String,
    target: String,
}

impl RouteMatcher {
    /// Compiles the guest route allowlist for a source/protocol pairing.
    ///
    /// # Errors
    ///
    /// Returns an error when `ClaudeSubscription` is paired with a protocol
    /// other than Anthropic.
    pub fn compile(
        source: Source,
        protocol: Protocol,
        auth: AuthHeader,
    ) -> Result<Self, LoginError> {
        Self::compile_with_extra_paths(source, protocol, auth, &[])
    }

    /// Compiles the protocol routes together with exact `METHOD /path` extras.
    ///
    /// # Errors
    ///
    /// Returns an error for an unsupported source/protocol pairing or an extra
    /// path that is not a `METHOD /path` pair.
    pub fn compile_with_extra_paths(
        source: Source,
        protocol: Protocol,
        auth: AuthHeader,
        extra_paths: &[String],
    ) -> Result<Self, LoginError> {
        let templates = match (source, protocol) {
            (Source::ClaudeSubscription, Protocol::Anthropic) => CLAUDE_SUBSCRIPTION_ROUTES,
            (Source::ClaudeSubscription, _) => return Err(LoginError::InvalidSourceProtocol),
            (_, Protocol::Responses) => RESPONSES_ROUTES,
            (_, Protocol::Chat) => CHAT_ROUTES,
            (_, Protocol::Anthropic) => ANTHROPIC_ROUTES,
            (_, Protocol::Gemini) => GEMINI_ROUTES,
        };
        let routes = templates
            .iter()
            .map(|template| parse_pattern(template.method, template.template))
            .collect();
        let extra_routes = extra_paths
            .iter()
            .map(|spec| parse_exact_route(spec))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            routes,
            extra_routes,
            credential_header: auth.header_name(source, protocol),
        })
    }

    /// The lower-case header name that receives the credential upstream.
    #[must_use]
    pub const fn credential_header(&self) -> &'static str {
        self.credential_header
    }

    /// Classifies one raw guest method and target.
    #[must_use]
    pub fn classify(&self, method: &str, target: &str) -> RouteDecision {
        if HERMES_PROBES.contains(&target) {
            return RouteDecision::ProbeNotFound;
        }
        for route in &self.routes {
            if route.method == method && route.matches_target(target) {
                return RouteDecision::Allowed(AllowedRoute {
                    method: route.method.to_owned(),
                    template: route.template.to_owned(),
                    credential_header: self.credential_header,
                });
            }
        }
        for route in &self.extra_routes {
            if route.method == method && route.target == target {
                return RouteDecision::Allowed(AllowedRoute {
                    method: route.method.clone(),
                    template: route.target.clone(),
                    credential_header: self.credential_header,
                });
            }
        }
        RouteDecision::Forbidden
    }
}

/// Request headers that may cross the sandbox boundary.
pub const ALLOWED_REQUEST_HEADERS: &[&str] = &[
    "accept",
    "accept-encoding",
    "anthropic-beta",
    "anthropic-dangerous-direct-browser-access",
    "anthropic-version",
    "content-encoding",
    "content-type",
    "idempotency-key",
    "openai-beta",
    "user-agent",
    "x-app",
    "x-claude-1p-request-class",
    "x-goog-api-client",
    "x-stainless-arch",
    "x-stainless-lang",
    "x-stainless-os",
    "x-stainless-package-version",
    "x-stainless-retry-count",
    "x-stainless-runtime",
    "x-stainless-runtime-version",
    "x-stainless-timeout",
];

/// Headers that are always dropped, even if a future allowlist names them.
pub const DROPPED_REQUEST_HEADERS: &[&str] = &[
    "api-key",
    "authorization",
    "cookie",
    "forwarded",
    "openai-organization",
    "openai-project",
    "x-api-key",
    "x-goog-api-key",
];

/// Whether a request header is always dropped.
#[must_use]
pub fn is_dropped_request_header(name: &str) -> bool {
    DROPPED_REQUEST_HEADERS
        .iter()
        .any(|dropped| name.eq_ignore_ascii_case(dropped))
        || has_prefix_ignore_ascii_case(name, "proxy-")
        || has_prefix_ignore_ascii_case(name, "x-forwarded-")
}

/// Whether a request header may be forwarded upstream.
#[must_use]
pub fn request_header_allowed(name: &str) -> bool {
    !is_dropped_request_header(name)
        && (ALLOWED_REQUEST_HEADERS
            .iter()
            .any(|allowed| name.eq_ignore_ascii_case(allowed))
            || has_prefix_ignore_ascii_case(name, "x-claude-code-"))
}

/// Filters a request header list down to the headers that may be forwarded.
#[must_use]
pub fn filter_request_headers<'a, I>(headers: I) -> Vec<(&'a str, &'a str)>
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    headers
        .into_iter()
        .filter(|(name, _)| request_header_allowed(name))
        .collect()
}

fn has_prefix_ignore_ascii_case(value: &str, prefix: &str) -> bool {
    value
        .as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
}

/// Errors of login validation, route compilation and the login store.
#[derive(Debug, thiserror::Error)]
pub enum LoginError {
    /// The credential failed validation.
    #[error("invalid secret: {0}")]
    InvalidSecret(&'static str),
    /// The login name is not a safe file stem.
    #[error("invalid login name")]
    InvalidName,
    /// The login format version is not supported.
    #[error("unsupported login format {0}")]
    UnsupportedFormat(u32),
    /// The source and protocol cannot be combined.
    #[error("invalid source/protocol combination")]
    InvalidSourceProtocol,
    /// A required field is empty or malformed.
    #[error("invalid login field: {0}")]
    InvalidField(&'static str),
    /// A grant was requested for a non-gateway login without a secret.
    #[error("login has no secret")]
    MissingSecret,
    /// The store directory is not a directory.
    #[error("login store path is not a directory")]
    NotADirectory,
    /// The login file is a symlink.
    #[error("login file is a symlink")]
    Symlink,
    /// The login file is not a regular file.
    #[error("login file is not a regular file")]
    NotRegular,
    /// The login file is owned by another user.
    #[error("login file is not owned by the current user")]
    WrongOwner,
    /// The login file has more than one hard link.
    #[error("login file has multiple hard links")]
    HardLinks,
    /// The login file has a mode other than 0600.
    #[error("login file has unsafe mode {0:o}")]
    UnsafeMode(u32),
    /// The login file exceeds the 64 KiB limit.
    #[error("login file is too large")]
    TooLarge,
    /// Underlying filesystem or I/O failure.
    #[error("login store I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// JSON parsing or serialization failure.
    #[error("login store JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

fn valid_login_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

#[derive(Clone, Copy)]
struct RouteTemplate {
    method: &'static str,
    template: &'static str,
}

const RESPONSES_ROUTES: &[RouteTemplate] = &[
    RouteTemplate {
        method: "POST",
        template: "/v1/responses",
    },
    RouteTemplate {
        method: "GET",
        template: "/v1/models",
    },
];

const CHAT_ROUTES: &[RouteTemplate] = &[
    RouteTemplate {
        method: "POST",
        template: "/v1/chat/completions",
    },
    RouteTemplate {
        method: "GET",
        template: "/v1/models",
    },
];

const ANTHROPIC_ROUTES: &[RouteTemplate] = &[
    RouteTemplate {
        method: "POST",
        template: "/v1/messages",
    },
    RouteTemplate {
        method: "POST",
        template: "/v1/messages?beta=true",
    },
    RouteTemplate {
        method: "POST",
        template: "/v1/messages/count_tokens",
    },
    RouteTemplate {
        method: "POST",
        template: "/v1/messages/count_tokens?beta=true",
    },
    RouteTemplate {
        method: "GET",
        template: "/v1/models",
    },
];

const GEMINI_ROUTES: &[RouteTemplate] = &[
    RouteTemplate {
        method: "POST",
        template: "/v1beta/models/{model}:generateContent",
    },
    RouteTemplate {
        method: "POST",
        template: "/v1beta/models/{model}:streamGenerateContent?alt=sse",
    },
    RouteTemplate {
        method: "GET",
        template: "/v1beta/models",
    },
];

const CLAUDE_SUBSCRIPTION_ROUTES: &[RouteTemplate] = &[
    RouteTemplate {
        method: "POST",
        template: "/v1/messages?beta=true",
    },
    RouteTemplate {
        method: "POST",
        template: "/v1/messages/count_tokens?beta=true",
    },
];

const HERMES_PROBES: &[&str] = &[
    "/api/v1/models",
    "/api/tags",
    "/v1/props",
    "/props",
    "/version",
];

#[derive(Clone, Debug, Eq, PartialEq)]
struct RoutePattern {
    method: &'static str,
    template: &'static str,
    query: Option<&'static str>,
    segments: Vec<PathSegment>,
}

impl RoutePattern {
    fn matches_target(&self, target: &str) -> bool {
        let (path, query) = match target.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (target, None),
        };
        if query != self.query {
            return false;
        }
        let Some(rest) = path.strip_prefix('/') else {
            return false;
        };
        let mut target_segments = rest.split('/');
        for segment in &self.segments {
            let Some(target_segment) = target_segments.next() else {
                return false;
            };
            if !segment.matches(target_segment) {
                return false;
            }
        }
        target_segments.next().is_none()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum PathSegment {
    Literal(&'static str),
    Model {
        prefix: &'static str,
        suffix: &'static str,
    },
}

impl PathSegment {
    fn matches(&self, target: &str) -> bool {
        match self {
            Self::Literal(literal) => target == *literal,
            Self::Model { prefix, suffix } => {
                let Some(rest) = target.strip_prefix(prefix) else {
                    return false;
                };
                let Some(model) = rest.strip_suffix(suffix) else {
                    return false;
                };
                valid_model(model)
            }
        }
    }
}

fn valid_model(model: &str) -> bool {
    let bytes = model.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 || model == "." || model == ".." {
        return false;
    }
    bytes
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn parse_exact_route(spec: &str) -> Result<ExactRoute, LoginError> {
    let Some((method, target)) = spec.split_once(' ') else {
        return Err(LoginError::InvalidField("extra_paths"));
    };
    if method.is_empty()
        || !method.bytes().all(|byte| byte.is_ascii_uppercase())
        || !target.starts_with('/')
        || !target.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
    {
        return Err(LoginError::InvalidField("extra_paths"));
    }
    Ok(ExactRoute {
        method: method.to_owned(),
        target: target.to_owned(),
    })
}

fn parse_pattern(method: &'static str, template: &'static str) -> RoutePattern {
    let (path, query) = match template.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (template, None),
    };
    let rest = path
        .strip_prefix('/')
        .expect("route template starts with /");
    let segments = rest
        .split('/')
        .map(|segment| match segment.split_once("{model}") {
            Some((prefix, suffix)) => PathSegment::Model { prefix, suffix },
            None => PathSegment::Literal(segment),
        })
        .collect();
    RoutePattern {
        method,
        template,
        query,
        segments,
    }
}
