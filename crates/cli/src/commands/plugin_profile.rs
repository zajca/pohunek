//! `pohunek plugin profile`: pin host agent profiles to installed packages.
//!
//! A host agent profile (`<config_dir>/agents/<name>.toml`) extends a base
//! runtime. When an installed package serves that runtime, the profile must
//! carry an explicit `package` and `digest` pin. A profile moves to another
//! digest only through `migrate`, which asks the daemon to rewrite exactly
//! those two keys under its package lifecycle authority; this command never
//! writes or removes the file itself: `create` and `rm` are daemon methods
//! too. `list` is informational: it reads the files with its
//! own reader, and the daemon decides what a profile resolves to.
//!
//! Profile files can hold secret `[env]` values. Nothing here deserializes
//! `[env]`, prints file content, or echoes a parse error's source line: a
//! diagnostic names a key or a line number only.

// Rust guideline compliant 2026-10-13

use std::fmt::Write as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use pohunek_platform::filesystem::{EntryKind, FsError, TrustedDir};
use protocol::{
    method, official_package_install_only_step, PackageBindProfileParams, PackageBindProfileResult,
    PackageBindStatus, PackageCreatePresetParams, PackageCreateProfileParams,
    PackageCreateProfileResult, PackageCreateProfileStatus, PackageDigest, PackageId, PackageInfo,
    PackageOrigin, PackageRemoveProfileParams, PackageRemoveProfileResult, ProfileDigest,
    RuntimeId, MAX_CONFIG_NAME_BYTES,
};
use serde::Serialize;
use sha2::{Digest as _, Sha256};
use toml_edit::{DocumentMut, TomlError};

use super::plugin::{
    list, print_output, render_table, sanitize, short_digest, state_label, summary, DigestSelector,
    Error,
};
use crate::client::Client;
use crate::commands::profile_bind::{self, PinCheck, UNCHECKED_PIN_NOTE};
use crate::commands::profile_fold::{self, FoldArgs};
use crate::commands::session::{agent_option_map, parse_agent_option};
use crate::error::CliError;
use crate::paths::Paths;
use crate::target::LOCAL_HOST;

/// Directory under pohunek's config dir that holds host agent profiles.
pub(crate) const AGENTS_DIR: &str = "agents";

/// Extension of a profile file.
const PROFILE_EXTENSION: &str = ".toml";

/// Longest accepted profile name in bytes.
///
/// The shared [`MAX_CONFIG_NAME_BYTES`] bound of the protocol, enforced
/// identically by the daemon's `validate_name`: the CLI and the daemon refuse
/// the same names, so a profile the daemon would reject with `invalid_name`
/// never shows up in listings or completion. (Filesystems cap a file name at
/// 255 bytes, which is why this used to sit at 250; the shared cap is tighter.)
const PROFILE_NAME_MAX_BYTES: usize = MAX_CONFIG_NAME_BYTES;

/// Most directory entries one listing or completion reads.
///
/// A host holds a handful of profiles; the bound keeps a directory flooded
/// with files from stalling the command or a shell completion.
pub(crate) const MAX_PROFILE_ENTRIES: usize = 1024;

/// Largest profile file read, in bytes.
///
/// Real profiles are a few hundred bytes. The bound keeps a hostile or runaway
/// file from exhausting memory before it is parsed.
const MAX_PROFILE_BYTES: usize = 1 << 20;

/// Characters of a file digest shown in the listing table: `sha256:` and 12 hex.
const FILE_DIGEST_SHORT_CHARS: usize = "sha256:".len() + 12;

/// Permission bits that let another account modify a file.
const OTHERS_WRITE_BITS: u32 = 0o022;

/// Permission bits of a file mode.
const MODE_BITS: u32 = 0o7777;

/// `pohunek plugin profile` subcommands.
#[derive(Debug, Subcommand)]
pub(crate) enum ProfileAction {
    /// List host agent profiles and whether each needs a package pin.
    ///
    /// Reads `agents/*.toml` under the pohunek config directory. States:
    /// `builtin` (the base is the built-in `shell`; nothing to do), `pinned`,
    /// `needs_migration` (an installed package serves the base runtime but the
    /// profile pins none), `package_not_installed` (no installed package
    /// serves the base, so the profile cannot launch), `package_unavailable`
    /// (an installed package that may serve the base cannot be loaded; run
    /// `pohunek plugin doctor`), `pin_not_installed` (the pinned digest is not
    /// installed), `preset` (a preset of another profile) and `unreadable`.
    List {
        /// Emit machine-readable JSON instead of a table.
        #[arg(long)]
        json: bool,
        /// Show every profile, including `agent` and `hidden` audiences.
        /// By default only `owner` profiles (absent or `owner` audience)
        /// show; an `unreadable` file always shows because its audience
        /// cannot be known.
        #[arg(long)]
        all: bool,
    },

    /// Pin a profile to an installed package; the daemon rewrites only its
    /// `package` and `digest` keys.
    ///
    /// Without `--digest` the profile moves to the selected, enabled package
    /// that serves its base runtime. Nothing is rewritten until you repeat the
    /// command with `--yes`. A profile never changes digest through `plugin
    /// update` or `plugin select`.
    Migrate(MigrateArgs),

    /// Create a profile pinned to the selected package of its base runtime,
    /// or a preset of an existing profile.
    ///
    /// The daemon composes and validates the profile, then writes it
    /// atomically at mode 0600. `[env]` holds only the base runtime's config
    /// home variable, set from `--home`; secrets are passed by name with
    /// `--secret-env` and never as values; `--options-file` adds the
    /// `[options]` tables of a file. `--preset-of <PARENT>` writes a preset
    /// instead, selecting choices with `--opt OPTION=CHOICE` and refusing
    /// launch selections with `--locked`. An existing name is refused unless
    /// `--replace` names the digest `plugin profile list --json` reports for
    /// it. `--dry-run` prints the profile and its digest and writes nothing.
    Create(CreateArgs),

    /// Remove a host agent profile or preset whose file still has the
    /// digest `plugin profile list --json --all` reports for it.
    ///
    /// The daemon removes the file under its package lifecycle authority; a
    /// file with another digest is left as found. A built-in or
    /// package-served runtime name, a profile a running session uses and a
    /// profile a preset names as its parent are refused: remove the presets
    /// first. A stopped session of a removed profile resumes only once the
    /// profile is restored.
    Rm(RmArgs),

    /// Show one agent profile as the daemon resolves it: labels, base
    /// runtime, availability, version and the options a session can select
    /// with `session new --opt OPTION=CHOICE`.
    ///
    /// Reads the daemon's `host.inspect` inventory; the profile file itself is
    /// not read, so no `[env]` or choice value is ever printed. A choice is
    /// unavailable when its `min_runtime` is above the runtime's version, or
    /// when the runtime reports no version.
    Show(ShowArgs),

    /// Propose how two or more profiles that differ only in `args` and
    /// `[env]` collapse into one parent with `[options]` and one preset per
    /// input; prints the proposal and writes nothing.
    ///
    /// `--dry-run` is required. Each differing flag group of `args` becomes
    /// an option whose choices are the inputs' variants (`none` where an
    /// input lacks the flag), and each differing `[env]` key an `env-<key>`
    /// option. Env values are never printed: the proposal holds a
    /// `<value of KEY from PROFILE>` placeholder for each. An input that is
    /// a preset, declares `[options]` or differs in another launch key is
    /// refused (`fold_incompatible`), as is an argument that looks like a
    /// credential (`fold_credential_literal`).
    Fold(FoldArgs),
}

impl ProfileAction {
    /// Whether the subcommand requested `--json` output.
    pub(crate) fn wants_json(&self) -> bool {
        match self {
            Self::List { json, .. } => *json,
            Self::Migrate(args) => args.json,
            Self::Create(args) => args.json,
            Self::Rm(args) => args.json,
            Self::Show(args) => args.json,
            Self::Fold(args) => args.json(),
        }
    }
}

/// Arguments of `pohunek plugin profile show`.
#[derive(Debug, Clone, Args)]
pub(crate) struct ShowArgs {
    /// Profile name: the file name under `agents/` without `.toml`.
    #[arg(value_name = "NAME", value_parser = parse_profile_name)]
    name: String,
    /// Emit the inventory entry as machine-readable JSON instead of text.
    #[arg(long)]
    json: bool,
}

/// Arguments of `pohunek plugin profile create`.
#[derive(Debug, Clone, Args)]
pub(crate) struct CreateArgs {
    /// Profile name: the file name under `agents/` without `.toml`.
    #[arg(value_name = "NAME", value_parser = parse_profile_name)]
    name: String,
    /// Base runtime the profile extends: `shell` or a package-served runtime.
    /// Required unless `--preset-of` creates a preset.
    #[arg(
        long,
        value_name = "RUNTIME",
        value_parser = parse_base,
        required_unless_present = "preset_of"
    )]
    base: Option<RuntimeId>,
    /// Absolute path of the agent's config home. The daemon writes it to the
    /// config home variable the base runtime declares, such as
    /// `CLAUDE_CONFIG_DIR` or `CODEX_HOME`.
    #[arg(long, value_name = "ABS_PATH")]
    home: Option<String>,
    /// Absolute path of the launch program, written as `program`, in place of
    /// the base runtime's program. The daemon accepts only a regular executable
    /// file that only you or root can write.
    #[arg(
        long,
        value_name = "ABS_PATH",
        value_parser = parse_program,
        conflicts_with = "preset_of"
    )]
    program: Option<String>,
    /// Launch argument appended to the program; repeat for several. A value
    /// that looks like a credential is refused.
    #[arg(long = "arg", value_name = "ARG", allow_hyphen_values = true)]
    args: Vec<String>,
    /// Name of a secret variable a session launch fills; repeat for several.
    /// Names only, never values.
    #[arg(long = "secret-env", value_name = "NAME")]
    secret_env: Vec<String>,
    /// TOML file whose only root key is `options`: the `[options.<id>]`
    /// tables of the new profile, validated with the load rules of a launch.
    #[arg(long, value_name = "PATH")]
    options_file: Option<PathBuf>,
    /// Create a preset of this existing profile instead of a full profile.
    #[arg(
        long,
        value_name = "PARENT",
        value_parser = parse_profile_name,
        conflicts_with_all = ["base", "home", "program", "args", "secret_env", "options_file"]
    )]
    preset_of: Option<String>,
    /// A choice the preset selects, as `OPTION=CHOICE`; repeat for several
    /// options, each at most once.
    #[arg(
        long = "opt",
        value_name = "OPTION=CHOICE",
        value_parser = parse_agent_option,
        requires = "preset_of"
    )]
    opts: Vec<(String, String)>,
    /// The preset refuses option selections at launch.
    #[arg(long, requires = "preset_of")]
    locked: bool,
    /// Replace the existing profile whose file digest this is.
    #[arg(long, value_name = "DIGEST", value_parser = parse_profile_digest)]
    replace: Option<ProfileDigest>,
    /// Validate and print the profile and its digest without writing.
    #[arg(long)]
    dry_run: bool,
    /// Emit machine-readable JSON instead of text.
    #[arg(long)]
    json: bool,
}

/// Arguments of `pohunek plugin profile rm`.
#[derive(Debug, Clone, Args)]
pub(crate) struct RmArgs {
    /// Profile name: the file name under `agents/` without `.toml`.
    #[arg(value_name = "NAME", value_parser = parse_profile_name)]
    name: String,
    /// The profile file's current digest, as `plugin profile list --json
    /// --all` reports it in `file_digest`.
    #[arg(long = "digest", value_name = "DIGEST", value_parser = parse_profile_digest)]
    file_digest: ProfileDigest,
    /// Emit machine-readable JSON instead of text.
    #[arg(long)]
    json: bool,
}

fn parse_base(value: &str) -> Result<RuntimeId, String> {
    RuntimeId::parse(value).map_err(|_malformed| format!("`{value}` is not a runtime id"))
}

/// Longest `--program` path the CLI accepts, in bytes.
///
/// Matches `PATH_MAX` on Linux, the longest path a kernel exec accepts; the
/// daemon enforces the same bound on the composed profile.
const MAX_PROGRAM_PATH_BYTES: usize = 4096;

/// Shape check of `--program`: an absolute path without control characters.
///
/// Only the shape is checked here. The daemon decides whether the file is a
/// regular executable that only the owner or root can write.
fn parse_program(value: &str) -> Result<String, String> {
    if !Path::new(value).is_absolute() {
        return Err("expected an absolute path".to_owned());
    }
    if value.len() > MAX_PROGRAM_PATH_BYTES {
        return Err(format!("expected at most {MAX_PROGRAM_PATH_BYTES} bytes"));
    }
    if value.chars().any(char::is_control) {
        return Err("expected no control characters".to_owned());
    }
    Ok(value.to_owned())
}

fn parse_profile_digest(value: &str) -> Result<ProfileDigest, String> {
    ProfileDigest::parse(value)
        .map_err(|_malformed| "expected `sha256:<64 lowercase hex>`".to_owned())
}

/// Arguments of `pohunek plugin profile migrate`.
#[derive(Debug, Clone, Args)]
pub(crate) struct MigrateArgs {
    /// Profile name: the file name under `agents/` without `.toml`.
    #[arg(value_name = "NAME", value_parser = parse_profile_name)]
    name: String,
    /// Pin to the installed package with this digest: the full
    /// `sha256:<64 hex>` or a unique hex prefix of at least 12 characters.
    #[arg(long, value_name = "DIGEST")]
    digest: Option<DigestSelector>,
    /// Consent to the rewrite after reviewing the change.
    #[arg(long)]
    yes: bool,
    /// Emit machine-readable JSON instead of text.
    #[arg(long)]
    json: bool,
}

/// Whether `name` is a valid profile name.
///
/// Mirrors the daemon's guard (`validate_name` in
/// `crates/daemon/src/project/config.rs`): non-empty, only ASCII letters,
/// digits, `.`, `_` and `-`, no leading `.` or `-`, no `..`, and at most
/// [`MAX_CONFIG_NAME_BYTES`] bytes — the same shared constant, so both sides
/// accept and refuse exactly the same names.
pub(crate) fn is_valid_profile_name(name: &str) -> bool {
    let Some(first) = name.chars().next() else {
        return false;
    };
    name.len() <= PROFILE_NAME_MAX_BYTES
        && first != '.'
        && first != '-'
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

pub(super) fn parse_profile_name(value: &str) -> Result<String, String> {
    if is_valid_profile_name(value) {
        Ok(value.to_owned())
    } else if value.len() > MAX_CONFIG_NAME_BYTES {
        Err(format!(
            "profile names are at most {MAX_CONFIG_NAME_BYTES} bytes ({} given)",
            value.len()
        ))
    } else {
        Err(
            "expected letters, digits, `.`, `_` and `-`, with no leading `.` or `-` and no `..`"
                .to_owned(),
        )
    }
}

/// Profile names present in the agents directory, for shell completion.
///
/// Reads names only, never file content, and returns nothing on any failure.
pub(crate) fn profile_names(agents_dir: &Path) -> Vec<String> {
    let Ok(Some(dir)) = open_agents_dir(agents_dir) else {
        return Vec::new();
    };
    let Ok((names, _truncated)) = dir.entry_names_limited(MAX_PROFILE_ENTRIES) else {
        return Vec::new();
    };
    let mut names: Vec<String> = names
        .iter()
        .filter_map(|name| name.to_str()?.strip_suffix(PROFILE_EXTENSION))
        .filter(|stem| is_valid_profile_name(stem))
        .map(str::to_owned)
        .collect();
    names.sort();
    names
}

/// The keys of a profile the commands read.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProfileHead {
    base: RuntimeId,
    package: Option<PackageId>,
    digest: Option<PackageDigest>,
    display_name: Option<String>,
    audience: Option<String>,
}

/// Validate a profile `display_name` value with the daemon's rule: trimmed
/// free text within the byte bound, with no hidden or separator character.
/// Diagnostics are fixed and never echo the value.
fn validate_display_name(value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err("display_name must not be empty".to_owned());
    }
    if trimmed.len() > protocol::MAX_PROFILE_DISPLAY_NAME_BYTES {
        return Err(format!(
            "display_name exceeds {} bytes",
            protocol::MAX_PROFILE_DISPLAY_NAME_BYTES
        ));
    }
    if trimmed
        .chars()
        .any(pohunek_worker_protocol::is_hidden_or_separator)
    {
        return Err(
            "display_name must not contain control, separator or format characters".to_owned(),
        );
    }
    Ok(trimmed.to_owned())
}

/// Validate a profile `audience` value with the daemon's fixed message.
fn validate_audience(value: &str) -> Result<String, String> {
    match value {
        "owner" | "agent" | "hidden" => Ok(value.to_owned()),
        _ => Err("audience must be one of owner, agent, hidden".to_owned()),
    }
}
/// Describe a TOML parse failure by message and line only.
///
/// The error's own `Display` quotes the offending source line, which can be an
/// `[env]` entry carrying a secret.
fn toml_diagnostic(content: &str, error: &TomlError) -> String {
    let message = sanitize(error.message());
    match error.span() {
        Some(span) => {
            let line = content
                .get(..span.start)
                .map_or(1, |head| head.matches('\n').count() + 1);
            format!("line {line}: {message}")
        }
        None => message,
    }
}

/// Read `base`, `package`, `digest` and the presentation labels from profile
/// text.
///
/// Diagnostics name keys and lines, never values.
fn parse_head(text: &str) -> Result<ProfileHead, String> {
    let document: DocumentMut = text
        .parse()
        .map_err(|error: TomlError| toml_diagnostic(text, &error))?;
    let base = string_key(&document, "base")?.ok_or_else(|| "`base` is missing".to_owned())?;
    let base = RuntimeId::parse(base).map_err(|_invalid| "`base` is not a valid runtime id")?;
    let package = string_key(&document, "package")?
        .map(PackageId::parse)
        .transpose()
        .map_err(|_invalid| "`package` is not a valid package id")?;
    let digest = string_key(&document, "digest")?
        .map(PackageDigest::parse)
        .transpose()
        .map_err(|_invalid| "`digest` is not a valid package digest")?;
    // Presentation labels validate with the daemon's fixed messages; an
    // invalid value makes the entry `unreadable` instead of hiding a broken
    // file behind a silently dropped label.
    let display_name = string_key(&document, "display_name")?
        .map(validate_display_name)
        .transpose()?;
    let audience = string_key(&document, "audience")?
        .map(validate_audience)
        .transpose()?;
    Ok(ProfileHead {
        base,
        package,
        digest,
        display_name,
        audience,
    })
}

/// The keys of a preset the listing reads.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PresetHead {
    parent: String,
    display_name: Option<String>,
    audience: Option<String>,
}

/// Root keys a preset file may hold.
const PRESET_ROOT_KEYS: [&str; 4] = ["preset", "display_name", "audience", "recovery_note"];

/// Read a preset's parent and presentation labels, or `None` when the text
/// is no preset (its root holds no `preset` key).
///
/// Mirrors the daemon's shape rules for a preset; diagnostics name keys
/// only.
fn parse_preset_head(text: &str) -> Result<Option<PresetHead>, String> {
    let document: DocumentMut = text
        .parse()
        .map_err(|error: TomlError| toml_diagnostic(text, &error))?;
    let Some(preset) = document.get("preset") else {
        return Ok(None);
    };
    if document
        .iter()
        .any(|(key, _)| !PRESET_ROOT_KEYS.contains(&key))
    {
        return Err(
            "a preset holds only [preset], display_name, audience and recovery_note".to_owned(),
        );
    }
    let parent = preset
        .as_table_like()
        .and_then(|table| table.get("parent"))
        .and_then(toml_edit::Item::as_str)
        .ok_or_else(|| "`preset.parent` is missing".to_owned())?;
    if !is_valid_profile_name(parent) {
        return Err("`preset.parent` is not a valid profile name".to_owned());
    }
    let display_name = string_key(&document, "display_name")?
        .map(validate_display_name)
        .transpose()?;
    let audience = string_key(&document, "audience")?
        .map(validate_audience)
        .transpose()?;
    Ok(Some(PresetHead {
        parent: parent.to_owned(),
        display_name,
        audience,
    }))
}

fn string_key<'a>(document: &'a DocumentMut, key: &str) -> Result<Option<&'a str>, String> {
    match document.get(key) {
        None => Ok(None),
        // The fixed daemon texts name the key only, never the value (serde
        // would quote the offending value: `invalid type: integer 5`).
        Some(item) => item.as_str().map(Some).ok_or_else(|| match key {
            "display_name" => "display_name must be a string".to_owned(),
            "audience" => "audience must be one of owner, agent, hidden".to_owned(),
            _ => format!("`{key}` must be a string"),
        }),
    }
}

/// State of a profile relative to the installed packages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ProfileState {
    /// The base runtime is built into the daemon; nothing to do.
    Builtin,
    /// The profile pins an installed package that serves its base runtime.
    Pinned,
    /// An installed package serves the base runtime and the pin is missing,
    /// incomplete or points at another package.
    NeedsMigration,
    /// The base runtime is not built in and no installed package serves it,
    /// so a launch fails with `runtime_not_installed`.
    PackageNotInstalled,
    /// Either the pinned digest is installed but cannot be loaded, or the
    /// profile pins nothing, its base runtime is not built in, no installed
    /// package serves it, and an installed package that may serve it cannot be
    /// loaded.
    PackageUnavailable,
    /// The pinned digest is not installed.
    PinNotInstalled,
    /// A preset of another profile, from which it launches.
    Preset,
    /// The file cannot be read or parsed.
    Unreadable,
}

impl ProfileState {
    fn label(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::Pinned => "pinned",
            Self::NeedsMigration => "needs_migration",
            Self::PackageNotInstalled => "package_not_installed",
            Self::PackageUnavailable => "package_unavailable",
            Self::PinNotInstalled => "pin_not_installed",
            Self::Preset => "preset",
            Self::Unreadable => "unreadable",
        }
    }
}

/// Whether `base` is an official alias, a runtime whose official package the
/// release archive ships.
fn is_official_alias(base: &RuntimeId) -> bool {
    matches!(
        base.as_str(),
        RuntimeId::CODEX | RuntimeId::CLAUDE | RuntimeId::HERMES
    )
}

/// Whether `info` is installed but cannot be loaded, and may therefore serve
/// `base`.
///
/// The daemon reports no runtime for a package whose root or descriptor fails
/// to load, so the runtime it would serve is unknown. An official alias is
/// claimable only by a catalog-authorized package, and only the official
/// package of that alias may serve it.
fn may_serve_unloaded(info: &PackageInfo, base: &RuntimeId) -> bool {
    info.runtime_id.is_none()
        && (!is_official_alias(base)
            || (info.origin == PackageOrigin::Official
                && info.package.id.as_str() == protocol::official_package_id(base)))
}

/// The step that pins the profile `name` once its base is served.
fn migrate_step(name: &str) -> String {
    format!("pin the profile to it with `pohunek plugin profile migrate {name}`")
}

/// The recovery for the profile `name`, whose unpinned `base` neither the
/// daemon builds in nor any installed package serves or may serve.
///
/// An official alias names the install of its official package from the
/// release archive, mirroring the daemon's launch refusal of such a profile.
/// The enable alternative is left out: a disabled package that serves the base
/// classifies as [`ProfileState::NeedsMigration`], so none is installed here.
/// `name` passed [`is_valid_profile_name`] and `base` is a validated
/// [`RuntimeId`], so echoing both is safe.
fn install_hint(name: &str, base: &RuntimeId) -> String {
    let install = if is_official_alias(base) {
        official_package_install_only_step(base)
    } else {
        format!("install a package that serves `{base}`")
    };
    format!("{install}, then {}", migrate_step(name))
}

/// The recovery for the profile `name`, whose unpinned `base` an installed but
/// unloadable package may serve.
///
/// The repair depends on the fault: a missing root is restored by reinstalling
/// the same archive, while a modified or unsafe root refuses that reinstall
/// (`package_root_invalid`, or `package_identity_installed` for another archive
/// of its version). The hint therefore names the doctor, which reports the
/// fault and its repair.
fn unavailable_hint(name: &str, base: &RuntimeId) -> String {
    format!(
        "an installed package that may serve `{base}` cannot be loaded; run `pohunek plugin doctor` and repair it, then {}",
        migrate_step(name)
    )
}

/// The recovery for a profile pinned to a package that is installed but cannot
/// be loaded.
///
/// The pin already names the digest, so migrating would pin the same digest
/// again; only the repair of the installed package applies.
fn pinned_unavailable_hint() -> String {
    "the pinned package is installed but cannot be loaded; run `pohunek plugin doctor` and repair it"
        .to_owned()
}

/// Classify the readable profile `name` against the installed packages.
fn classify(
    name: &str,
    head: &ProfileHead,
    packages: &[PackageInfo],
) -> (ProfileState, Option<String>) {
    let serves_base = |info: &PackageInfo| info.runtime_id.as_ref() == Some(&head.base);
    match (&head.package, &head.digest) {
        (Some(package), Some(digest)) => {
            match packages.iter().find(|info| &info.digest == digest) {
                None => (ProfileState::PinNotInstalled, None),
                Some(info) if &info.package.id == package && serves_base(info) => {
                    (ProfileState::Pinned, None)
                }
                Some(info) if &info.package.id == package && info.runtime_id.is_none() => (
                    ProfileState::PackageUnavailable,
                    Some(pinned_unavailable_hint()),
                ),
                Some(_) => (
                    ProfileState::NeedsMigration,
                    Some("the pinned package does not serve the base runtime".to_owned()),
                ),
            }
        }
        (None, None) => {
            if packages.iter().any(serves_base) {
                (ProfileState::NeedsMigration, None)
            } else if head.base.as_str() == RuntimeId::SHELL {
                // The shell is the one runtime the daemon builds in.
                (ProfileState::Builtin, None)
            } else if packages
                .iter()
                .any(|info| may_serve_unloaded(info, &head.base))
            {
                (
                    ProfileState::PackageUnavailable,
                    Some(unavailable_hint(name, &head.base)),
                )
            } else {
                (
                    ProfileState::PackageNotInstalled,
                    Some(install_hint(name, &head.base)),
                )
            }
        }
        _ => (
            ProfileState::NeedsMigration,
            Some("`package` and `digest` must be set together".to_owned()),
        ),
    }
}

/// One profile in a listing.
#[derive(Debug, Serialize)]
struct ProfileEntry {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    base: Option<RuntimeId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    package: Option<PackageId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    digest: Option<PackageDigest>,
    /// Digest of the profile file, the value `create --replace` expects.
    #[serde(skip_serializing_if = "Option::is_none")]
    file_digest: Option<ProfileDigest>,
    /// The profile's `display_name` key, as written.
    #[serde(skip_serializing_if = "Option::is_none")]
    display_name: Option<String>,
    /// The profile's `audience` key (`owner`, `agent` or `hidden`).
    #[serde(skip_serializing_if = "Option::is_none")]
    audience: Option<String>,
    /// The parent profile of a preset.
    #[serde(skip_serializing_if = "Option::is_none")]
    preset_of: Option<String>,
    state: ProfileState,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

/// Result of `profile list`.
#[derive(Debug, Serialize)]
struct ProfileListing {
    profiles: Vec<ProfileEntry>,
    /// Profiles held back by the default `owner`-only filter.
    hidden: usize,
    /// Whether the directory held more entries than were read.
    truncated: bool,
}

/// Whether the entry's audience shows in the default `owner`-only list.
/// An `unreadable` entry always shows: its audience cannot be known, and
/// hiding a broken file is worse than showing it.
fn shows_by_default(entry: &ProfileEntry) -> bool {
    if entry.state == ProfileState::Unreadable {
        return true;
    }
    matches!(entry.audience.as_deref(), None | Some("owner"))
}

/// Split the full listing into the rows to show and the held-back count.
fn apply_audience_filter(entries: Vec<ProfileEntry>, all: bool) -> (Vec<ProfileEntry>, usize) {
    if all {
        return (entries, 0);
    }
    let mut shown = Vec::new();
    let mut hidden = 0;
    for entry in entries {
        if shows_by_default(&entry) {
            shown.push(entry);
        } else {
            hidden += 1;
        }
    }
    (shown, hidden)
}

/// Why a profile file could not be loaded.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum LoadFault {
    /// No such file.
    Missing,
    /// The file fails the ownership, type or permission policy.
    Unsafe(&'static str),
    /// The file could not be read.
    Unreadable(&'static str),
}

impl LoadFault {
    pub(super) fn detail(&self) -> &'static str {
        match self {
            Self::Missing => "the file does not exist",
            Self::Unsafe(reason) | Self::Unreadable(reason) => reason,
        }
    }
}

/// Kind of a directory entry as the policy distinguishes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileKind {
    Regular,
    Symlink,
    Other,
}

/// Apply the profile-file policy the daemon enforces to its profiles: a
/// regular file owned by the current user and not group- or world-writable.
/// A symbolic link is refused because the daemon would execute its target.
fn check_file_policy(
    kind: FileKind,
    owner: u32,
    effective_user: u32,
    mode: u32,
) -> Result<(), &'static str> {
    match kind {
        FileKind::Symlink => return Err("the file is a symbolic link"),
        FileKind::Other => return Err("the file is not a regular file"),
        FileKind::Regular => {}
    }
    if owner != effective_user {
        return Err("the file is not owned by the current user");
    }
    if mode & OTHERS_WRITE_BITS != 0 {
        return Err("the file is group- or world-writable");
    }
    Ok(())
}

/// A profile file read through the trusted directory descriptor.
pub(super) struct LoadedProfile {
    pub(super) text: String,
}

/// The digest of profile file text, as `create --replace` compares it.
fn text_digest(text: &str) -> ProfileDigest {
    let hash = Sha256::digest(text.as_bytes());
    ProfileDigest::parse(&format!("sha256:{hash:x}"))
        .unwrap_or_else(|_invalid| unreachable!("a SHA-256 digest is 64 lowercase hex digits"))
}

/// The first hex characters of a profile file digest, with the `sha256:` prefix.
fn short_file_digest(digest: &ProfileDigest) -> String {
    let text = digest.as_str();
    let end = text
        .char_indices()
        .nth(FILE_DIGEST_SHORT_CHARS)
        .map_or(text.len(), |(index, _)| index);
    text[..end].to_owned()
}

fn profile_file_name(name: &str) -> String {
    format!("{name}{PROFILE_EXTENSION}")
}

/// Open the agents directory; `None` when it does not exist.
///
/// The directory must be owned by the current user and not group- or
/// world-writable, the daemon's own gate for host configuration.
pub(super) fn open_agents_dir(path: &Path) -> Result<Option<TrustedDir>, FsError> {
    match TrustedDir::open_absolute_owner_safe(path, OTHERS_WRITE_BITS) {
        Ok(dir) => Ok(Some(dir)),
        Err(error) if error.io_kind() == Some(std::io::ErrorKind::NotFound) => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn load_profile(dir: &TrustedDir, name: &str) -> Result<LoadedProfile, LoadFault> {
    let file = profile_file_name(name);
    let metadata = match std::fs::symlink_metadata(dir.path().join(&file)) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(LoadFault::Missing)
        }
        Err(_error) => return Err(LoadFault::Unreadable("the file could not be inspected")),
    };
    let file_type = metadata.file_type();
    let kind = if file_type.is_symlink() {
        FileKind::Symlink
    } else if file_type.is_file() {
        FileKind::Regular
    } else {
        FileKind::Other
    };
    let mode = metadata.mode() & MODE_BITS;
    check_file_policy(
        kind,
        metadata.uid(),
        nix::unistd::Uid::effective().as_raw(),
        mode,
    )
    .map_err(LoadFault::Unsafe)?;
    // The descriptor-level checks below revalidate type, owner, mode and link
    // count on the opened file, so a swap after the inspection fails closed.
    dir.entry_identity_with_mode(&file, EntryKind::RegularFile, mode)
        .map_err(|_error| LoadFault::Unreadable("the file failed the safety checks"))?
        .ok_or(LoadFault::Missing)?;
    let bytes = dir
        .read_file(&file, mode, MAX_PROFILE_BYTES)
        .map_err(|error| match error {
            FsError::FileTooLarge { .. } => LoadFault::Unreadable("the file is too large"),
            _ => LoadFault::Unreadable("the file could not be read safely"),
        })?;
    let text = String::from_utf8(bytes)
        .map_err(|_error| LoadFault::Unreadable("the file is not valid UTF-8"))?;
    Ok(LoadedProfile { text })
}

pub(super) fn directory_error(error: &FsError) -> Error {
    Error::ProfileDirectory {
        detail: sanitize(&error.to_string()),
    }
}

/// Build the listing of every profile file in `dir`, filtered to the rows
/// `--all` selects: by default only `owner` profiles show.
fn list_profiles(
    dir: Option<&TrustedDir>,
    packages: &[PackageInfo],
    all: bool,
) -> Result<ProfileListing, Error> {
    let Some(dir) = dir else {
        return Ok(ProfileListing {
            profiles: Vec::new(),
            hidden: 0,
            truncated: false,
        });
    };
    let (names, truncated) = dir
        .entry_names_limited(MAX_PROFILE_ENTRIES)
        .map_err(|error| directory_error(&error))?;
    let mut profiles = Vec::new();
    for entry in &names {
        let entry = entry.to_string_lossy();
        let Some(stem) = entry.strip_suffix(PROFILE_EXTENSION) else {
            continue;
        };
        profiles.push(profile_entry(dir, stem, packages));
    }
    profiles.sort_by(|left, right| left.name.cmp(&right.name));
    let (profiles, hidden) = apply_audience_filter(profiles, all);
    Ok(ProfileListing {
        profiles,
        hidden,
        truncated,
    })
}

fn unreadable_entry(name: &str, detail: String) -> ProfileEntry {
    ProfileEntry {
        name: sanitize(name),
        base: None,
        package: None,
        digest: None,
        file_digest: None,
        display_name: None,
        audience: None,
        preset_of: None,
        state: ProfileState::Unreadable,
        detail: Some(detail),
    }
}

fn profile_entry(dir: &TrustedDir, name: &str, packages: &[PackageInfo]) -> ProfileEntry {
    if !is_valid_profile_name(name) {
        return unreadable_entry(name, "not a valid profile name".to_owned());
    }
    let loaded = match load_profile(dir, name) {
        Ok(loaded) => loaded,
        Err(fault) => return unreadable_entry(name, fault.detail().to_owned()),
    };
    match parse_preset_head(&loaded.text) {
        Err(detail) => return unreadable_entry(name, detail),
        Ok(Some(preset)) => {
            return ProfileEntry {
                name: name.to_owned(),
                base: None,
                package: None,
                digest: None,
                file_digest: Some(text_digest(&loaded.text)),
                display_name: preset.display_name,
                audience: preset.audience,
                state: ProfileState::Preset,
                detail: Some(format!("preset of {}", preset.parent)),
                preset_of: Some(preset.parent),
            }
        }
        Ok(None) => {}
    }
    match parse_head(&loaded.text) {
        Err(detail) => unreadable_entry(name, detail),
        Ok(head) => {
            let (state, detail) = classify(name, &head, packages);
            ProfileEntry {
                name: name.to_owned(),
                base: Some(head.base),
                package: head.package,
                digest: head.digest,
                file_digest: Some(text_digest(&loaded.text)),
                display_name: head.display_name,
                audience: head.audience,
                preset_of: None,
                state,
                detail,
            }
        }
    }
}

fn render_listing(listing: &ProfileListing) -> String {
    // An empty table with no hidden profiles means no files at all. When
    // every profile is held back (all `agent`/`hidden`), the rows stay
    // empty but the footer below still names the hidden count: the owner
    // must see that the profiles exist instead of "no profiles".
    if listing.profiles.is_empty() && listing.hidden == 0 {
        return "No host agent profiles.\n".to_owned();
    }
    let rows: Vec<[String; 8]> = listing
        .profiles
        .iter()
        .map(|entry| {
            let state = entry.detail.as_deref().map_or_else(
                || entry.state.label().to_owned(),
                |detail| format!("{} ({detail})", entry.state.label()),
            );
            [
                entry.name.clone(),
                entry
                    .display_name
                    .as_deref()
                    .map_or_else(|| "-".to_owned(), sanitize),
                entry.audience.clone().unwrap_or_else(|| "-".to_owned()),
                entry
                    .base
                    .as_ref()
                    .map_or_else(|| "-".to_owned(), ToString::to_string),
                entry
                    .package
                    .as_ref()
                    .map_or_else(|| "-".to_owned(), ToString::to_string),
                entry
                    .digest
                    .as_ref()
                    .map_or_else(|| "-".to_owned(), short_digest),
                entry
                    .file_digest
                    .as_ref()
                    .map_or_else(|| "-".to_owned(), short_file_digest),
                state,
            ]
        })
        .collect();
    let mut output = render_table(
        [
            "NAME",
            "DISPLAY NAME",
            "AUDIENCE",
            "BASE",
            "PACKAGE",
            "DIGEST",
            "FILE",
            "STATE",
        ],
        &rows,
    );
    if listing.hidden > 0 {
        let _ = writeln!(
            output,
            "{} profiles hidden (agent/hidden audience); use --all",
            listing.hidden
        );
    }
    if listing.truncated {
        let _ = writeln!(
            output,
            "More than {MAX_PROFILE_ENTRIES} entries; the rest are not shown."
        );
    }
    output
}

/// Review of the change a preview announced.
fn render_review(result: &PackageBindProfileResult) -> String {
    let mut output = String::from("The profile would change:\n");
    let _ = writeln!(output, "Profile:     {}", result.profile);
    let _ = writeln!(output, "Base:        {}", result.base);
    let _ = writeln!(
        output,
        "Package:     {} {}",
        result.package.package.id, result.package.package.version
    );
    let _ = writeln!(output, "Digest:      {}", result.package.digest);
    let _ = writeln!(output, "State:       {}", state_label(&result.package));
    match &result.previous {
        None => {
            let _ = writeln!(output, "Current pin: none");
        }
        Some(digest) => {
            let _ = writeln!(output, "Current pin: {digest}");
        }
    }
    output
}

fn render_migration(result: &PackageBindProfileResult) -> String {
    let what = summary(
        &result.package.package.id,
        &result.package.package.version,
        &result.package.digest,
    );
    match result.status {
        PackageBindStatus::Unchanged => {
            format!(
                "Profile {} already pins {what}; nothing changed.\n",
                result.profile
            )
        }
        PackageBindStatus::Bound | PackageBindStatus::Preview => format!(
            "Pinned profile {} to {what}.\nThe daemon reads the profile at the next launch.\n",
            result.profile
        ),
        PackageBindStatus::Unknown => format!(
            "Profile {}: the daemon reported a status this client does not know for {what}; check `pohunek plugin profile list` before relying on the pin.\n",
            result.profile
        ),
    }
}

/// Run one `pohunek plugin profile` subcommand.
///
/// # Errors
///
/// Returns [`CliError`] when the agents directory is unusable (`list`), a
/// `--digest` prefix does not name one package, consent is missing, or the
/// daemon refuses or fails the request.
pub(crate) async fn run(action: ProfileAction) -> Result<(), CliError> {
    match action {
        ProfileAction::List { json, all } => {
            let paths = Paths::resolve()?;
            let mut client = Client::connect(LOCAL_HOST, &paths).await?;
            let packages = list(&mut client).await?.packages;
            let dir = open_agents_dir(&paths.config_dir.join(AGENTS_DIR))
                .map_err(|error| directory_error(&error))?;
            let listing = list_profiles(dir.as_ref(), &packages, all)?;
            print_output(json, &listing, || render_listing(&listing))
        }
        ProfileAction::Migrate(args) => run_migrate(&args).await,
        ProfileAction::Create(args) => run_create(&args).await,
        ProfileAction::Rm(args) => run_rm(&args).await,
        ProfileAction::Show(args) => run_show(&args).await,
        ProfileAction::Fold(args) => profile_fold::run(&args),
    }
}

/// Show the inventory entry of the profile `args.name` from the daemon's full
/// `host.inspect` answer.
async fn run_show(args: &ShowArgs) -> Result<(), CliError> {
    let paths = Paths::resolve()?;
    let mut client = Client::connect(LOCAL_HOST, &paths).await?;
    let capabilities = client
        .host_inspect_with(protocol::HostInspectParams::default())
        .await?;
    let entry = capabilities
        .runtimes
        .into_iter()
        .find(|entry| entry.agent == args.name)
        .ok_or_else(|| Error::ProfileNotFound {
            name: args.name.clone(),
        })?;
    print_output(args.json, &entry, || render_profile(&entry))
}

/// The human form of one inventory entry: a summary, then one table row per
/// option choice. Labels pass through [`sanitize`] like every other daemon
/// text this command prints.
fn render_profile(entry: &protocol::AgentRuntime) -> String {
    let mut output = format!("profile {}\n", entry.agent);
    if let Some(label) = &entry.display_name {
        let _ = writeln!(output, "  display name: {}", sanitize(label));
    }
    let audience = entry.audience.unwrap_or(protocol::ProfileAudience::Owner);
    let _ = writeln!(output, "  audience: {audience}");
    if let Some(base) = &entry.agent_base {
        let _ = writeln!(output, "  base: {}", base.as_wire());
    }
    let available = if entry.available { "yes" } else { "no" };
    let _ = writeln!(output, "  available: {available}");
    if let Some(version) = &entry.version {
        let support = match entry.supported {
            Some(true) => " (supported)",
            Some(false) => " (unsupported)",
            None => "",
        };
        let _ = writeln!(output, "  version: {}{support}", sanitize(version));
    }
    if entry.options.is_empty() {
        output.push_str("  options: none\n");
        return output;
    }
    let mut rows = Vec::new();
    for option in &entry.options {
        for (index, choice) in option.choices.iter().enumerate() {
            let first = index == 0;
            let status = if choice.available {
                "available".to_owned()
            } else {
                let reason = choice
                    .reason
                    .map_or_else(|| "unknown".to_owned(), |reason| reason.to_string());
                match &choice.min_runtime {
                    Some(floor) => format!("unavailable ({reason}, needs {})", sanitize(floor)),
                    None => format!("unavailable ({reason})"),
                }
            };
            let default = if choice.id == option.default { "*" } else { "" };
            rows.push([
                if first {
                    option.id.clone()
                } else {
                    String::new()
                },
                if first {
                    sanitize(&option.label)
                } else {
                    String::new()
                },
                format!("{}{default}", choice.id),
                sanitize(&choice.label),
                status,
            ]);
        }
    }
    output.push_str("options (* marks the default):\n");
    output.push_str(&render_table(
        ["OPTION", "LABEL", "CHOICE", "CHOICE LABEL", "STATUS"],
        &rows,
    ));
    output
}

/// Create the profile or preset through the daemon.
///
/// The capabilities are read first, so a daemon that predates the method or
/// the options field is told apart from a refusal and receives nothing.
async fn run_create(args: &CreateArgs) -> Result<(), CliError> {
    // The options file is read before the daemon is asked anything, so a
    // missing or oversized file fails without a connection.
    let options_toml = args
        .options_file
        .as_deref()
        .map(read_options_file)
        .transpose()?;
    let paths = Paths::resolve()?;
    let mut client = Client::connect(LOCAL_HOST, &paths).await?;
    let capabilities = client
        .host_inspect_with(protocol::HostInspectParams {
            skip_runtime_probes: Some(true),
        })
        .await?;
    if let Some(parent) = &args.preset_of {
        if !capabilities.package_create_preset_supported {
            return Err(Error::ProfileCreatePresetUnsupported.into());
        }
        let result = client
            .call::<method::PackageCreatePreset>(PackageCreatePresetParams {
                profile: args.name.clone(),
                parent: parent.clone(),
                options: agent_option_map(args.opts.clone())?,
                locked: args.locked,
                replace: args.replace.clone(),
                dry_run: args.dry_run,
            })
            .await?;
        return print_output(args.json, &result, || render_created(&result));
    }
    if !capabilities.package_create_profile_supported {
        return Err(Error::ProfileCreateUnsupported.into());
    }
    if options_toml.is_some() && !capabilities.package_create_profile_options_supported {
        return Err(Error::ProfileCreateOptionsUnsupported.into());
    }
    // An older daemon refuses the unknown `program` field, so the capability
    // check reports it before anything is sent.
    if args.program.is_some() && !capabilities.package_create_profile_program_supported {
        return Err(Error::ProfileCreateProgramUnsupported.into());
    }
    let Some(base) = args.base.clone() else {
        unreachable!("clap requires --base unless --preset-of is given")
    };
    let result = client
        .call::<method::PackageCreateProfile>(PackageCreateProfileParams {
            profile: args.name.clone(),
            base,
            home: args.home.clone(),
            args: args.args.clone(),
            secret_env: args.secret_env.clone(),
            options_toml,
            program: args.program.clone(),
            replace: args.replace.clone(),
            dry_run: args.dry_run,
        })
        .await?;
    print_output(args.json, &result, || render_created(&result))
}

/// The text of the `--options-file` at `path`: a regular file, not a symbolic link, of at most
/// [`MAX_PROFILE_BYTES`] bytes of UTF-8. Diagnostics never quote the file.
fn read_options_file(path: &Path) -> Result<String, Error> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let refused = |detail: &str| Error::OptionsFile {
        detail: detail.to_owned(),
    };
    // Opening a FIFO for reading blocks until a writer appears, and a device
    // may never end: the type is checked before the open, with the
    // `load_profile` rule that a symbolic link is refused, and again on the
    // handle, which is opened without following a link and without
    // blocking, so a swap after the inspection fails closed.
    let inspected =
        std::fs::symlink_metadata(path).map_err(|_error| refused("the file cannot be opened"))?;
    if !inspected.file_type().is_file() {
        return Err(refused("the path is not a regular file"));
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_error| refused("the file cannot be opened"))?;
    let metadata = file
        .metadata()
        .map_err(|_error| refused("the file cannot be inspected"))?;
    if !metadata.is_file() {
        return Err(refused("the path is not a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(
        u64::try_from(MAX_PROFILE_BYTES)
            .unwrap_or(u64::MAX)
            .saturating_add(1),
    )
    .read_to_end(&mut bytes)
    .map_err(|_error| refused("the file cannot be read"))?;
    if bytes.len() > MAX_PROFILE_BYTES {
        return Err(refused("the file is too large"));
    }
    String::from_utf8(bytes).map_err(|_error| refused("the file is not valid UTF-8"))
}

/// Remove the profile through the daemon.
///
/// The capabilities are read first, so a daemon that predates the method is
/// told apart from a refusal and receives nothing.
async fn run_rm(args: &RmArgs) -> Result<(), CliError> {
    let paths = Paths::resolve()?;
    let mut client = Client::connect(LOCAL_HOST, &paths).await?;
    let capabilities = client
        .host_inspect_with(protocol::HostInspectParams {
            skip_runtime_probes: Some(true),
        })
        .await?;
    if !capabilities.package_remove_profile_supported {
        return Err(Error::ProfileRemoveUnsupported.into());
    }
    let result = client
        .call::<method::PackageRemoveProfile>(PackageRemoveProfileParams {
            profile: args.name.clone(),
            digest: args.file_digest.clone(),
        })
        .await?;
    print_output(args.json, &result, || render_removed(&result))
}

fn render_removed(result: &PackageRemoveProfileResult) -> String {
    format!("removed {} digest {}\n", result.profile, result.file_digest)
}

fn render_created(result: &PackageCreateProfileResult) -> String {
    let verb = match result.status {
        PackageCreateProfileStatus::Preview => "would create",
        PackageCreateProfileStatus::Created => "created",
        PackageCreateProfileStatus::Replaced => "replaced",
        PackageCreateProfileStatus::Unknown => "processed",
    };
    let pinned = result.package.as_ref().map_or_else(String::new, |package| {
        format!(
            ", package {} {}",
            package.package.id,
            short_digest(&package.digest)
        )
    });
    let mut output = format!(
        "{verb} {} (base {}{pinned}) digest {}\n",
        result.profile, result.base, result.file_digest
    );
    if result.status == PackageCreateProfileStatus::Preview {
        output.push_str(&result.text);
    }
    output
}

async fn run_migrate(args: &MigrateArgs) -> Result<(), CliError> {
    let paths = Paths::resolve()?;
    let mut client = Client::connect(LOCAL_HOST, &paths).await?;
    let name = args.name.as_str();
    let requested = match &args.digest {
        None => None,
        Some(DigestSelector::Full(digest)) => Some(digest.clone()),
        Some(selector @ DigestSelector::Prefix(_)) => {
            let packages = list(&mut client).await?.packages;
            Some(resolve_prefix(name, selector, &packages)?)
        }
    };
    let preview = client
        .call::<method::PackageBindProfile>(PackageBindProfileParams {
            expected_previous: None,
            profile: name.to_owned(),
            digest: requested,
            dry_run: true,
        })
        .await?;
    if preview.status == PackageBindStatus::Unchanged {
        return print_output(args.json, &preview, || render_migration(&preview));
    }
    if !args.yes {
        if !args.json {
            print!("{}", render_review(&preview));
        }
        return Err(Error::ConsentRequired {
            verb: "migrating",
            summary: format!(
                "profile {name} to {}",
                summary(
                    &preview.package.package.id,
                    &preview.package.package.version,
                    &preview.package.digest
                )
            ),
        }
        .into());
    }
    // The call names the package the owner consented to, so a package
    // selected between the preview and this call cannot change the target, and
    // the pin the preview showed, so a pin made since is refused, not replaced.
    let check = PinCheck::probe(&mut client).await?;
    if !check.daemon_checks() {
        eprintln!("{UNCHECKED_PIN_NOTE}");
    }
    let bound = profile_bind::bind(
        &mut client,
        check,
        name,
        preview.package.digest.clone(),
        preview.previous.clone(),
    )
    .await?;
    print_output(args.json, &bound, || render_migration(&bound))
}

/// The one installed digest a hex prefix names.
fn resolve_prefix(
    name: &str,
    selector: &DigestSelector,
    packages: &[PackageInfo],
) -> Result<PackageDigest, Error> {
    let target = |detail: String| Error::ProfileTarget {
        name: name.to_owned(),
        detail,
    };
    let matching: Vec<&PackageInfo> = packages
        .iter()
        .filter(|info| selector.matches(&info.digest))
        .collect();
    match matching.as_slice() {
        [] => Err(target("no installed package has that digest".to_owned())),
        [only] => Ok(only.digest.clone()),
        several => {
            let listed: Vec<String> = several
                .iter()
                .map(|info| summary(&info.package.id, &info.package.version, &info.digest))
                .collect();
            Err(target(format!(
                "several packages match: {}; pass a longer --digest",
                listed.join(", ")
            )))
        }
    }
}

#[cfg(test)]
mod tests;
