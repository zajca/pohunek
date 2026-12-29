//! Sandbox recipe declaration: how a runtime runs inside an isolated VM guest.
//!
//! A package descriptor declares its recipe in an optional `[sandbox]` table
//! gated by the `sandbox-recipe-v1` runtime feature. The recipe is pure data:
//! candidate program install layouts, allowed login sources and their
//! environment templates, static guest files from the package, safe first-run
//! keys copied from the host, login proposals, and explicitly refused logins.
//!
//! Install-time validation rejects anything outside these closed sets:
//! origins/paths/headers/queries beside a compiled login source, host commands
//! or host files outside `program` and `first_run`, unknown placeholders,
//! files outside the guest home, reserved environment names, and sensitive
//! `first_run` key names.

// Rust guideline compliant 2026-12-27

use std::collections::BTreeMap;
use std::path::{Component, Path};

use pohunek_sandbox::login::{Protocol, Source};
use serde::Deserialize;

use super::definition::{validate_token, DefinitionError};
use crate::agent::is_plain_relative_path;

/// Runtime feature id that owns the `[sandbox]` descriptor table.
pub const SANDBOX_RECIPE_FEATURE: &str = "sandbox-recipe-v1";

/// Exact directories below the owner's home that may hold an agent's program.
///
/// Only these folders are ever read for a program disk, never the home around
/// them. `EXCLUDED` and `LOGIN_FILES` still apply below them, and `[sandbox]
/// read` remains strict. A package cannot extend this list.
pub const PROGRAM_ROOTS: &[&str] = &[
    ".local/share/claude",
    ".codex/packages/standalone",
    ".hermes/hermes-agent",
];

/// Absolute system directories strictly below which a `program.root` may lie.
const SYSTEM_PROGRAM_PARENTS: &[&str] = &["/usr/lib", "/usr/local/lib", "/opt"];

/// Known tool folders below the owner's home that may hold an agent's program.
pub const HOME_TOOL_ROOTS: &[&str] = &[
    ".nvm",
    ".bun",
    ".cargo",
    ".local/share/uv",
    ".local/share/mise",
];

/// Placeholders accepted in recipe environment values and launch arguments.
pub const ALLOWED_PLACEHOLDERS: &[&str] = &["{base_url}", "{placeholder}", "{model}", "{workdir}"];

/// Substrings that refuse a `first_run` key name (case-insensitive).
const FORBIDDEN_FIRST_RUN_SUBSTRINGS: &[&str] =
    &["token", "key", "secret", "auth", "account", "mail"];

/// Environment variable names a recipe may never set.
const FORBIDDEN_ENV_NAMES: &[&str] = &["PATH", "HOME", "SHELL", "USER", "LOGNAME", "TMPDIR"];

/// Environment variable prefixes a recipe may never set.
const FORBIDDEN_ENV_PREFIXES: &[&str] = &["POHUNEK_", "LD_"];

/// Most fixed sandbox arguments a recipe may declare.
const MAX_SANDBOX_ARGS: usize = 32;
/// Most candidate program layouts a recipe may declare.
const MAX_SANDBOX_PROGRAMS: usize = 8;
/// Most required sibling files one program layout may declare.
const MAX_SANDBOX_PROGRAM_SIBLINGS: usize = 8;
/// Most login rules a recipe may declare.
const MAX_SANDBOX_LOGINS: usize = 8;
/// Most environment variables one login rule may set.
const MAX_SANDBOX_ENV_ENTRIES: usize = 16;
/// Most static guest files a recipe may declare.
const MAX_SANDBOX_FILES: usize = 16;
/// Largest single static guest file loaded from a package, in bytes.
pub const MAX_SANDBOX_FILE_BYTES: usize = 64 * 1024;
/// Most `first_run` entries a recipe may declare.
const MAX_SANDBOX_FIRST_RUN: usize = 8;
/// Most keys one `first_run` entry may list.
const MAX_SANDBOX_FIRST_RUN_KEYS: usize = 32;
/// Longest `first_run` key name, in bytes.
const MAX_FIRST_RUN_KEY_BYTES: usize = 64;
/// Longest `first_run` string value copied from the host, in bytes.
pub const MAX_FIRST_RUN_VALUE_BYTES: usize = 64;
/// Most login proposals a recipe may declare.
const MAX_SANDBOX_PROPOSALS: usize = 8;
/// Most extra paths one login proposal may declare.
const MAX_SANDBOX_PROPOSAL_PATHS: usize = 16;
/// Most refused login descriptions a recipe may declare.
const MAX_SANDBOX_REFUSED: usize = 8;
/// Longest refused login label, in bytes.
const MAX_REFUSED_LOGIN_BYTES: usize = 128;
/// Longest refused login reason, in bytes.
const MAX_REFUSED_REASON_BYTES: usize = 512;

/// Which form of the login proxy URL `{base_url}` expands to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SandboxBase {
    /// Proxy URL including the protocol prefix (`/v1` or `/v1beta`).
    #[default]
    Api,
    /// Proxy origin without the protocol prefix.
    Origin,
}

/// One candidate install layout for an agent's program on the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxProgram {
    /// System directory below `/usr/lib`, `/usr/local/lib`, or `/opt`, or a
    /// home-relative path (`~/...`) below [`PROGRAM_ROOTS`] or a known tool
    /// folder.
    root: String,
    /// Relative path to the executable inside `root`.
    exec: String,
    /// Relative paths required beside `exec`'s parent directory inside `root`.
    siblings: Vec<String>,
}

impl SandboxProgram {
    /// The declared program root path.
    #[must_use]
    pub fn root(&self) -> &str {
        &self.root
    }

    /// The relative executable path below [`Self::root`].
    #[must_use]
    pub fn exec(&self) -> &str {
        &self.exec
    }

    /// Required sibling files relative to [`Self::exec`]'s parent directory.
    #[must_use]
    pub fn siblings(&self) -> &[String] {
        &self.siblings
    }
}

/// One login source/protocol combination a recipe supports.
#[derive(Clone, PartialEq, Eq)]
pub struct SandboxLoginRule {
    source: Source,
    protocol: Option<Protocol>,
    base: SandboxBase,
    args: Vec<String>,
    model_args: Vec<String>,
    env: BTreeMap<String, String>,
}

impl std::fmt::Debug for SandboxLoginRule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SandboxLoginRule")
            .field("source", &self.source)
            .field("protocol", &self.protocol)
            .field("base", &self.base)
            .field("args_len", &self.args.len())
            .field("model_args_len", &self.model_args.len())
            .field("env_entries", &self.env.len())
            .finish()
    }
}

impl SandboxLoginRule {
    /// The login source this rule matches.
    #[must_use]
    pub fn source(&self) -> Source {
        self.source
    }

    /// The login protocol this rule matches, or `None` for
    /// [`Source::ClaudeSubscription`].
    #[must_use]
    pub fn protocol(&self) -> Option<Protocol> {
        self.protocol
    }

    /// Whether `{base_url}` keeps or strips the protocol prefix.
    #[must_use]
    pub fn base(&self) -> SandboxBase {
        self.base
    }

    /// Launch argument templates applied when this login rule is selected.
    #[must_use]
    pub fn args(&self) -> &[String] {
        &self.args
    }

    /// Optional launch argument templates appended only when the selected
    /// login declares a model.
    #[must_use]
    pub fn model_args(&self) -> &[String] {
        &self.model_args
    }

    /// Environment variable templates applied for this login rule.
    #[must_use]
    pub fn env(&self) -> &BTreeMap<String, String> {
        &self.env
    }

    /// Whether this rule matches a stored login's `source` and `protocol`.
    #[must_use]
    pub fn matches(&self, source: Source, protocol: Protocol) -> bool {
        if self.source != source {
            return false;
        }
        match self.source {
            Source::ClaudeSubscription => true,
            Source::ApiKey | Source::Gateway => self.protocol == Some(protocol),
        }
    }

    /// Whether any argument or environment template references `{model}`.
    #[must_use]
    pub fn needs_model(&self) -> bool {
        self.args.iter().any(|arg| arg.contains("{model}"))
            || self.env.values().any(|value| value.contains("{model}"))
    }
}

/// A static file from the package written below the guest's home at launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxFile {
    /// Destination path relative to the guest home.
    path: String,
    /// Source path relative to the package root.
    source: String,
    /// When set, emit this file only when the selected login uses this
    /// protocol.
    protocol: Option<Protocol>,
}

impl SandboxFile {
    /// Destination path relative to the guest home.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Source path relative to the package root.
    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Optional login protocol this file applies to.
    #[must_use]
    pub fn protocol(&self) -> Option<Protocol> {
        self.protocol
    }
}

/// Safe scalar keys copied from a host file below the home into the guest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxFirstRun {
    /// Path relative to the owner's and guest's home.
    file: String,
    /// Allowed top-level key names.
    keys: Vec<String>,
    /// Fallback scalar values written when a declared key is absent on the host
    /// or the host file cannot be safely read.
    defaults: BTreeMap<String, serde_json::Value>,
}

impl SandboxFirstRun {
    /// Relative path of the file below the home directory.
    #[must_use]
    pub fn file(&self) -> &str {
        &self.file
    }

    /// Allowed top-level key names.
    #[must_use]
    pub fn keys(&self) -> &[String] {
        &self.keys
    }

    /// Fallback scalar values keyed by names listed in [`Self::keys`].
    #[must_use]
    pub fn defaults(&self) -> &BTreeMap<String, serde_json::Value> {
        &self.defaults
    }
}

/// A login proposal offered through `pohunek sandbox login add --from-package`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxProposal {
    name: String,
    origin: String,
    protocol: Protocol,
    paths: Vec<String>,
}

impl SandboxProposal {
    /// Suggested login name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Suggested HTTPS origin.
    #[must_use]
    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// Suggested wire protocol.
    #[must_use]
    pub fn protocol(&self) -> Protocol {
        self.protocol
    }

    /// Suggested extra route paths.
    #[must_use]
    pub fn paths(&self) -> &[String] {
        &self.paths
    }
}

/// A login mode the runtime explicitly refuses in a sandbox, with its reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxRefused {
    login: String,
    reason: String,
}

impl SandboxRefused {
    /// Human-readable name of the refused login mode.
    #[must_use]
    pub fn login(&self) -> &str {
        &self.login
    }

    /// Why this login mode is refused in a sandbox.
    #[must_use]
    pub fn reason(&self) -> &str {
        &self.reason
    }
}

/// A validated `[sandbox]` recipe declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxRecipe {
    args: Vec<String>,
    programs: Vec<SandboxProgram>,
    logins: Vec<SandboxLoginRule>,
    files: Vec<SandboxFile>,
    first_run: Vec<SandboxFirstRun>,
    proposals: Vec<SandboxProposal>,
    refused: Vec<SandboxRefused>,
    /// Verified bytes of each declared [`SandboxFile`], keyed by its `source`
    /// path. Populated by the package loader from the verified archive or root.
    file_contents: BTreeMap<String, Vec<u8>>,
}

impl SandboxRecipe {
    /// Fixed launch arguments appended for sandboxed launches.
    #[must_use]
    pub fn args(&self) -> &[String] {
        &self.args
    }

    /// Candidate host program layouts, tried in order.
    #[must_use]
    pub fn programs(&self) -> &[SandboxProgram] {
        &self.programs
    }

    /// Login source/protocol rules this recipe accepts.
    #[must_use]
    pub fn logins(&self) -> &[SandboxLoginRule] {
        &self.logins
    }

    /// Static guest files declared by this recipe.
    #[must_use]
    pub fn files(&self) -> &[SandboxFile] {
        &self.files
    }

    /// Safe `first_run` key declarations.
    #[must_use]
    pub fn first_run(&self) -> &[SandboxFirstRun] {
        &self.first_run
    }

    /// Login proposals advertised by this recipe.
    #[must_use]
    pub fn proposals(&self) -> &[SandboxProposal] {
        &self.proposals
    }

    /// Refused login modes advertised by this recipe.
    #[must_use]
    pub fn refused(&self) -> &[SandboxRefused] {
        &self.refused
    }

    /// Verified bytes for a declared static guest file source path.
    #[must_use]
    pub fn file_bytes(&self, source: &str) -> Option<&[u8]> {
        self.file_contents.get(source).map(Vec::as_slice)
    }

    /// Returns this recipe with verified contents attached for every declared
    /// `[[sandbox.file]]`.
    #[must_use]
    pub(super) fn with_file_contents(mut self, contents: BTreeMap<String, Vec<u8>>) -> Self {
        self.file_contents = contents;
        self
    }

    /// Finds the login rule matching `source` and `protocol`.
    #[must_use]
    pub fn login_rule(&self, source: Source, protocol: Protocol) -> Option<&SandboxLoginRule> {
        self.logins
            .iter()
            .find(|rule| rule.matches(source, protocol))
    }

    /// Whether any rule matches `source` and `protocol`.
    #[must_use]
    pub fn accepts_login(&self, source: Source, protocol: Protocol) -> bool {
        self.login_rule(source, protocol).is_some()
    }

    /// Whether `rule`, the recipe's fixed `args`, or any loaded static
    /// `[[sandbox.file]]` applying to `rule`'s protocol references `{model}`.
    #[must_use]
    pub fn needs_model(&self, rule: &SandboxLoginRule) -> bool {
        rule.needs_model()
            || self.args.iter().any(|arg| arg.contains("{model}"))
            || self.files.iter().any(|entry| {
                (entry.protocol().is_none()
                    || entry.protocol() == rule.protocol().or(Some(Protocol::Anthropic)))
                    && self.file_bytes(entry.source()).is_some_and(|bytes| {
                        std::str::from_utf8(bytes).is_ok_and(|text| text.contains("{model}"))
                    })
            })
    }
}

/// Raw `[sandbox]` table from `runtime.toml`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawSandbox {
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    program: Vec<RawSandboxProgram>,
    #[serde(default)]
    login: Vec<RawSandboxLogin>,
    #[serde(default)]
    file: Vec<RawSandboxFile>,
    #[serde(default)]
    first_run: Vec<RawSandboxFirstRun>,
    #[serde(default)]
    proposal: Vec<RawSandboxProposal>,
    #[serde(default)]
    refused: Vec<RawSandboxRefused>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawSandboxProgram {
    root: String,
    exec: String,
    #[serde(default)]
    siblings: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawSandboxLogin {
    source: String,
    #[serde(default)]
    protocol: Option<String>,
    #[serde(default)]
    base: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    model_args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawSandboxFile {
    path: String,
    source: String,
    #[serde(default)]
    protocol: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawSandboxFirstRun {
    file: String,
    keys: Vec<String>,
    #[serde(default)]
    defaults: BTreeMap<String, toml::Value>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawSandboxProposal {
    name: String,
    origin: String,
    protocol: String,
    #[serde(default)]
    paths: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawSandboxRefused {
    login: String,
    reason: String,
}

impl RawSandbox {
    /// Validates every field of `[sandbox]` against the closed recipe rules.
    ///
    /// # Errors
    ///
    /// Returns [`DefinitionError::Field`] naming the offending key and rule.
    pub(super) fn validated(&self) -> Result<SandboxRecipe, DefinitionError> {
        if self.args.len() > MAX_SANDBOX_ARGS {
            return Err(field("sandbox.args", "has too many arguments"));
        }
        for arg in &self.args {
            validate_token(arg, "sandbox.args")?;
            validate_placeholders(arg, "sandbox.args")?;
        }
        let programs = validate_programs(&self.program)?;
        let logins = validate_logins(&self.login)?;
        let files = validate_files(&self.file)?;
        let first_run = validate_first_run(&self.first_run)?;
        let proposals = validate_proposals(&self.proposal)?;
        let refused = validate_refused(&self.refused)?;
        Ok(SandboxRecipe {
            args: self.args.clone(),
            programs,
            logins,
            files,
            first_run,
            proposals,
            refused,
            file_contents: BTreeMap::new(),
        })
    }
}

fn field(field: &'static str, reason: &'static str) -> DefinitionError {
    DefinitionError::Field { field, reason }
}

fn validate_programs(raw: &[RawSandboxProgram]) -> Result<Vec<SandboxProgram>, DefinitionError> {
    if raw.len() > MAX_SANDBOX_PROGRAMS {
        return Err(field("sandbox.program", "has too many entries"));
    }
    let mut programs = Vec::with_capacity(raw.len());
    for entry in raw {
        if !is_allowed_program_root(&entry.root) {
            return Err(field(
                "sandbox.program.root",
                "must lie strictly below /usr/lib, /usr/local/lib, /opt, a known tool folder, or an allowed home program root",
            ));
        }
        if !is_plain_relative_path(&entry.exec) {
            return Err(field(
                "sandbox.program.exec",
                "must be a plain relative path without traversal",
            ));
        }
        if entry.siblings.len() > MAX_SANDBOX_PROGRAM_SIBLINGS {
            return Err(field("sandbox.program.siblings", "has too many entries"));
        }
        for sibling in &entry.siblings {
            if !is_plain_relative_path(sibling) {
                return Err(field(
                    "sandbox.program.siblings",
                    "must be a plain relative path without traversal",
                ));
            }
        }
        programs.push(SandboxProgram {
            root: entry.root.clone(),
            exec: entry.exec.clone(),
            siblings: entry.siblings.clone(),
        });
    }
    Ok(programs)
}

/// Whether `root` names an allowed static program root declaration.
///
/// Absolute paths must sit strictly below `/usr/lib`, `/usr/local/lib` or
/// `/opt` with normal components only. Home-relative paths must begin with
/// `~/` and match or lie below one of [`PROGRAM_ROOTS`] or
/// [`HOME_TOOL_ROOTS`]. Symlink and secret checks run again against the real
/// host filesystem when building the program disk.
#[must_use]
pub fn is_allowed_program_root(root: &str) -> bool {
    if root.is_empty() || root.chars().any(char::is_control) {
        return false;
    }
    if let Some(rest) = root.strip_prefix("~/") {
        if !is_plain_relative_path(rest) {
            return false;
        }
        let path = Path::new(rest);
        return PROGRAM_ROOTS
            .iter()
            .chain(HOME_TOOL_ROOTS.iter())
            .any(|allowed| path.starts_with(allowed));
    }
    let path = Path::new(root);
    if !path.is_absolute()
        || !path
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
    {
        return false;
    }
    SYSTEM_PROGRAM_PARENTS.iter().any(|parent| {
        let parent = Path::new(parent);
        path.starts_with(parent) && path != parent
    })
}

fn validate_logins(raw: &[RawSandboxLogin]) -> Result<Vec<SandboxLoginRule>, DefinitionError> {
    if raw.len() > MAX_SANDBOX_LOGINS {
        return Err(field("sandbox.login", "has too many entries"));
    }
    let mut logins = Vec::with_capacity(raw.len());
    for entry in raw {
        let source = parse_source(&entry.source)?;
        let protocol = match (source, entry.protocol.as_deref()) {
            (Source::ClaudeSubscription, None) => None,
            (Source::ClaudeSubscription, Some(_)) => {
                return Err(field(
                    "sandbox.login.protocol",
                    "must be omitted for claude-subscription",
                ));
            }
            (Source::ApiKey | Source::Gateway, Some(raw_protocol)) => {
                Some(parse_protocol(raw_protocol, "sandbox.login.protocol")?)
            }
            (Source::ApiKey | Source::Gateway, None) => {
                return Err(field(
                    "sandbox.login.protocol",
                    "is required for api-key and gateway",
                ));
            }
        };
        let base = match entry.base.as_deref() {
            None | Some("api") => SandboxBase::Api,
            Some("origin") => SandboxBase::Origin,
            Some(_) => {
                return Err(field("sandbox.login.base", "must be \"api\" or \"origin\""));
            }
        };
        if logins.iter().any(|existing: &SandboxLoginRule| {
            existing.source == source && existing.protocol == protocol
        }) {
            return Err(field(
                "sandbox.login",
                "lists the same source and protocol twice",
            ));
        }
        if entry.args.len() > MAX_SANDBOX_ARGS {
            return Err(field("sandbox.login.args", "has too many arguments"));
        }
        for arg in &entry.args {
            validate_token(arg, "sandbox.login.args")?;
            validate_placeholders(arg, "sandbox.login.args")?;
        }
        if entry.model_args.len() > MAX_SANDBOX_ARGS {
            return Err(field("sandbox.login.model_args", "has too many arguments"));
        }
        for arg in &entry.model_args {
            validate_token(arg, "sandbox.login.model_args")?;
            validate_placeholders(arg, "sandbox.login.model_args")?;
        }
        if entry.env.len() > MAX_SANDBOX_ENV_ENTRIES {
            return Err(field("sandbox.login.env", "has too many entries"));
        }
        for (name, value) in &entry.env {
            validate_env_name(name)?;
            validate_token(value, "sandbox.login.env")?;
            validate_placeholders(value, "sandbox.login.env")?;
        }
        logins.push(SandboxLoginRule {
            source,
            protocol,
            base,
            args: entry.args.clone(),
            model_args: entry.model_args.clone(),
            env: entry.env.clone(),
        });
    }
    Ok(logins)
}

fn validate_files(raw: &[RawSandboxFile]) -> Result<Vec<SandboxFile>, DefinitionError> {
    if raw.len() > MAX_SANDBOX_FILES {
        return Err(field("sandbox.file", "has too many entries"));
    }
    let mut files = Vec::with_capacity(raw.len());
    for entry in raw {
        if !is_plain_relative_path(&entry.path) {
            return Err(field(
                "sandbox.file.path",
                "must be a plain relative path below the guest home",
            ));
        }
        if !is_plain_relative_path(&entry.source) {
            return Err(field(
                "sandbox.file.source",
                "must be a plain relative path inside the package",
            ));
        }
        let protocol = match entry.protocol.as_deref() {
            Some(raw_protocol) => Some(parse_protocol(raw_protocol, "sandbox.file.protocol")?),
            None => None,
        };
        if files.iter().any(|existing: &SandboxFile| {
            existing.path == entry.path
                && (existing.protocol.is_none()
                    || protocol.is_none()
                    || existing.protocol == protocol)
        }) {
            return Err(field("sandbox.file.path", "is listed twice"));
        }
        files.push(SandboxFile {
            path: entry.path.clone(),
            source: entry.source.clone(),
            protocol,
        });
    }
    Ok(files)
}

/// Whether a JSON value is an allowed `first_run` scalar (`bool` or plain
/// printable ASCII string of at most [`MAX_FIRST_RUN_VALUE_BYTES`]).
#[must_use]
pub fn is_allowed_first_run_value(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Bool(_) => true,
        serde_json::Value::String(text) => {
            text.len() <= MAX_FIRST_RUN_VALUE_BYTES
                && text.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
        }
        _ => false,
    }
}

fn validate_first_run(raw: &[RawSandboxFirstRun]) -> Result<Vec<SandboxFirstRun>, DefinitionError> {
    if raw.len() > MAX_SANDBOX_FIRST_RUN {
        return Err(field("sandbox.first_run", "has too many entries"));
    }
    let mut entries = Vec::with_capacity(raw.len());
    for entry in raw {
        if !is_plain_relative_path(&entry.file) {
            return Err(field(
                "sandbox.first_run.file",
                "must be a plain relative path below the guest home",
            ));
        }
        if entry.keys.is_empty() || entry.keys.len() > MAX_SANDBOX_FIRST_RUN_KEYS {
            return Err(field(
                "sandbox.first_run.keys",
                "must list 1..=32 key names",
            ));
        }
        for key in &entry.keys {
            validate_first_run_key(key)?;
        }
        let mut defaults = BTreeMap::new();
        for (key, raw_value) in &entry.defaults {
            if !entry.keys.contains(key) {
                return Err(field(
                    "sandbox.first_run.defaults",
                    "default key must be listed in keys",
                ));
            }
            validate_first_run_key(key)?;
            let value = match raw_value {
                toml::Value::Boolean(flag) => serde_json::Value::Bool(*flag),
                toml::Value::String(text) => serde_json::Value::String(text.clone()),
                _ => {
                    return Err(field(
                        "sandbox.first_run.defaults",
                        "default value must be a boolean or plain ASCII string",
                    ));
                }
            };
            if !is_allowed_first_run_value(&value) {
                return Err(field(
                    "sandbox.first_run.defaults",
                    "default string must be printable ASCII of at most 64 bytes",
                ));
            }
            defaults.insert(key.clone(), value);
        }
        entries.push(SandboxFirstRun {
            file: entry.file.clone(),
            keys: entry.keys.clone(),
            defaults,
        });
    }
    Ok(entries)
}

fn validate_first_run_key(key: &str) -> Result<(), DefinitionError> {
    if key.is_empty() || key.len() > MAX_FIRST_RUN_KEY_BYTES || key.chars().any(char::is_control) {
        return Err(field(
            "sandbox.first_run.keys",
            "key name must be 1..=64 bytes without control characters",
        ));
    }
    let lower = key.to_ascii_lowercase();
    if FORBIDDEN_FIRST_RUN_SUBSTRINGS
        .iter()
        .any(|forbidden| lower.contains(forbidden))
    {
        return Err(field(
            "sandbox.first_run.keys",
            "key name must not contain token, key, secret, auth, account or mail",
        ));
    }
    Ok(())
}

fn validate_proposals(raw: &[RawSandboxProposal]) -> Result<Vec<SandboxProposal>, DefinitionError> {
    if raw.len() > MAX_SANDBOX_PROPOSALS {
        return Err(field("sandbox.proposal", "has too many entries"));
    }
    let mut proposals = Vec::with_capacity(raw.len());
    for entry in raw {
        if !is_valid_login_name(&entry.name) {
            return Err(field(
                "sandbox.proposal.name",
                "must be 1..=128 ASCII letters, digits, dots, underscores or dashes without a leading dot",
            ));
        }
        if !is_valid_proposal_origin(&entry.origin) {
            return Err(field(
                "sandbox.proposal.origin",
                "must be an https origin without userinfo, query or fragment",
            ));
        }
        let protocol = parse_protocol(&entry.protocol, "sandbox.proposal.protocol")?;
        if entry.paths.len() > MAX_SANDBOX_PROPOSAL_PATHS {
            return Err(field("sandbox.proposal.paths", "has too many entries"));
        }
        for path in &entry.paths {
            validate_token(path, "sandbox.proposal.paths")?;
        }
        proposals.push(SandboxProposal {
            name: entry.name.clone(),
            origin: entry.origin.clone(),
            protocol,
            paths: entry.paths.clone(),
        });
    }
    Ok(proposals)
}

fn validate_refused(raw: &[RawSandboxRefused]) -> Result<Vec<SandboxRefused>, DefinitionError> {
    if raw.len() > MAX_SANDBOX_REFUSED {
        return Err(field("sandbox.refused", "has too many entries"));
    }
    let mut refused = Vec::with_capacity(raw.len());
    for entry in raw {
        if entry.login.is_empty()
            || entry.login.len() > MAX_REFUSED_LOGIN_BYTES
            || entry.login.chars().any(char::is_control)
        {
            return Err(field(
                "sandbox.refused.login",
                "must be 1..=128 bytes without control characters",
            ));
        }
        if entry.reason.is_empty()
            || entry.reason.len() > MAX_REFUSED_REASON_BYTES
            || entry.reason.chars().any(char::is_control)
        {
            return Err(field(
                "sandbox.refused.reason",
                "must be 1..=512 bytes without control characters",
            ));
        }
        refused.push(SandboxRefused {
            login: entry.login.clone(),
            reason: entry.reason.clone(),
        });
    }
    Ok(refused)
}

fn parse_source(raw: &str) -> Result<Source, DefinitionError> {
    match raw {
        "claude-subscription" => Ok(Source::ClaudeSubscription),
        "api-key" => Ok(Source::ApiKey),
        "gateway" => Ok(Source::Gateway),
        _ => Err(field(
            "sandbox.login.source",
            "must be claude-subscription, api-key or gateway",
        )),
    }
}

fn parse_protocol(raw: &str, name: &'static str) -> Result<Protocol, DefinitionError> {
    match raw {
        "responses" => Ok(Protocol::Responses),
        "chat" => Ok(Protocol::Chat),
        "anthropic" => Ok(Protocol::Anthropic),
        "gemini" => Ok(Protocol::Gemini),
        _ => Err(field(name, "must be responses, chat, anthropic or gemini")),
    }
}

fn validate_env_name(name: &str) -> Result<(), DefinitionError> {
    let mut bytes = name.bytes();
    let valid_first = bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_');
    let valid_rest = bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
    if !valid_first || !valid_rest {
        return Err(field(
            "sandbox.login.env",
            "environment variable name must match [A-Za-z_][A-Za-z0-9_]*",
        ));
    }
    if FORBIDDEN_ENV_NAMES.contains(&name)
        || FORBIDDEN_ENV_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
    {
        return Err(field(
            "sandbox.login.env",
            "environment variable name is reserved by the host or guest",
        ));
    }
    Ok(())
}

/// Rejects any bare `{<ident>}` placeholder outside [`ALLOWED_PLACEHOLDERS`]
/// in a static guest file while allowing structural braces used by JSON, YAML,
/// and source files (e.g. `{ "key": "value" }` or `{}`).
pub(super) fn validate_file_placeholders(
    value: &str,
    name: &'static str,
) -> Result<(), DefinitionError> {
    let bytes = value.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'{' {
            i += 1;
            continue;
        }
        let mut cursor = i + 1;
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor < bytes.len() && (bytes[cursor].is_ascii_alphabetic() || bytes[cursor] == b'_') {
            cursor += 1;
            while cursor < bytes.len()
                && (bytes[cursor].is_ascii_alphanumeric() || bytes[cursor] == b'_')
            {
                cursor += 1;
            }
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            if cursor < bytes.len() && bytes[cursor] == b'}' {
                let token = &value[i..=cursor];
                if !ALLOWED_PLACEHOLDERS.contains(&token) {
                    return Err(field(
                        name,
                        "placeholder must be {base_url}, {placeholder}, {model} or {workdir}",
                    ));
                }
                i = cursor + 1;
                continue;
            }
        }
        i += 1;
    }
    Ok(())
}

/// Rejects any `{...}` placeholder outside [`ALLOWED_PLACEHOLDERS`] and any
/// unmatched brace.
pub(super) fn validate_placeholders(
    value: &str,
    name: &'static str,
) -> Result<(), DefinitionError> {
    let mut rest = value;
    while let Some(open) = rest.find(['{', '}']) {
        if rest.as_bytes()[open] == b'}' {
            return Err(field(name, "contains an unmatched placeholder brace"));
        }
        let after_open = &rest[open..];
        let Some(close) = after_open.find('}') else {
            return Err(field(name, "contains an unclosed placeholder"));
        };
        let token = &after_open[..=close];
        if !ALLOWED_PLACEHOLDERS.contains(&token) {
            return Err(field(
                name,
                "placeholder must be {base_url}, {placeholder}, {model} or {workdir}",
            ));
        }
        rest = &after_open[close + 1..];
    }
    Ok(())
}

fn is_valid_login_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn is_valid_proposal_origin(origin: &str) -> bool {
    let Some(rest) = origin.strip_prefix("https://") else {
        return false;
    };
    !rest.is_empty()
        && !rest.contains(['@', '?', '#', '\\'])
        && !origin.chars().any(char::is_control)
        && !rest.starts_with('/')
}
