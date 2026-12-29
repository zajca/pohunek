// Rust guideline compliant 2026-12-25

//! Owner-only sandbox login store: add, list and remove login files.
//!
//! Login files live in `<data-dir>/sandbox/logins`, one file per login, written
//! atomically with mode 0600 by [`pohunek_sandbox::login::store`]. The service
//! validates the request, resolves the origin to the addresses the owner
//! confirms, and never returns the credential or its length.
//!
//! A login without a credential (`no_key`) is stored with `secret: None` and
//! `AuthHeader::Default`: the sandbox crate recognizes that mode by the absent
//! secret and sends no credential header upstream.

use std::env;
use std::fs;
use std::net::{IpAddr, ToSocketAddrs as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use ::time::format_description::well_known::Rfc3339;
use ::time::OffsetDateTime;
use pohunek_sandbox::login::store;
use pohunek_sandbox::login::{
    AuthHeader, LoginError, LoginFile, Protocol, RouteDecision, RouteMatcher,
    SandboxSecret as StoreSecret, Source,
};
use pohunek_sandbox::{ClaudeHandover, LoginUse};
use protocol::{
    ErrorClass, ProtocolError, SandboxLoginAddParams, SandboxLoginAddResult, SandboxLoginAuth,
    SandboxLoginListResult, SandboxLoginProposal, SandboxLoginProtocol, SandboxLoginRemoveParams,
    SandboxLoginRemoveResult, SandboxLoginSource, SandboxLoginSummary, SANDBOX_LOGIN_EXISTS_CODE,
    SANDBOX_LOGIN_NEEDS_CONFIRMATION_CODE, SANDBOX_LOGIN_NOT_ENABLED_CODE,
    SANDBOX_LOGIN_REFUSED_CODE,
};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

/// Version of the Claude subscription risk disclosure.
pub(crate) const CLAUDE_TERMS_VERSION: &str = "1";

/// Concise risk disclosure shown before a personal Claude subscription is
/// stored for use inside an isolated sandbox.
pub(crate) const CLAUDE_TERMS_TEXT: &str = "Using a personal Claude subscription inside an \
isolated sandbox sends your session credential through a local login proxy. Anthropic's \
terms state that developers \"may not collect, store, or intermediate Claude.ai credentials \
or session tokens\", and the provider may act without notice, including restricting or \
closing the account. See https://www.anthropic.com/legal/consumer-terms. Only continue if \
you accept that risk; to avoid it, use an API key with --api-key instead.";

/// Default origin of the Claude subscription login.
const CLAUDE_ORIGIN: &str = "https://api.anthropic.com";

/// Directory under the sandbox directory that holds the login files.
pub(crate) const LOGINS_DIRECTORY: &str = "logins";

/// Longest accepted login name, matching the sandbox store's file-stem rule.
const MAX_NAME_BYTES: usize = 128;

/// Longest accepted model identifier, in bytes.
///
/// Generous enough for provider-prefixed IDs (for example Bedrock or
/// `OpenRouter` names) while keeping rendered recipe files and CLI argument
/// vectors bounded.
const MAX_MODEL_BYTES: usize = 256;

/// Prefix of the acknowledgement marker saved for an accepted disclosure.
const CLAUDE_ACKNOWLEDGEMENT_PREFIX: &str = "claude-terms-v";

/// Routes the sandbox exists to serve, per source and protocol.
///
/// Only used to name the paths in a proposal; the sandbox crate's
/// [`RouteMatcher`] stays the authority on what is actually allowed.
const RESPONSES_PATHS: &[(&str, &str)] = &[("POST", "/v1/responses"), ("GET", "/v1/models")];
const CHAT_PATHS: &[(&str, &str)] = &[("POST", "/v1/chat/completions"), ("GET", "/v1/models")];
const ANTHROPIC_PATHS: &[(&str, &str)] = &[
    ("POST", "/v1/messages"),
    ("POST", "/v1/messages?beta=true"),
    ("POST", "/v1/messages/count_tokens"),
    ("POST", "/v1/messages/count_tokens?beta=true"),
    ("GET", "/v1/models"),
];
const GEMINI_PATHS: &[(&str, &str)] = &[
    ("POST", "/v1beta/models/model:generateContent"),
    ("POST", "/v1beta/models/model:streamGenerateContent?alt=sse"),
    ("GET", "/v1beta/models"),
];
const CLAUDE_SUBSCRIPTION_PATHS: &[(&str, &str)] = &[
    ("POST", "/v1/messages?beta=true"),
    ("POST", "/v1/messages/count_tokens?beta=true"),
];

/// Prefix of the digest domain separator.
const DIGEST_DOMAIN: &[u8] = b"pohunek-sandbox-login-v1\0";

/// Applies a matching `[[sandbox.proposal]]` entry from `definition` to a
/// `sandbox.login.add` request without storing anything until the owner
/// confirms the returned proposal digest (rows E7, E8).
///
/// # Errors
///
/// Returns `bad_request` when conflicting flags are combined with
/// `from_package`, or `sandbox_login_refused` when the runtime has no matching
/// proposal.
pub(crate) fn apply_package_proposal(
    mut params: SandboxLoginAddParams,
    definition: &crate::agent::host::RuntimeDefinition,
) -> Result<SandboxLoginAddParams, ProtocolError> {
    if params.origin.is_some()
        || params.protocol.is_some()
        || params.no_key
        || !matches!(params.source, SandboxLoginSource::ApiKey)
    {
        return Err(ProtocolError::bad_request(
            "--from-package cannot be combined with --origin, --protocol, --no-key or another login source",
        ));
    }
    let Some(recipe) = definition.sandbox() else {
        return Err(refused_error(
            &format!(
                "runtime `{}` declares no [sandbox] recipe",
                definition.runtime_id().as_str()
            ),
            "pass --api-key or --gateway directly",
        ));
    };
    let proposals = recipe.proposals();
    let proposal = match proposals.iter().find(|p| p.name() == params.name) {
        Some(found) => found,
        None if proposals.len() == 1 => &proposals[0],
        None if proposals.is_empty() => {
            return Err(refused_error(
                &format!(
                    "runtime `{}` declares no [[sandbox.proposal]] entry",
                    definition.runtime_id().as_str()
                ),
                "pass --api-key or --gateway directly",
            ));
        }
        None => {
            let names = proposals
                .iter()
                .map(crate::agent::host::SandboxProposal::name)
                .collect::<Vec<_>>()
                .join(", ");
            return Err(refused_error(
                &format!(
                    "runtime `{}` has no login proposal named `{}` (available: {names})",
                    definition.runtime_id().as_str(),
                    params.name
                ),
                "pass one of the listed proposal names",
            ));
        }
    };
    params.source = SandboxLoginSource::ApiKey;
    params.origin = Some(proposal.origin().to_owned());
    params.protocol = Some(wire_protocol(proposal.protocol()));
    if !proposal.paths().is_empty() {
        let mut merged = proposal.paths().to_vec();
        for path in params.extra_paths {
            if !merged.contains(&path) {
                merged.push(path);
            }
        }
        params.extra_paths = merged;
    }
    params.from_package = None;
    Ok(params)
}

/// Adds one sandbox login, asking the owner to confirm the resolved origin
/// before anything is written.
///
/// # Errors
///
/// Returns a `sandbox_login_refused` error for an unsupported source, an
/// invalid name or origin, or a non-public origin for an API key or Claude
/// subscription; `sandbox_login_exists` for an existing name without
/// `replace`; `sandbox_login_needs_confirmation` when the caller has to
/// confirm the proposal digest first; and a store error when the file cannot
/// be written.
pub(crate) fn add(
    dir: &Path,
    params: SandboxLoginAddParams,
) -> Result<SandboxLoginAddResult, ProtocolError> {
    add_with_resolver(dir, params, resolve_host_addrs)
}

/// [`add`] with the host name resolver supplied by the caller, so tests run
/// without DNS.
///
/// # Errors
///
/// See [`add`].
pub(crate) fn add_with_resolver<F>(
    dir: &Path,
    params: SandboxLoginAddParams,
    resolve: F,
) -> Result<SandboxLoginAddResult, ProtocolError>
where
    F: Fn(&str, u16) -> Result<Vec<IpAddr>, String>,
{
    let source = store_source(params.source)?;
    validate_name(&params.name)?;
    if path_exists(&login_path(dir, &params.name))? && !params.replace {
        return Err(ProtocolError::new(
            ErrorClass::Daemon,
            SANDBOX_LOGIN_EXISTS_CODE,
            format!("a sandbox login named `{}` already exists", params.name),
            Some("choose another name or pass --replace".to_owned()),
        ));
    }

    let plan = prepare(&params, source, &resolve)?;
    if !confirmed(&params, source, &plan)? {
        return Ok(SandboxLoginAddResult::Proposed(plan.proposal));
    }
    let secret = store_secret(source, params.no_key, params.secret)?;

    let terms = plan.terms();
    let file = LoginFile {
        format: 1,
        id: Uuid::now_v7().to_string(),
        name: params.name,
        source,
        protocol: plan.protocol,
        origin: plan.origin.canonical,
        base_path: plan.origin.base_path,
        extra_paths: plan.extra_paths,
        addresses: plan.addresses,
        auth: plan.auth,
        models: plan.models,
        secret,
        created_at: timestamp()?,
        acknowledgement: terms
            .map(|(version, _)| format!("{CLAUDE_ACKNOWLEDGEMENT_PREFIX}{version}")),
        #[cfg(feature = "stand-in-origins")]
        test_origin: None,
        #[cfg(feature = "stand-in-origins")]
        test_ca: None,
    };
    store::write(dir, &file).map_err(|error| store_error(&error))?;
    Ok(SandboxLoginAddResult::Saved(summary(&file)))
}

/// Lists every saved sandbox login, sorted by name, never carrying a secret.
///
/// # Errors
///
/// Returns a `sandbox_login_refused` error when the store directory or a login
/// file in it cannot be read.
pub(crate) fn list(dir: &Path) -> Result<SandboxLoginListResult, ProtocolError> {
    let files = store::list(dir).map_err(|error| store_error(&error))?;
    Ok(SandboxLoginListResult {
        logins: files.iter().map(summary).collect(),
    })
}

/// Removes one sandbox login by name.
///
/// # Errors
///
/// Returns a `sandbox_login_refused` error for an invalid name or a store that
/// cannot remove the file.
pub(crate) fn remove(
    dir: &Path,
    params: &SandboxLoginRemoveParams,
) -> Result<SandboxLoginRemoveResult, ProtocolError> {
    validate_name(&params.name)?;
    let removed = match store::remove(dir, &params.name) {
        Ok(()) => true,
        Err(LoginError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(store_error(&error)),
    };
    Ok(SandboxLoginRemoveResult {
        name: params.name.clone(),
        removed,
    })
}

/// The file of one login inside `dir`.
fn login_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.json"))
}

/// The login of `name`, as a sandbox uses it.
///
/// The file is read now, so a session that starts with it runs with the
/// credential and the grant the owner confirmed.
///
/// # Errors
///
/// Returns `bad_request` for a name that is not a safe file stem and
/// `sandbox_login_not_enabled` for a login that is not in the store.
pub(crate) fn use_of(dir: &Path, name: &str) -> Result<LoginUse, ProtocolError> {
    if !valid_name(name) {
        return Err(ProtocolError::bad_request(
            "a sandbox login name is 1 to 128 ASCII letters, digits, dots, underscores or dashes \
             without a leading dot",
        ));
    }
    let file = match store::read(dir, name) {
        Ok(file) => file,
        Err(LoginError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(not_enabled_error(name));
        }
        Err(error) => return Err(store_error(&error)),
    };
    login_use_from_file(dir, name, &file)
}

/// A login selected for a sandboxed agent session, with its optional first
/// configured model for `{model}` template substitution.
#[derive(Debug, Clone)]
pub(crate) struct SelectedLogin {
    pub(crate) name: String,
    pub(crate) login_use: LoginUse,
    pub(crate) model: Option<String>,
}

/// Chooses the login an agent with `recipe` uses.
///
/// - With `explicit`: reads that login and verifies the recipe accepts its
///   `(source, protocol)`; otherwise returns `sandbox_login_refused`.
/// - Without `explicit`: selects the single stored login matching `recipe`;
///   none returns `sandbox_login_not_enabled` with the setup command, and more
///   than one returns `sandbox_login_refused` naming the candidates and
///   `--login`.
///
/// # Errors
///
/// Returns `bad_request`, `sandbox_login_not_enabled`, or
/// `sandbox_login_refused`.
pub(crate) fn select_for_recipe(
    dir: &Path,
    explicit: Option<&str>,
    recipe: &crate::agent::host::SandboxRecipe,
) -> Result<SelectedLogin, ProtocolError> {
    if let Some(name) = explicit {
        if !valid_name(name) {
            return Err(ProtocolError::bad_request(
                "a sandbox login name is 1 to 128 ASCII letters, digits, dots, underscores or dashes \
                 without a leading dot",
            ));
        }
        let file = match store::read(dir, name) {
            Ok(file) => file,
            Err(LoginError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(not_enabled_error(name));
            }
            Err(error) => return Err(store_error(&error)),
        };
        if !recipe.accepts_login(file.source, file.protocol) {
            let refused_hint = if recipe.refused().is_empty() {
                "choose a login matching this agent's sandbox recipe with --login".to_owned()
            } else {
                let notes = recipe
                    .refused()
                    .iter()
                    .map(|entry| format!("{}: {}", entry.login(), entry.reason()))
                    .collect::<Vec<_>>()
                    .join("; ");
                format!("choose a supported login with --login ({notes})")
            };
            return Err(refused_error(
                &format!(
                    "sandbox login `{name}` ({:?}/{:?}) is not accepted by this agent's recipe",
                    file.source, file.protocol
                ),
                &refused_hint,
            ));
        }
        let login_use = login_use_from_file(dir, name, &file)?;
        return Ok(SelectedLogin {
            name: name.to_owned(),
            login_use,
            model: file.models.first().cloned(),
        });
    }
    let files = match store::list(dir) {
        Ok(files) => files,
        Err(LoginError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(store_error(&error)),
    };
    let matches: Vec<LoginFile> = files
        .into_iter()
        .filter(|file| recipe.accepts_login(file.source, file.protocol))
        .collect();
    match matches.as_slice() {
        [] => Err(ProtocolError::new(
            ErrorClass::Daemon,
            SANDBOX_LOGIN_NOT_ENABLED_CODE,
            "no enabled sandbox login matches this agent's recipe",
            Some("add one with `pohunek sandbox login add <name> ...`".to_owned()),
        )),
        [file] => {
            let login_use = login_use_from_file(dir, &file.name, file)?;
            Ok(SelectedLogin {
                name: file.name.clone(),
                login_use,
                model: file.models.first().cloned(),
            })
        }
        many => {
            let names = many
                .iter()
                .map(|file| file.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            Err(refused_error(
                &format!("multiple sandbox logins match this agent's recipe: {names}"),
                "select one with `--login <name>`",
            ))
        }
    }
}

fn login_use_from_file(
    dir: &Path,
    name: &str,
    file: &LoginFile,
) -> Result<LoginUse, ProtocolError> {
    let expected_acknowledgement = format!("{CLAUDE_ACKNOWLEDGEMENT_PREFIX}{CLAUDE_TERMS_VERSION}");
    if file.source == Source::ClaudeSubscription
        && file.acknowledgement.as_deref() != Some(expected_acknowledgement.as_str())
    {
        return Err(terms_not_enabled_error(name));
    }
    let handover = match file.source {
        Source::ClaudeSubscription => Some(claude_handover()?),
        Source::ApiKey | Source::Gateway => None,
    };
    let (origin, base_path) = match file.source {
        Source::ClaudeSubscription => (CLAUDE_ORIGIN.to_owned(), String::new()),
        Source::ApiKey | Source::Gateway => (file.origin.clone(), file.base_path.clone()),
    };
    Ok(LoginUse {
        path: login_path(dir, name),
        id: file.id.clone(),
        source: file.source,
        protocol: file.protocol,
        origin,
        base_path,
        addresses: file.addresses.clone(),
        handover,
    })
}

/// The host program and environment a Claude subscription handover runs with.
///
/// The supervisor's own environment belongs to the guest, so these values are
/// taken from the daemon's host here and passed through the plan instead of
/// the guest environment.
fn claude_handover() -> Result<ClaudeHandover, ProtocolError> {
    let refusal = |what: &str| {
        crate::sandbox_host::unavailable(what, "run `claude` on this computer and sign in")
    };
    let home = env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| refusal("the Claude handover cannot find the owner's home"))?;
    let path = env::var("PATH").unwrap_or_default();
    let program = find_program("claude", &path)
        .ok_or_else(|| refusal("the Claude handover cannot find `claude` on this computer"))?;
    let config_dir = env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    Ok(ClaudeHandover {
        program,
        home,
        config_dir,
        path,
    })
}

/// Finds an executable program in the given search path.
fn find_program(name: &str, path: &str) -> Option<PathBuf> {
    path.split(':')
        .filter(|entry| !entry.is_empty() && Path::new(entry).is_absolute())
        .find_map(|entry| {
            let candidate = Path::new(entry).join(name);
            let metadata = fs::metadata(&candidate).ok()?;
            (metadata.is_file() && metadata.permissions().mode() & 0o111 != 0).then_some(candidate)
        })
}

/// Whether the name is a safe file stem.
///
/// Mirrors the sandbox store's private `valid_login_name`: 1 to 128 bytes, no
/// leading dot, only ASCII letters, digits, dots, underscores and dashes.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// Everything the owner confirms about one candidate login.
struct Plan {
    /// Store protocol of the login.
    protocol: Protocol,
    /// The parsed upstream origin.
    origin: Origin,
    /// The resolved addresses the login may reach.
    addresses: Vec<IpAddr>,
    /// The credential header selection.
    auth: AuthHeader,
    /// Extra allowed paths beyond the protocol routes.
    extra_paths: Vec<String>,
    /// Models the login advertises.
    models: Vec<String>,
    /// The proposal handed to the owner.
    proposal: SandboxLoginProposal,
    /// The disclosure shown for a Claude subscription login.
    terms: Option<(String, String)>,
}

impl Plan {
    /// The disclosure shown for a Claude subscription login, when any.
    fn terms(&self) -> Option<(String, String)> {
        self.terms.clone()
    }
}

/// Validates the credential of the confirmed request.
fn store_secret(
    source: Source,
    no_key: bool,
    secret: Option<protocol::SandboxSecret>,
) -> Result<Option<StoreSecret>, ProtocolError> {
    if source == Source::ClaudeSubscription {
        if no_key {
            return Err(refused_error(
                "--no-key is only allowed for a gateway login",
                "pass a secret or use --gateway",
            ));
        }
        if secret.is_some() {
            return Err(refused_error(
                "a Claude subscription login holds no secret",
                "accept the terms without passing a key",
            ));
        }
        return Ok(None);
    }
    match (secret, no_key) {
        (None, true) => Ok(None),
        (Some(secret), false) => StoreSecret::new(secret.as_str().to_owned())
            .map(Some)
            .map_err(|error| {
                refused_error(
                    &format!("the secret is refused: {error}"),
                    "use 6 to 8192 visible ASCII characters",
                )
            }),
        (Some(_), true) => Err(refused_error(
            "--no-key and --secret cannot be combined",
            "pass one of them",
        )),
        (None, false) => Err(ProtocolError::new(
            ErrorClass::Daemon,
            SANDBOX_LOGIN_NEEDS_CONFIRMATION_CODE,
            "the login has no secret",
            Some("pass the secret or use --no-key for a gateway login".to_owned()),
        )),
    }
}

/// Validates that every configured model ID is safe for raw `{model}`
/// placeholder substitution in JSON, YAML, TOML, and argument arrays.
fn validate_models(models: &[String]) -> Result<(), ProtocolError> {
    for model in models {
        if !valid_model(model) {
            return Err(refused_error(
                &format!("{model:?} is not a valid model identifier"),
                "use non-empty printable model IDs (up to 256 bytes) without leading dashes, \
                 whitespace, quotes, backticks, backslashes, braces, or control characters",
            ));
        }
    }
    Ok(())
}

/// Whether a model ID is non-empty, bounded, printable, and free of
/// characters that break quoted recipe files, placeholder scanning, or CLI
/// option parsing.
fn valid_model(model: &str) -> bool {
    !model.is_empty()
        && model.len() <= MAX_MODEL_BYTES
        && !model.starts_with('-')
        && model.chars().all(|ch| {
            !ch.is_control()
                && !ch.is_whitespace()
                && !matches!(ch, '"' | '\'' | '`' | '\\' | '{' | '}')
        })
}

/// Validates the request and builds the candidate plan, without writing.
fn prepare<F>(
    params: &SandboxLoginAddParams,
    source: Source,
    resolve: &F,
) -> Result<Plan, ProtocolError>
where
    F: Fn(&str, u16) -> Result<Vec<IpAddr>, String>,
{
    validate_claude_request(params, source)?;
    validate_models(&params.models)?;
    let protocol = store_protocol(params.protocol.unwrap_or_else(|| default_protocol(source)))?;
    let raw_origin = params.origin.as_deref().unwrap_or(match source {
        Source::ClaudeSubscription => CLAUDE_ORIGIN,
        Source::ApiKey | Source::Gateway => "",
    });
    let origin = parse_origin(source, raw_origin)?;
    let addresses = resolve_addresses(source, &origin, resolve)?;
    let auth = auth_header(source, protocol, params)?;
    let extra_paths = normalized_paths(params.extra_paths.clone())?;
    let matcher = RouteMatcher::compile_with_extra_paths(source, protocol, auth, &extra_paths)
        .map_err(|error| {
            refused_error(
                &format!("the login is refused: {error}"),
                "check the login source and protocol",
            )
        })?;
    let paths = proposal_paths(source, protocol, &matcher, &extra_paths);
    let digest = proposal_digest(&DigestInput {
        source,
        protocol,
        origin: &origin.canonical,
        base_path: &origin.base_path,
        extra_paths: &extra_paths,
        addresses: &addresses,
        auth,
        models: &params.models,
        no_key: params.no_key,
    });
    let terms = (source == Source::ClaudeSubscription).then(|| {
        (
            CLAUDE_TERMS_VERSION.to_owned(),
            CLAUDE_TERMS_TEXT.to_owned(),
        )
    });
    let proposal = SandboxLoginProposal {
        origin: origin.canonical.clone(),
        addresses: addresses.iter().map(ToString::to_string).collect(),
        paths,
        digest,
        terms_version: terms.as_ref().map(|(version, _)| version.clone()),
        terms_text: terms.as_ref().map(|(_, text)| text.clone()),
    };
    Ok(Plan {
        protocol,
        origin,
        addresses,
        auth,
        extra_paths,
        models: params.models.clone(),
        proposal,
        terms,
    })
}

/// Whether the owner confirmed the candidate login, before any write.
///
/// Returns `Ok(false)` when the caller has to show the proposal first: a
/// Claude subscription before its terms risk is accepted, or a request that
/// names neither a secret nor a confirmation digest. A request that names a
/// digest other than the candidate's is refused, not proposed again.
fn confirmed(
    params: &SandboxLoginAddParams,
    source: Source,
    plan: &Plan,
) -> Result<bool, ProtocolError> {
    if source == Source::ClaudeSubscription && !params.accept_claude_terms_risk {
        return Ok(false);
    }
    if params.expect.is_none() && params.secret.is_none() && !params.no_key {
        return Ok(false);
    }
    if params.expect.as_deref() == Some(plan.proposal.digest.as_str()) {
        return Ok(true);
    }
    Err(confirmation_error(&plan.proposal))
}

/// Resolves one host name to the addresses the login may reach.
fn resolve_host_addrs(host: &str, port: u16) -> Result<Vec<IpAddr>, String> {
    let resolved: Vec<IpAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|error| error.to_string())?
        .map(|address| address.ip().to_canonical())
        .collect();
    Ok(resolved)
}

/// A parsed origin of one login.
struct Origin {
    /// The origin exactly as stored in the login file.
    canonical: String,
    /// The host name without brackets, for resolution.
    host: String,
    /// The port, or the scheme's default.
    port: u16,
    /// The optional path prefix below the origin.
    base_path: String,
}

/// Parses and validates the origin of a login.
fn parse_origin(source: Source, raw: &str) -> Result<Origin, ProtocolError> {
    if raw.is_empty() {
        return Err(refused_error(
            "the origin is missing",
            "pass an origin such as https://api.example.com",
        ));
    }
    if raw.contains('@') {
        return Err(refused_error(
            "the origin must not carry user information",
            "remove anything before the host name",
        ));
    }
    if raw.contains('?') || raw.contains('#') {
        return Err(refused_error(
            "the origin must not carry a query or a fragment",
            "use a bare origin",
        ));
    }
    let Some((scheme, rest)) = raw.split_once("://") else {
        return Err(refused_error(
            "the origin has no scheme",
            "use an origin such as https://api.example.com",
        ));
    };
    if !matches!(scheme, "https" | "http") {
        return Err(refused_error(
            "the origin scheme is not supported",
            "use https",
        ));
    }
    let default_port = if scheme == "https" { 443 } else { 80 };
    if source != Source::Gateway && scheme != "https" {
        return Err(refused_error(
            "an API key or Claude subscription login requires https",
            "use an https origin",
        ));
    }

    let (authority, base_path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, format!("/{path}")),
        None => (rest, String::new()),
    };
    if authority.is_empty() {
        return Err(refused_error(
            "the origin has no host",
            "use an origin such as https://api.example.com",
        ));
    }
    let (host, port) = split_authority(authority, default_port)?;
    if host.is_empty() {
        return Err(refused_error(
            "the origin has no host",
            "use an origin such as https://api.example.com",
        ));
    }
    let with_port = if authority.ends_with(&format!(":{port}")) {
        authority.to_owned()
    } else {
        format!("{authority}:{port}")
    };
    Ok(Origin {
        canonical: format!("{scheme}://{with_port}"),
        host,
        port,
        base_path,
    })
}

/// Splits one origin authority into the host and the port.
fn split_authority(authority: &str, default_port: u16) -> Result<(String, u16), ProtocolError> {
    if let Some(bracketed) = authority.strip_prefix('[') {
        let Some((host, tail)) = bracketed.split_once(']') else {
            return Err(refused_error(
                "the origin host is malformed",
                "use a bracketed IPv6 literal or a name",
            ));
        };
        let port = if tail.is_empty() {
            default_port
        } else {
            let Some(port) = tail.strip_prefix(':') else {
                return Err(refused_error(
                    "the origin authority is malformed",
                    "use an origin such as https://[::1]:443",
                ));
            };
            parse_port(port)?
        };
        return Ok((host.to_owned(), port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => Ok((host.to_owned(), parse_port(port)?)),
        None => Ok((authority.to_owned(), default_port)),
    }
}

/// Parses one explicit port.
fn parse_port(port: &str) -> Result<u16, ProtocolError> {
    if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(refused_error(
            "the origin port is not a number",
            "use a numeric port between 1 and 65535",
        ));
    }
    let parsed: u16 = port.parse().map_err(|_unparsed| {
        refused_error(
            "the origin port is out of range",
            "use a numeric port between 1 and 65535",
        )
    })?;
    if parsed == 0 {
        return Err(refused_error(
            "the origin port is zero",
            "use a numeric port between 1 and 65535",
        ));
    }
    Ok(parsed)
}

/// Resolves the origin, sorts and deduplicates the addresses, and refuses
/// non-public addresses for an API key or Claude subscription.
fn resolve_addresses<F>(
    source: Source,
    origin: &Origin,
    resolve: &F,
) -> Result<Vec<IpAddr>, ProtocolError>
where
    F: Fn(&str, u16) -> Result<Vec<IpAddr>, String>,
{
    let resolved = resolve(&origin.host, origin.port).map_err(|what| {
        refused_error(
            &format!(
                "the origin {} could not be resolved: {what}",
                origin.canonical
            ),
            "use an origin whose name resolves to an address",
        )
    })?;
    let mut addresses: Vec<IpAddr> = resolved.iter().map(IpAddr::to_canonical).collect();
    addresses.sort();
    addresses.dedup();
    if addresses.is_empty() {
        return Err(refused_error(
            "the origin resolved to no address",
            "use an origin whose name resolves to an address",
        ));
    }
    if source == Source::Gateway {
        for address in &addresses {
            if let Some(class) = gateway_address_refusal(*address) {
                return Err(refused_error(
                    &format!("the gateway origin address {address} is refused: {class}"),
                    "use a gateway address that is not link-local, multicast or unspecified",
                ));
            }
        }
    } else {
        for address in &addresses {
            if let Err(refusal) = pohunek_sandbox::egress::check_class(*address) {
                return Err(refused_error(
                    &format!("the origin address {address} is refused: {refusal}"),
                    "use a public origin address",
                ));
            }
        }
    }
    Ok(addresses)
}

/// The refused class of a gateway address, when it is one the gateway may not reach.
fn gateway_address_refusal(address: IpAddr) -> Option<&'static str> {
    match address.to_canonical() {
        IpAddr::V4(address) => {
            if address.is_unspecified() {
                Some("unspecified")
            } else if address.is_link_local() {
                Some("link-local")
            } else if address.is_multicast() {
                Some("multicast")
            } else {
                None
            }
        }
        IpAddr::V6(address) => {
            if address.is_unspecified() {
                Some("unspecified")
            } else if address.segments()[0] & 0xffc0 == 0xfe80 {
                Some("link-local")
            } else if address.is_multicast() {
                Some("multicast")
            } else {
                None
            }
        }
    }
}

/// Refuses caller overrides a Claude subscription login may not carry.
fn validate_claude_request(
    params: &SandboxLoginAddParams,
    source: Source,
) -> Result<(), ProtocolError> {
    if source != Source::ClaudeSubscription {
        return Ok(());
    }
    if params.origin.is_some() {
        return Err(refused_error(
            "a Claude subscription login always uses https://api.anthropic.com",
            "remove --origin and use --claude-subscription",
        ));
    }
    if !params.extra_paths.is_empty() {
        return Err(refused_error(
            "a Claude subscription login allows no extra paths",
            "remove --path",
        ));
    }
    if params.auth.is_some() {
        return Err(refused_error(
            "a Claude subscription login chooses no auth mode",
            "remove --auth",
        ));
    }
    if let Some(protocol) = params.protocol {
        if protocol != SandboxLoginProtocol::Anthropic {
            return Err(refused_error(
                "a Claude subscription login only speaks the anthropic protocol",
                "remove --protocol or use anthropic",
            ));
        }
    }
    Ok(())
}

/// The protocol a login speaks when the request names none.
fn default_protocol(source: Source) -> SandboxLoginProtocol {
    match source {
        Source::ClaudeSubscription => SandboxLoginProtocol::Anthropic,
        Source::ApiKey | Source::Gateway => SandboxLoginProtocol::OpenaiResponses,
    }
}

/// Maps a wire source onto the store source, refusing unsupported ones.
fn store_source(source: SandboxLoginSource) -> Result<Source, ProtocolError> {
    match source {
        SandboxLoginSource::ApiKey => Ok(Source::ApiKey),
        SandboxLoginSource::Gateway => Ok(Source::Gateway),
        SandboxLoginSource::ClaudeSubscription => Ok(Source::ClaudeSubscription),
        SandboxLoginSource::OpenaiPlan => Err(refused_error(
            "the ChatGPT plan is not available in this release: it could not be tested with a \
paid plan. Use --api-key or --gateway",
            "pass --api-key or --gateway",
        )),
        SandboxLoginSource::Unknown => Err(refused_error(
            "the login source is not known to this daemon",
            "upgrade Pohunek or pass --api-key or --gateway",
        )),
    }
}

/// Maps a wire protocol onto the store protocol, refusing unknown ones.
fn store_protocol(protocol: SandboxLoginProtocol) -> Result<Protocol, ProtocolError> {
    match protocol {
        SandboxLoginProtocol::Anthropic => Ok(Protocol::Anthropic),
        SandboxLoginProtocol::OpenaiResponses => Ok(Protocol::Responses),
        SandboxLoginProtocol::OpenaiChat => Ok(Protocol::Chat),
        SandboxLoginProtocol::Gemini => Ok(Protocol::Gemini),
        SandboxLoginProtocol::Unknown => Err(refused_error(
            "the login protocol is not known to this daemon",
            "upgrade Pohunek or pass a supported protocol",
        )),
    }
}

/// Maps the store protocol of a login file back for the summary.
fn wire_protocol(protocol: Protocol) -> SandboxLoginProtocol {
    match protocol {
        Protocol::Anthropic => SandboxLoginProtocol::Anthropic,
        Protocol::Responses => SandboxLoginProtocol::OpenaiResponses,
        Protocol::Chat => SandboxLoginProtocol::OpenaiChat,
        Protocol::Gemini => SandboxLoginProtocol::Gemini,
    }
}

/// Maps the store source of a login file back for the summary.
fn wire_source(source: Source) -> SandboxLoginSource {
    match source {
        Source::ApiKey => SandboxLoginSource::ApiKey,
        Source::Gateway => SandboxLoginSource::Gateway,
        Source::ClaudeSubscription => SandboxLoginSource::ClaudeSubscription,
    }
}

/// Whether the name is a safe file stem.
///
/// Mirrors the sandbox store's private `valid_login_name`: 1 to 128 bytes, no
/// leading dot, only ASCII letters, digits, dots, underscores and dashes.
fn validate_name(name: &str) -> Result<(), ProtocolError> {
    if valid_name(name) {
        Ok(())
    } else {
        Err(refused_error(
            &format!("`{name}` is not a valid sandbox login name"),
            "use 1 to 128 ASCII letters, digits, dots, underscores or dashes without a leading dot",
        ))
    }
}

/// Whether the login file exists, without following a symbolic link.
fn path_exists(path: &Path) -> Result<bool, ProtocolError> {
    match fs::symlink_metadata(path) {
        Ok(_metadata) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(refused_error(
            &format!("the existing login could not be checked: {error}"),
            "check the logins directory permissions",
        )),
    }
}

/// The credential header selection of a login.
fn auth_header(
    source: Source,
    protocol: Protocol,
    params: &SandboxLoginAddParams,
) -> Result<AuthHeader, ProtocolError> {
    if params.no_key {
        if source != Source::Gateway {
            return Err(refused_error(
                "--no-key is only allowed for a gateway login",
                "pass a secret or use --gateway",
            ));
        }
        if params.secret.is_some() {
            return Err(refused_error(
                "--no-key and --secret cannot be combined",
                "pass one of them",
            ));
        }
        return Ok(AuthHeader::Default);
    }
    match params.auth {
        Some(SandboxLoginAuth::XApiKey) => {
            if matches!(protocol, Protocol::Responses | Protocol::Chat) {
                return Err(refused_error(
                    "the x-api-key auth mode is not supported by an OpenAI protocol",
                    "use --auth bearer or omit --auth",
                ));
            }
            Ok(AuthHeader::Default)
        }
        Some(SandboxLoginAuth::Bearer) => Ok(AuthHeader::Bearer),
        Some(SandboxLoginAuth::None) => {
            if source != Source::Gateway {
                return Err(refused_error(
                    "the `none` auth mode is only allowed for a gateway login",
                    "pass a credential header mode or use --gateway",
                ));
            }
            if params.secret.is_some() {
                return Err(refused_error(
                    "the `none` auth mode cannot carry a secret",
                    "pass no secret or use --no-key",
                ));
            }
            Ok(AuthHeader::Default)
        }
        Some(SandboxLoginAuth::Unknown) => Err(refused_error(
            "the credential header mode is not known to this daemon",
            "upgrade Pohunek or pass bearer or x_api_key",
        )),
        None => Ok(default_auth(source, protocol)),
    }
}

/// The credential header a login uses when the request names none.
fn default_auth(source: Source, protocol: Protocol) -> AuthHeader {
    match (source, protocol) {
        (Source::ClaudeSubscription, _) | (_, Protocol::Responses | Protocol::Chat) => {
            AuthHeader::Bearer
        }
        (_, Protocol::Anthropic | Protocol::Gemini) => AuthHeader::Default,
    }
}

/// Parses and canonicalizes the extra routes in `METHOD /path` form.
fn normalized_paths(paths: Vec<String>) -> Result<Vec<String>, ProtocolError> {
    paths
        .into_iter()
        .map(|route| normalized_route(&route))
        .collect()
}

/// Validates one `METHOD /path` route and returns its canonical form.
fn normalized_route(route: &str) -> Result<String, ProtocolError> {
    let Some((method, target)) = route.split_once(' ') else {
        return Err(refused_error(
            &format!("`{route}` is not a `METHOD /path` route"),
            "pass routes such as `GET /v1/models`",
        ));
    };
    if method.is_empty()
        || !method.bytes().all(|byte| byte.is_ascii_uppercase())
        || !target.starts_with('/')
        || !target.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
    {
        return Err(refused_error(
            &format!("`{route}` is not a valid `METHOD /path` route"),
            "use an uppercase method and an absolute path of visible ASCII",
        ));
    }
    Ok(format!("{method} {target}"))
}

/// The paths a proposal names for one candidate login.
fn proposal_paths(
    source: Source,
    protocol: Protocol,
    matcher: &RouteMatcher,
    extra_paths: &[String],
) -> Vec<String> {
    let templates = match (source, protocol) {
        (Source::ClaudeSubscription, _) => CLAUDE_SUBSCRIPTION_PATHS,
        (_, Protocol::Responses) => RESPONSES_PATHS,
        (_, Protocol::Chat) => CHAT_PATHS,
        (_, Protocol::Anthropic) => ANTHROPIC_PATHS,
        (_, Protocol::Gemini) => GEMINI_PATHS,
    };
    let mut paths = Vec::new();
    for (method, target) in templates {
        if matches!(matcher.classify(method, target), RouteDecision::Allowed(_)) {
            let route = format!("{method} {target}");
            if !paths.contains(&route) {
                paths.push(route);
            }
        }
    }
    for route in extra_paths {
        let Some((method, target)) = route.split_once(' ') else {
            continue;
        };
        if matches!(matcher.classify(method, target), RouteDecision::Allowed(_))
            && !paths.contains(route)
        {
            paths.push(route.clone());
        }
    }
    paths
}

/// The fields that take part in the proposal digest.
struct DigestInput<'a> {
    source: Source,
    protocol: Protocol,
    origin: &'a str,
    base_path: &'a str,
    extra_paths: &'a [String],
    addresses: &'a [IpAddr],
    auth: AuthHeader,
    models: &'a [String],
    no_key: bool,
}

/// A deterministic SHA-256 digest over everything the owner confirms.
fn proposal_digest(input: &DigestInput<'_>) -> String {
    let mut hash = Sha256::new();
    hash.update(DIGEST_DOMAIN);
    update_field(&mut hash, "source", source_name(input.source));
    update_field(&mut hash, "protocol", protocol_name(input.protocol));
    update_field(&mut hash, "origin", input.origin);
    update_field(&mut hash, "base_path", input.base_path);
    update_list(&mut hash, "extra_paths", input.extra_paths);
    update_field(
        &mut hash,
        "addresses",
        &input
            .addresses
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(","),
    );
    update_field(&mut hash, "auth", auth_name(input.auth));
    update_list(&mut hash, "models", input.models);
    update_field(&mut hash, "no_key", if input.no_key { "1" } else { "0" });
    hexadecimal(&hash.finalize())
}

/// The stable name of one login source in the digest.
fn source_name(source: Source) -> &'static str {
    match source {
        Source::ApiKey => "api-key",
        Source::Gateway => "gateway",
        Source::ClaudeSubscription => "claude-subscription",
    }
}

/// The stable name of one protocol in the digest.
fn protocol_name(protocol: Protocol) -> &'static str {
    match protocol {
        Protocol::Responses => "responses",
        Protocol::Chat => "chat",
        Protocol::Anthropic => "anthropic",
        Protocol::Gemini => "gemini",
    }
}

/// The stable name of one credential header selection in the digest.
fn auth_name(auth: AuthHeader) -> &'static str {
    match auth {
        AuthHeader::Default => "default",
        AuthHeader::Bearer => "bearer",
    }
}

/// Appends one named field to the digest with a length prefix.
fn update_field(hash: &mut Sha256, name: &str, value: &str) {
    hash.update(name.as_bytes());
    hash.update(b"=");
    hash.update(value.len().to_string().as_bytes());
    hash.update(b":");
    hash.update(value.as_bytes());
    hash.update(b"\n");
}

/// Appends one list field to the digest.
fn update_list(hash: &mut Sha256, name: &str, values: &[String]) {
    hash.update(name.as_bytes());
    hash.update(b"=[");
    for value in values {
        hash.update(value.len().to_string().as_bytes());
        hash.update(b":");
        hash.update(value.as_bytes());
        hash.update(b",");
    }
    hash.update(b"]\n");
}

/// A hexadecimal SHA-256 digest.
fn hexadecimal(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

/// Builds the confirmation error naming what the owner would approve.
fn confirmation_error(proposal: &SandboxLoginProposal) -> ProtocolError {
    let addresses = proposal.addresses.join(", ");
    let paths = proposal.paths.join(", ");
    ProtocolError::new(
        ErrorClass::Daemon,
        SANDBOX_LOGIN_NEEDS_CONFIRMATION_CODE,
        format!(
            "confirm the login for {} with addresses {addresses} and paths {paths}",
            proposal.origin
        ),
        Some(format!("pass --expect {}", proposal.digest)),
    )
}

/// A `sandbox_login_refused` error with its one remedy.
fn refused_error(what: &str, remedy: &str) -> ProtocolError {
    ProtocolError::new(
        ErrorClass::Daemon,
        SANDBOX_LOGIN_REFUSED_CODE,
        what,
        Some(remedy.to_owned()),
    )
}

/// A `sandbox_login_not_enabled` error naming the login that is missing.
fn not_enabled_error(name: &str) -> ProtocolError {
    ProtocolError::new(
        ErrorClass::Daemon,
        SANDBOX_LOGIN_NOT_ENABLED_CODE,
        format!("there is no sandbox login named `{name}`"),
        Some(format!(
            "store it again with `pohunek sandbox login add {name}`"
        )),
    )
}

/// A `sandbox_login_not_enabled` error for a Claude login without current terms.
fn terms_not_enabled_error(name: &str) -> ProtocolError {
    ProtocolError::new(
        ErrorClass::Daemon,
        SANDBOX_LOGIN_NOT_ENABLED_CODE,
        format!(
            "the Claude subscription login `{name}` has not accepted terms version \
             {CLAUDE_TERMS_VERSION}"
        ),
        Some(format!(
            "remove and re-add it with `pohunek sandbox login add {name} --claude-subscription`"
        )),
    )
}

/// The protocol error of a failed store operation.
fn store_error(error: &LoginError) -> ProtocolError {
    refused_error(
        &format!("the sandbox login store failed: {error}"),
        "check the logins directory and try again",
    )
}

/// The summary of one stored login.
fn summary(file: &LoginFile) -> SandboxLoginSummary {
    SandboxLoginSummary {
        id: file.id.clone(),
        name: file.name.clone(),
        source: wire_source(file.source),
        protocol: wire_protocol(file.protocol),
        origin: file.origin.clone(),
        models: file.models.clone(),
        created_at: file.created_at.clone(),
        last_used_at: None,
    }
}

/// The current time as an RFC 3339 UTC timestamp.
fn timestamp() -> Result<String, ProtocolError> {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .map_err(|_format| {
            refused_error(
                "the timestamp could not be formatted",
                "report this request",
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    const SECRET: &str = "sk-test-0123456789abcdef";
    const PUBLIC_ADDRESS: Ipv4Addr = Ipv4Addr::new(93, 184, 216, 34);

    #[allow(
        clippy::unnecessary_wraps,
        reason = "the resolver contract is fallible; an offline fixture never fails"
    )]
    fn offline(host: &str, _port: u16) -> Result<Vec<IpAddr>, String> {
        if let Ok(address) = host.parse::<IpAddr>() {
            return Ok(vec![address]);
        }
        Ok(vec![IpAddr::V4(PUBLIC_ADDRESS)])
    }

    fn params(name: &str, source: SandboxLoginSource) -> SandboxLoginAddParams {
        SandboxLoginAddParams {
            name: name.to_owned(),
            source,
            protocol: None,
            origin: None,
            extra_paths: Vec::new(),
            auth: None,
            models: Vec::new(),
            no_key: false,
            replace: false,
            secret: None,
            expect: None,
            accept_claude_terms_risk: false,
            from_package: None,
        }
    }

    fn api_key_params(name: &str) -> SandboxLoginAddParams {
        let mut params = params(name, SandboxLoginSource::ApiKey);
        params.origin = Some("https://api.example.com".to_owned());
        params.secret = Some(protocol::SandboxSecret::new(SECRET).expect("valid secret"));
        params
    }

    /// The digest the daemon names in a confirmation error.
    fn digest_from_error(error: &ProtocolError) -> String {
        let recover = error.recover.as_deref().expect("a remedy names the digest");
        recover
            .strip_prefix("pass --expect ")
            .expect("the remedy names --expect")
            .to_owned()
    }

    fn login_dir(temp: &tempfile::TempDir) -> PathBuf {
        temp.path().join("logins")
    }

    fn save(dir: &Path, mut params: SandboxLoginAddParams) -> SandboxLoginSummary {
        let error = add_with_resolver(dir, params.clone(), offline)
            .expect_err("the first add asks for confirmation");
        assert_eq!(error.code, SANDBOX_LOGIN_NEEDS_CONFIRMATION_CODE);
        params.expect = Some(digest_from_error(&error));
        match add_with_resolver(dir, params, offline).expect("saved") {
            SandboxLoginAddResult::Saved(summary) => summary,
            other @ SandboxLoginAddResult::Proposed(_) => {
                panic!("expected a saved login, got {other:?}")
            }
        }
    }

    #[test]
    fn add_with_matching_digest_writes_private_file() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let dir = login_dir(&temp);
        let error = add_with_resolver(&dir, api_key_params("work"), offline)
            .expect_err("missing expect asks for confirmation");
        assert_eq!(error.code, SANDBOX_LOGIN_NEEDS_CONFIRMATION_CODE);
        let message = error.msg.clone();
        assert!(message.contains("https://api.example.com:443"), "{message}");
        assert!(message.contains(&PUBLIC_ADDRESS.to_string()), "{message}");
        assert!(message.contains("/v1/responses"), "{message}");
        let mut params = api_key_params("work");
        params.expect = Some(digest_from_error(&error));
        let saved = add_with_resolver(&dir, params, offline).expect("saved");
        assert!(matches!(saved, SandboxLoginAddResult::Saved(_)));
        let path = dir.join("work.json");
        assert_eq!(
            fs::symlink_metadata(&dir)
                .expect("dir exists")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::symlink_metadata(&path)
                .expect("file exists")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn add_without_secret_or_expect_proposes_the_login() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let dir = login_dir(&temp);
        let mut request = api_key_params("work");
        request.secret = None;
        let result = add_with_resolver(&dir, request, offline).expect("proposal");
        let SandboxLoginAddResult::Proposed(proposal) = result else {
            panic!("expected a proposal, got {result:?}");
        };
        assert_eq!(proposal.origin, "https://api.example.com:443");
        assert_eq!(proposal.addresses, vec![PUBLIC_ADDRESS.to_string()]);
        assert_eq!(proposal.paths, vec!["POST /v1/responses", "GET /v1/models"]);
        assert!(proposal.terms_version.is_none());
        assert!(!dir.join("work.json").exists());
    }

    #[test]
    fn list_never_carries_the_secret_or_its_length() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let dir = login_dir(&temp);
        let saved = save(&dir, api_key_params("work"));
        assert_eq!(saved.name, "work");
        assert_eq!(saved.source, SandboxLoginSource::ApiKey);
        let listed = list(&dir).expect("list");
        assert_eq!(listed.logins.len(), 1);
        let json = serde_json::to_string(&listed).expect("json");
        assert!(!json.contains(SECRET));
        assert!(!format!("{listed:?}").contains(SECRET));
        // A length of a credential would be a number of its own; the summary
        // carries none. The text of the other fields is checked field by
        // field: the id is random and says nothing about the credential.
        let listed = serde_json::to_value(&listed).expect("json");
        let login = listed["logins"][0].as_object().expect("a login");
        for (field, value) in login {
            if field == "id" {
                continue;
            }
            assert!(!value.is_number(), "{field} carries a number");
            let text = value.to_string();
            assert!(!text.contains(SECRET), "{field} carries the secret");
        }
    }

    #[test]
    fn add_with_stale_expect_refuses_and_writes_nothing() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let dir = login_dir(&temp);
        let mut params = api_key_params("work");
        params.expect = Some("stale".to_owned());
        let error = add_with_resolver(&dir, params, offline).expect_err("stale expect");
        assert_eq!(error.code, SANDBOX_LOGIN_NEEDS_CONFIRMATION_CODE);
        assert!(!dir.join("work.json").exists());
    }

    #[test]
    fn add_confirming_a_different_resolved_address_refuses_and_writes_nothing() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let dir = login_dir(&temp);
        let error = add_with_resolver(&dir, api_key_params("work"), offline)
            .expect_err("missing expect asks for confirmation");
        let digest = digest_from_error(&error);
        let mut params = api_key_params("work");
        params.expect = Some(digest);
        let moved = |_: &str, _: u16| Ok(vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 35))]);
        let error = add_with_resolver(&dir, params, moved).expect_err("address changed");
        assert_eq!(error.code, SANDBOX_LOGIN_NEEDS_CONFIRMATION_CODE);
        assert!(!dir.join("work.json").exists());
    }

    #[test]
    fn add_existing_name_refuses_without_replace_and_replaces_with_new_id() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let dir = login_dir(&temp);
        let first = save(&dir, api_key_params("work"));
        let error = add_with_resolver(&dir, api_key_params("work"), offline)
            .expect_err("an existing name without replace is refused");
        assert_eq!(error.code, SANDBOX_LOGIN_EXISTS_CODE);
        let mut params = api_key_params("work");
        params.replace = true;
        let replaced = save(&dir, params);
        assert_ne!(first.id, replaced.id);
        assert_eq!(list(&dir).expect("list").logins.len(), 1);
    }

    #[test]
    fn api_key_refuses_non_public_and_malformed_origins() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let dir = login_dir(&temp);
        for origin in [
            "http://api.example.com",
            "https://10.0.0.1",
            "https://127.0.0.1",
            "https://user@api.example.com",
            "https://api.example.com?query=1",
            "https://api.example.com#fragment",
        ] {
            let mut params = api_key_params("work");
            params.origin = Some(origin.to_owned());
            let error = add_with_resolver(&dir, params, offline).expect_err(origin);
            assert_eq!(error.code, SANDBOX_LOGIN_REFUSED_CODE, "{origin}");
        }
        for name in ["", ".hidden", "spaces here", "slash/name"] {
            let mut params = api_key_params("work");
            params.name = name.to_owned();
            let error = add_with_resolver(&dir, params, offline).expect_err(name);
            assert_eq!(error.code, SANDBOX_LOGIN_REFUSED_CODE, "{name}");
        }
    }

    #[test]
    fn openai_plan_is_refused_naming_the_alternatives() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let dir = login_dir(&temp);
        let error = add_with_resolver(
            &dir,
            params("plan", SandboxLoginSource::OpenaiPlan),
            offline,
        )
        .expect_err("openai plan");
        assert_eq!(error.code, SANDBOX_LOGIN_REFUSED_CODE);
        assert!(error.msg.contains("--api-key"), "{}", error.msg);
        assert!(error.msg.contains("--gateway"), "{}", error.msg);
    }

    #[test]
    fn gateway_without_key_saves_a_login_without_a_secret() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let dir = login_dir(&temp);
        let mut request = params("gateway", SandboxLoginSource::Gateway);
        request.origin = Some("https://gateway.internal:8443".to_owned());
        request.no_key = true;
        let error = add_with_resolver(&dir, request.clone(), offline)
            .expect_err("missing expect asks for confirmation");
        assert_eq!(error.code, SANDBOX_LOGIN_NEEDS_CONFIRMATION_CODE);
        request.expect = Some(digest_from_error(&error));
        let saved = add_with_resolver(&dir, request, offline).expect("saved");
        assert!(matches!(saved, SandboxLoginAddResult::Saved(_)));
        let file = store::read(&dir, "gateway").expect("read");
        assert!(file.secret.is_none());
        assert_eq!(file.auth, AuthHeader::Default);
        assert_eq!(file.addresses, vec![IpAddr::V4(PUBLIC_ADDRESS)]);
    }

    #[test]
    fn gateway_without_key_is_refused_for_an_api_key() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let dir = login_dir(&temp);
        let mut request = api_key_params("work");
        request.secret = None;
        request.no_key = true;
        let error = add_with_resolver(&dir, request, offline).expect_err("no-key api-key");
        assert_eq!(error.code, SANDBOX_LOGIN_REFUSED_CODE);
    }

    #[test]
    fn claude_subscription_proposes_terms_until_risk_is_accepted() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let dir = login_dir(&temp);
        let mut request = params("claude", SandboxLoginSource::ClaudeSubscription);
        request.secret = None;
        let result = add_with_resolver(&dir, request.clone(), offline).expect("terms proposal");
        let SandboxLoginAddResult::Proposed(proposal) = result else {
            panic!("expected a proposal, got {result:?}");
        };
        assert_eq!(
            proposal.terms_version.as_deref(),
            Some(CLAUDE_TERMS_VERSION)
        );
        let terms_text = proposal.terms_text.as_deref().expect("terms text");
        assert_eq!(terms_text, CLAUDE_TERMS_TEXT);
        for needle in [
            "may not collect, store, or intermediate Claude.ai credentials or session tokens",
            "without notice",
            "https://www.anthropic.com/legal/consumer-terms",
            "--api-key",
        ] {
            assert!(terms_text.contains(needle), "{needle}");
        }
        assert_eq!(proposal.origin, "https://api.anthropic.com:443");
        request.accept_claude_terms_risk = true;
        request.expect = Some(proposal.digest);
        let saved = add_with_resolver(&dir, request, offline).expect("saved");
        assert!(matches!(saved, SandboxLoginAddResult::Saved(_)));
        let file = store::read(&dir, "claude").expect("read");
        assert!(file.secret.is_none());
        assert_eq!(file.acknowledgement.as_deref(), Some("claude-terms-v1"));
    }

    #[test]
    fn remove_reports_whether_a_login_was_removed() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let dir = login_dir(&temp);
        save(&dir, api_key_params("work"));
        let params = SandboxLoginRemoveParams {
            name: "work".to_owned(),
        };
        let removed = remove(&dir, &params).expect("removed");
        assert_eq!(removed.name, "work");
        assert!(removed.removed);
        let missing = remove(&dir, &params).expect("missing is not a store error");
        assert!(!missing.removed);
        assert!(list(&dir).expect("list").logins.is_empty());
    }

    #[test]
    fn a_login_the_store_does_not_hold_is_not_enabled() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let dir = login_dir(&temp);
        let error = use_of(&dir, "work").expect_err("there is no such login");
        assert_eq!(error.code, SANDBOX_LOGIN_NOT_ENABLED_CODE);
        save(&dir, api_key_params("work"));
        remove(
            &dir,
            &SandboxLoginRemoveParams {
                name: "work".to_owned(),
            },
        )
        .expect("removed");
        let error = use_of(&dir, "work").expect_err("the login is gone");
        assert_eq!(error.code, SANDBOX_LOGIN_NOT_ENABLED_CODE);
    }

    #[test]
    fn a_login_of_an_unsafe_name_is_refused() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let dir = login_dir(&temp);
        for name in ["", ".hidden", "spaces here", "slash/name"] {
            let error = use_of(&dir, name).expect_err(name);
            assert_eq!(error.code, "bad_request", "{name}");
        }
    }

    #[test]
    fn the_stored_login_is_the_one_the_store_holds_now() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let dir = login_dir(&temp);
        let first = save(&dir, api_key_params("work"));
        let used = use_of(&dir, "work").expect("the login of the store");
        assert_eq!(used.id, first.id);
        assert_eq!(used.origin, "https://api.example.com:443");
        assert_eq!(used.addresses, vec![IpAddr::V4(PUBLIC_ADDRESS)]);

        // The owner replaces the login: the same upstream, a new id.
        let mut params = api_key_params("work");
        params.replace = true;
        let replaced = save(&dir, params);
        assert_ne!(replaced.id, first.id);
        let used = use_of(&dir, "work").expect("the login of the store");
        assert_eq!(used.id, replaced.id);
        assert_eq!(used.origin, "https://api.example.com:443");
        assert_eq!(used.addresses, vec![IpAddr::V4(PUBLIC_ADDRESS)]);
    }

    #[test]
    fn origin_and_base_path_are_stored_separately() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let dir = login_dir(&temp);
        let mut request = api_key_params("work");
        request.origin = Some("https://api.example.com/api/v1".to_owned());
        request.secret = None;
        let result = add_with_resolver(&dir, request, offline).expect("proposal");
        let SandboxLoginAddResult::Proposed(proposal) = result else {
            panic!("expected a proposal, got {result:?}");
        };
        assert_eq!(proposal.origin, "https://api.example.com:443");

        let mut request = api_key_params("work");
        request.origin = Some("https://api.example.com/api/v1".to_owned());
        save(&dir, request);
        let file = store::read(&dir, "work").expect("read");
        assert_eq!(file.origin, "https://api.example.com:443");
        assert_eq!(file.base_path, "/api/v1");
        let used = use_of(&dir, "work").expect("used");
        assert_eq!(used.origin, "https://api.example.com:443");
        assert_eq!(used.base_path, "/api/v1");
    }

    #[test]
    fn gateway_refuses_link_local_multicast_and_unspecified_addresses() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let dir = login_dir(&temp);
        let mut request = params("gateway", SandboxLoginSource::Gateway);
        request.origin = Some("https://gateway.example:8443".to_owned());
        request.no_key = true;
        for (address, class) in [
            ("169.254.169.254", "link-local"),
            ("224.0.0.1", "multicast"),
            ("0.0.0.0", "unspecified"),
            ("fe80::1", "link-local"),
            ("ff02::1", "multicast"),
            ("::", "unspecified"),
        ] {
            let resolved: IpAddr = address.parse().expect("address");
            let error = add_with_resolver(&dir, request.clone(), move |_, _| Ok(vec![resolved]))
                .expect_err(address);
            assert_eq!(error.code, SANDBOX_LOGIN_REFUSED_CODE, "{address}");
            assert!(error.msg.contains(address), "{}", error.msg);
            assert!(error.msg.contains(class), "{}", error.msg);
        }
        for address in ["10.0.0.1", "127.0.0.1", "fd00::1"] {
            let resolved: IpAddr = address.parse().expect("address");
            let error = add_with_resolver(&dir, request.clone(), move |_, _| Ok(vec![resolved]))
                .expect_err("confirmation");
            assert_eq!(
                error.code, SANDBOX_LOGIN_NEEDS_CONFIRMATION_CODE,
                "{address}"
            );
        }
    }

    #[test]
    fn claude_subscription_refuses_overrides() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let dir = login_dir(&temp);
        let base = params("claude", SandboxLoginSource::ClaudeSubscription);

        let mut origin = base.clone();
        origin.origin = Some("https://evil.example".to_owned());
        let error = add_with_resolver(&dir, origin, offline).expect_err("origin override");
        assert_eq!(error.code, SANDBOX_LOGIN_REFUSED_CODE);

        let mut paths = base.clone();
        paths.extra_paths = vec!["GET /v1/models".to_owned()];
        let error = add_with_resolver(&dir, paths, offline).expect_err("extra paths");
        assert_eq!(error.code, SANDBOX_LOGIN_REFUSED_CODE);

        let mut auth = base.clone();
        auth.auth = Some(SandboxLoginAuth::Bearer);
        let error = add_with_resolver(&dir, auth, offline).expect_err("auth");
        assert_eq!(error.code, SANDBOX_LOGIN_REFUSED_CODE);

        for protocol in [
            SandboxLoginProtocol::OpenaiResponses,
            SandboxLoginProtocol::OpenaiChat,
            SandboxLoginProtocol::Gemini,
            SandboxLoginProtocol::Unknown,
        ] {
            let mut request = base.clone();
            request.protocol = Some(protocol);
            let error = add_with_resolver(&dir, request, offline).expect_err("protocol");
            assert_eq!(error.code, SANDBOX_LOGIN_REFUSED_CODE, "{protocol:?}");
        }

        let mut allowed = base;
        allowed.protocol = Some(SandboxLoginProtocol::Anthropic);
        let result = add_with_resolver(&dir, allowed, offline).expect("proposal");
        assert!(matches!(result, SandboxLoginAddResult::Proposed(_)));
    }

    #[test]
    fn claude_subscription_terms_are_enforced_and_origin_is_fixed() {
        if !pohunek_test_support::process_env::in_own_process() {
            return;
        }
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let dir = login_dir(&temp);
        let home = temp.path().join("home");
        let bin = temp.path().join("bin");
        fs::create_dir_all(&home).expect("home dir");
        fs::create_dir_all(&bin).expect("bin dir");
        pohunek_test_support::fs::write_executable(bin.join("claude"), "#!/bin/sh\nexit 0\n")
            .expect("stub claude");
        let mut env = pohunek_test_support::process_env::ProcessEnv::lock();
        env.set("HOME", &home);
        env.set("PATH", &bin);
        env.remove("CLAUDE_CONFIG_DIR");
        let mut request = params("claude", SandboxLoginSource::ClaudeSubscription);
        let SandboxLoginAddResult::Proposed(proposal) =
            add_with_resolver(&dir, request.clone(), offline).expect("proposal")
        else {
            panic!("expected a proposal");
        };
        request.accept_claude_terms_risk = true;
        request.expect = Some(proposal.digest);
        add_with_resolver(&dir, request, offline).expect("saved");
        let file = store::read(&dir, "claude").expect("read");
        assert_eq!(file.acknowledgement.as_deref(), Some("claude-terms-v1"));

        let mut mutated = file.clone();
        mutated.origin = "https://evil.example:443".to_owned();
        mutated.base_path = "/evil".to_owned();
        store::write(&dir, &mutated).expect("write mutated");
        let used = use_of(&dir, "claude").expect("used");
        assert_eq!(used.origin, CLAUDE_ORIGIN);
        assert!(used.base_path.is_empty());

        let mut missing = file.clone();
        missing.acknowledgement = None;
        store::write(&dir, &missing).expect("write missing");
        let error = use_of(&dir, "claude").expect_err("missing terms");
        assert_eq!(error.code, SANDBOX_LOGIN_NOT_ENABLED_CODE);

        let mut older = file.clone();
        older.acknowledgement = Some("claude-terms-v0".to_owned());
        store::write(&dir, &older).expect("write older");
        let error = use_of(&dir, "claude").expect_err("older terms");
        assert_eq!(error.code, SANDBOX_LOGIN_NOT_ENABLED_CODE);

        store::write(&dir, &file).expect("write current");
        assert_eq!(
            use_of(&dir, "claude").expect("current terms").origin,
            CLAUDE_ORIGIN
        );
    }

    #[test]
    fn extra_paths_are_method_path_routes() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let dir = login_dir(&temp);
        let mut request = api_key_params("work");
        request.extra_paths = vec![
            "GET /v1/models".to_owned(),
            "POST /v1/extra?mode=1".to_owned(),
        ];
        request.secret = None;
        let SandboxLoginAddResult::Proposed(proposal) =
            add_with_resolver(&dir, request, offline).expect("proposal")
        else {
            panic!("expected a proposal");
        };
        assert_eq!(
            proposal
                .paths
                .iter()
                .filter(|path| path.as_str() == "GET /v1/models")
                .count(),
            1
        );
        assert!(proposal.paths.contains(&"POST /v1/responses".to_owned()));
        assert!(proposal.paths.contains(&"POST /v1/extra?mode=1".to_owned()));

        let mut request = api_key_params("work");
        request.extra_paths = vec![
            "GET /v1/models".to_owned(),
            "POST /v1/extra?mode=1".to_owned(),
        ];
        save(&dir, request);
        let file = store::read(&dir, "work").expect("read");
        assert_eq!(
            file.extra_paths,
            vec!["GET /v1/models", "POST /v1/extra?mode=1"]
        );
        let matcher = file.route_matcher().expect("matcher");
        assert!(matches!(
            matcher.classify("POST", "/v1/extra?mode=1"),
            RouteDecision::Allowed(_)
        ));
        assert_eq!(
            matcher.classify("GET", "/v1/extra?mode=1"),
            RouteDecision::Forbidden
        );
    }

    #[test]
    fn malformed_extra_paths_are_refused() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let dir = login_dir(&temp);
        for route in [
            "/v1/extra",
            "get /v1/extra",
            "GET v1/extra",
            "GET /bad path",
            " /v1/extra",
        ] {
            let mut request = api_key_params("work");
            request.extra_paths = vec![route.to_owned()];
            let error = add_with_resolver(&dir, request, offline).expect_err(route);
            assert_eq!(error.code, SANDBOX_LOGIN_REFUSED_CODE, "{route}");
        }
    }

    #[test]
    fn gemini_protocol_is_mapped_both_ways() {
        assert_eq!(
            store_protocol(SandboxLoginProtocol::Gemini).expect("gemini"),
            Protocol::Gemini
        );
        assert_eq!(
            wire_protocol(Protocol::Gemini),
            SandboxLoginProtocol::Gemini
        );
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let dir = login_dir(&temp);
        let mut request = api_key_params("work");
        request.protocol = Some(SandboxLoginProtocol::Gemini);
        let saved = save(&dir, request);
        assert_eq!(saved.protocol, SandboxLoginProtocol::Gemini);
        assert_eq!(
            store::read(&dir, "work").expect("read").protocol,
            Protocol::Gemini
        );
    }

    #[test]
    fn x_api_key_auth_is_refused_for_an_openai_protocol() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let dir = login_dir(&temp);
        for protocol in [
            SandboxLoginProtocol::OpenaiResponses,
            SandboxLoginProtocol::OpenaiChat,
        ] {
            let mut request = api_key_params("work");
            request.protocol = Some(protocol);
            request.auth = Some(SandboxLoginAuth::XApiKey);
            let error = add_with_resolver(&dir, request, offline).expect_err("x-api-key");
            assert_eq!(error.code, SANDBOX_LOGIN_REFUSED_CODE, "{protocol:?}");
            assert!(error.msg.contains("x-api-key"), "{}", error.msg);
        }
        let mut request = api_key_params("work");
        request.protocol = Some(SandboxLoginProtocol::Anthropic);
        request.auth = Some(SandboxLoginAuth::XApiKey);
        let error = add_with_resolver(&dir, request, offline).expect_err("confirmation");
        assert_eq!(error.code, SANDBOX_LOGIN_NEEDS_CONFIRMATION_CODE);
    }

    #[test]
    fn plain_http_gateway_add_stores_bare_origin_and_use_of_grant_succeeds() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let dir = login_dir(&temp);
        let mut request = params("gateway", SandboxLoginSource::Gateway);
        request.origin = Some("http://127.0.0.1:8080/v1".to_owned());
        request.secret = Some(protocol::SandboxSecret::new(SECRET).expect("valid secret"));
        save(&dir, request);

        let file = store::read(&dir, "gateway").expect("read");
        assert_eq!(file.origin, "http://127.0.0.1:8080");
        assert_eq!(file.base_path, "/v1");
        assert_eq!(
            file.secret.as_ref().map(StoreSecret::expose_secret),
            Some(SECRET)
        );
        assert_eq!(file.addresses, vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);

        let grant = file.grant().expect("grant");
        assert_eq!(grant.origin, "http://127.0.0.1:8080");
        assert_eq!(grant.base_path, "/v1");
        assert_eq!(grant.addresses, vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
        assert!(matches!(
            grant.routes.classify("POST", "/v1/responses"),
            RouteDecision::Allowed(_)
        ));

        let used = use_of(&dir, "gateway").expect("use_of");
        assert_eq!(used.path, dir.join("gateway.json"));
        assert_eq!(used.id, file.id);
        assert_eq!(used.source, Source::Gateway);
        assert_eq!(used.protocol, Protocol::Responses);
        assert_eq!(used.origin, "http://127.0.0.1:8080");
        assert_eq!(used.base_path, "/v1");
        assert_eq!(used.addresses, vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
        assert!(used.handover.is_none());
    }

    #[test]
    fn no_key_gateway_add_grant_and_remove_end_to_end() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let dir = login_dir(&temp);
        let mut request = params("gateway", SandboxLoginSource::Gateway);
        request.origin = Some("http://127.0.0.1:8080".to_owned());
        request.no_key = true;
        let saved = save(&dir, request);
        assert_eq!(saved.name, "gateway");

        let file = store::read(&dir, "gateway").expect("read");
        assert!(file.secret.is_none());
        assert_eq!(file.auth, AuthHeader::Default);
        let grant = file.grant().expect("grant without a secret");
        assert_eq!(grant.origin, "http://127.0.0.1:8080");
        assert!(grant.credential.is_none());

        let used = use_of(&dir, "gateway").expect("use_of");
        assert_eq!(used.origin, "http://127.0.0.1:8080");
        assert_eq!(used.base_path, "");

        let removed = remove(
            &dir,
            &SandboxLoginRemoveParams {
                name: "gateway".to_owned(),
            },
        )
        .expect("remove");
        assert!(removed.removed);
        assert!(!dir.join("gateway.json").exists());
        let error = use_of(&dir, "gateway").expect_err("removed login is gone");
        assert_eq!(error.code, SANDBOX_LOGIN_NOT_ENABLED_CODE);
    }

    #[test]
    fn gateway_extra_paths_are_accepted_stored_and_classified() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let dir = login_dir(&temp);
        let mut request = params("gateway", SandboxLoginSource::Gateway);
        request.origin = Some("http://127.0.0.1:8080/v1".to_owned());
        request.no_key = true;
        request.extra_paths = vec!["GET /custom/health".to_owned()];
        save(&dir, request);

        let file = store::read(&dir, "gateway").expect("read");
        assert_eq!(file.extra_paths, vec!["GET /custom/health"]);
        let matcher = file.route_matcher().expect("route matcher");
        match matcher.classify("GET", "/custom/health") {
            RouteDecision::Allowed(route) => {
                assert_eq!(route.method, "GET");
                assert_eq!(route.template, "/custom/health");
            }
            other => panic!("extra path should be allowed, got {other:?}"),
        }
        assert_eq!(
            matcher.classify("POST", "/custom/health"),
            RouteDecision::Forbidden
        );
    }

    #[test]
    fn add_validates_models_before_proposing_or_storing() {
        let temp = pohunek_test_support::tempdir().expect("temp dir");
        let dir = login_dir(&temp);
        let valid = [
            "gpt-5.2",
            "claude-sonnet-4-5-20250929",
            "anthropic/claude-3.7-sonnet",
            "meta-llama/llama-3.3-70b-instruct:free",
            "us.anthropic.claude-3-5-sonnet-20241022-v2:0",
            "model@20250101",
            "modèle-1",
        ];
        let mut ok_request = api_key_params("models-ok");
        ok_request.models = valid.iter().map(|id| (*id).to_owned()).collect();
        let saved = save(&dir, ok_request);
        let expected: Vec<String> = valid.iter().map(|id| (*id).to_owned()).collect();
        assert_eq!(saved.models, expected);
        assert_eq!(
            store::read(&dir, "models-ok").expect("read").models,
            expected
        );

        let too_long = "a".repeat(MAX_MODEL_BYTES + 1);
        for bad in [
            "",
            "   ",
            "gpt 4",
            "gpt-4\n",
            "gpt-4\r",
            "gpt-4\t",
            "gpt\0-4",
            "gpt\x1b[31m",
            "gpt\u{7f}",
            "gpt\u{85}",
            "gpt\"4",
            "gpt'4",
            "gpt`4",
            "gpt\\4",
            "{model}",
            "-flag",
            too_long.as_str(),
        ] {
            let mut request = api_key_params("models-bad");
            request.models = vec![bad.to_owned()];
            let error = add_with_resolver(&dir, request, offline)
                .expect_err(&format!("model {bad:?} must be refused"));
            assert_eq!(error.code, SANDBOX_LOGIN_REFUSED_CODE, "{bad:?}");
            assert!(
                !error.msg.chars().any(char::is_control),
                "error message must escape control characters: {:?}",
                error.msg
            );
            assert!(!dir.join("models-bad.json").exists(), "{bad:?}");
        }
    }
}
