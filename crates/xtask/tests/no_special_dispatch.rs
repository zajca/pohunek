//! Keeps per-agent special cases out of the daemon's production code.
//!
//! Launch, resume, fork, input framing, detection, probes, profile bases and
//! inventory resolve an agent through the runtime registry, so production code
//! under `crates/daemon/src`, `crates/daemon-store/src` and
//! `crates/native-session/src` must not name the built-in agents `codex`,
//! `claude` or `hermes`. A name in a string literal or an identifier (for
//! example `RuntimeRef::codex()` or `run_hermes_version_probe`) is a finding, in
//! any letter case; comments and test code (as classified by
//! `xtask::test_code`) are not scanned.
//!
//! The names that remain are data, work owned by another issue, or the
//! implementation of a compiled integration handler (which runtime uses a
//! handler is decided by its descriptor, never by a name here). One
//! exception is the frozen descriptor data of a retired built-in that a handler
//! keeps (`RetiredBuiltin`, the 0.34 built-in Codex and Claude): it binds the
//! official alias to the handler by name, but only to inspect and remove hooks
//! that built-in installed while nothing serves the alias, never to install. The upgrade preflight
//! likewise keeps the 0.34.2 built-in descriptors as frozen data, only to compare
//! their native reference check with the package that adopts them. Each
//! allow-list entry pins the exact trimmed text of every source line that still
//! names an agent in one file (a SHA-256 over those lines for the large
//! integration files owned wholesale by one issue) and states which issue
//! removes them or why they are data or handler code. A new occurrence, a replaced line, a
//! change to a line that already names an agent, and a removed occurrence all
//! fail the scan until the entry is updated. `regenerate_allow_list` (ignored)
//! prints the entries of the current tree.

// Rust guideline compliant 2026-10-12

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use sha2::{Digest, Sha256};

use xtask::test_code::{classify, read_sources, SourceFile};

/// Production sources the scan covers, as workspace-relative path prefixes,
/// one per crate that carries daemon-side launch and store logic.
const SCANNED_PREFIXES: &[&str] = &[
    "crates/daemon/src/",
    "crates/daemon-store/src/",
    "crates/native-session/src/",
];

/// Whether `path` (workspace-relative) is under a scanned prefix.
fn is_scanned(path: &str) -> bool {
    SCANNED_PREFIXES
        .iter()
        .any(|prefix| path.starts_with(prefix))
}

/// Agent names that must not appear in production code (lowercase).
const AGENT_NAMES: [&str; 3] = ["codex", "claude", "hermes"];

/// Who removes an allow-listed occurrence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Owner {
    /// Compiled integration handler implementations. A handler is selected by
    /// the id a runtime descriptor names; the Claude and Codex handlers still
    /// own their provider ids, config paths and asset code, which is data of
    /// the handler and not dispatch. The exception is a retired built-in's
    /// frozen descriptor data (`RetiredBuiltin`), which selects the handler by
    /// the alias name for inspecting and removing existing hooks only, never
    /// for an install.
    Handlers,
    /// The profile doctor reports runtime integrations it cannot inspect (#68).
    Doctor,
    /// Data tables that stay data: reserved ids and wire spellings.
    Data,
}

impl Owner {
    fn issue(self) -> &'static str {
        match self {
            Self::Handlers => "handlers",
            Self::Doctor => "#68",
            Self::Data => "data",
        }
    }
}

/// The approved occurrences of one file.
#[derive(Debug, Clone, Copy)]
enum Approved {
    /// The exact trimmed text of each naming line, sorted, duplicates kept.
    Lines(&'static [&'static str]),
    /// Number of naming lines and the SHA-256 (hex) over their sorted trimmed
    /// text, each followed by a newline.
    Digest(usize, &'static str),
}

/// Files with more naming lines than this are pinned by digest.
const DIGEST_THRESHOLD: usize = 60;

/// One file that may still name an agent: `(workspace-relative path, approved
/// occurrences, owner, reason)`.
type Entry = (&'static str, Approved, Owner, &'static str);

/// The trimmed text of the lines naming an agent, sorted.
type Occurrences = Vec<String>;

const ALLOW_LIST: &[Entry] = &[
    (
        "crates/daemon/src/agent/host/definition.rs",
        Approved::Lines(&[
    "HermesSafeText,",
    "InputTextPolicy::HermesSafeText => \"hermes_safe_text\",",
    "InputTextPolicy::HermesSafeText => InputRules::hermes(bracketed_paste, submit_delay),",
    "Self::HermesSafeText => InputTextPolicy::HermesSafeText,",
]),
        Owner::Data,
        "wire spelling of the `hermes_safe_text` input text policy",
    ),
    (
        "crates/daemon/src/agent/host/features.rs",
        Approved::Lines(&[
    "feature: \"integration-claude-launch-hook-v1\",",
    "feature: \"integration-codex-launch-hook-v1\",",
    "id: \"integration-claude-launch-hook-v1\",",
    "id: \"integration-codex-launch-hook-v1\",",
    "rule: GateRule::Value(\"integration.handler\", \"claude-launch-hook-v1\"),",
    "rule: GateRule::Value(\"integration.handler\", \"codex-launch-hook-v1\"),",
]),
        Owner::Data,
        "the runtime feature that gates the Claude launch-hook handler id in a descriptor, and that id as the gate's value",
    ),
    (
        "crates/daemon/src/agent/host/sandbox.rs",
        Approved::Lines(&[
    "\"claude-subscription\" => Ok(Source::ClaudeSubscription),",
    "\"must be claude-subscription, api-key or gateway\",",
    "\"must be omitted for claude-subscription\",",
    "\".codex/packages/standalone\",",
    "\".hermes/hermes-agent\",",
    "\".local/share/claude\",",
    "(Source::ClaudeSubscription, None) => None,",
    "(Source::ClaudeSubscription, Some(_)) => {",
    "Source::ClaudeSubscription => true,",
]),
        Owner::Data,
        "compiled program-root allow-list and wire spelling of the `claude-subscription` login source; no agent dispatch",
    ),
    (
        "crates/daemon/src/agent/host/transfer.rs",
        Approved::Lines(&[
    "Self::CwdSlugV1 => \"claude-cwd-v1\",",
]),
        Owner::Handlers,
        "the folder layout id a descriptor names for the compiled conversation handler",
    ),
    (
        "crates/daemon/src/agent/host/registry.rs",
        Approved::Lines(&[
    "pub const RESERVED_RUNTIME_IDS: [&str; 4] = [\"shell\", \"codex\", \"claude\", \"hermes\"];",
]),
        Owner::Data,
        "RESERVED_RUNTIME_IDS: ids no other source may claim",
    ),
    (
        "crates/daemon/src/agent/mod.rs",
        Approved::Lines(&[
    "HermesSafeText,",
    "Self::hermes(bracketed_paste, submit_delay)",
    "if self.text_policy == InputTextPolicy::HermesSafeText",
    "pub(crate) const fn hermes(bracketed_paste: bool, submit_delay: Duration) -> Self {",
    "text_policy: InputTextPolicy::HermesSafeText,",
]),
        Owner::Data,
        "the Hermes safe-text input policy a descriptor selects by name",
    ),
    (
        "crates/daemon/src/doctor.rs",
        Approved::Lines(&[
    "\"Hermes hook integration is unverified; this configured profile uses CLI-managed hooks, and the daemon has no inspection policy for its config home. Review its hook setup with Hermes's supported local tooling.\",",
    "&hermes_profiles,",
    "Ok(agent) if agent.base.as_str() == RuntimeId::HERMES => Some(name.clone()),",
    "checks.extend(hermes_profiles.iter().map(|name| {",
    "format!(\"agent_integration_hermes_profile_{}\", safe_profile_name(name)),",
    "hermes_profiles: &[String],",
    "let hermes_profiles: Vec<String> = configured",
]),
        Owner::Doctor,
        "issue #68 reports Hermes profiles as unverified because the daemon cannot inspect its CLI-managed integration",
    ),
    (
        "crates/daemon/src/integration/claude_launch.rs",
        Approved::Lines(&[
    "\"the installed Claude hook scripts are still registered in settings.json\";",
    "\"the user's Claude settings disable all hooks\";",
    ".chain(super::claude_notify_hook_commands(&notify_path))",
    ".map(|name| super::managed_hook_path(home, StatusAgent::Claude, name))",
    "Ok(Box::new(StagedClaudeLaunch {",
    "Some(&CLAUDE_LAUNCH_HOOK)",
    "actions: super::CLAUDE_REPORTED_ACTIONS.to_vec(),",
    "bytes: super::CLAUDE_HOOK_ASSET.as_bytes().to_vec(),",
    "bytes: super::CLAUDE_NOTIFY_HOOK_ASSET.as_bytes().to_vec(),",
    "const NOTIFY_FILE: &str = \"claude-notify.sh\";",
    "const RUNTIME_ID: &str = \"claude\";",
    "const SETTINGS_FILE: &str = \"claude-hooks.json\";",
    "const STATE_FILE: &str = \"claude-state.sh\";",
    "impl DaemonHandler for ClaudeLaunchHook {",
    "impl LaunchContributor for ClaudeLaunchHook {",
    "impl StagedUpdate for StagedClaudeLaunch {",
    "let directory = match super::TrustedDir::open(home, \"Claude config directory\") {",
    "let file = match directory.read_optional(\"settings.json\", \"Claude settings.json\") {",
    "let mut report = super::uninstall::uninstall_claude(dir)?;",
    "let owned: Vec<String> = super::claude_state_hook_commands(&state_path)",
    "pub(crate) const UNINSPECTED_WARNING_PREFIX: &str = \"the Claude settings could not be inspected\";",
    "pub(super) const COEXISTING_HANDLER_ID: &str = \"claude-hook-v1\";",
    "pub(super) const HANDLER_ID: &str = \"claude-launch-hook-v1\";",
    "pub(super) static CLAUDE_LAUNCH_HOOK: ClaudeLaunchHook = ClaudeLaunchHook;",
    "pub(super) struct ClaudeLaunchHook;",
    "return Err(super::config_dir_missing(StatusAgent::Claude, dir));",
    "struct StagedClaudeLaunch {",
    "super::CLAUDE_REPORTED_ACTIONS",
    "super::add_claude_hook_registrations(&mut hooks, state_path, notify_path)?;",
    "super::managed_hook_path(home, StatusAgent::Claude, super::NOTIFY_HOOK_INSTALL_NAME);",
    "super::managed_hook_path(home, StatusAgent::Claude, super::STATE_HOOK_INSTALL_NAME);",
    "super::validate_config_dir(dir.to_path_buf(), \"Claude config directory\")?;",
]),
        Owner::Handlers,
        "compiled Claude launch-hook handler implementation: it owns its provider id, the private hook files it places and the inspection of the Claude settings for an earlier install",
    ),
    (
        "crates/daemon/src/integration/codex_launch.rs",
        Approved::Lines(&[
    "\"the installed Codex hook scripts are still registered in hooks.json\";",
    "\"{}: invalid TOML in Codex config.toml: {}\",",
    ".map(|name| super::managed_hook_path(home, StatusAgent::Codex, name))",
    "Ok(Box::new(StagedCodexLaunch {",
    "Some(&CODEX_LAUNCH_HOOK)",
    "actions: super::CODEX_REPORTED_ACTIONS.to_vec(),",
    "bytes: super::CODEX_HOOK_ASSET.as_bytes().to_vec(),",
    "bytes: super::CODEX_NOTIFY_HOOK_ASSET.as_bytes().to_vec(),",
    "const NOTIFY_FILE: &str = \"codex-notify.sh\";",
    "const RUNTIME_ID: &str = \"codex\";",
    "const STATE_FILE: &str = \"codex-state.sh\";",
    "for managed in super::codex_managed_hooks(state_path, notify_path) {",
    "format!(\"failed to render the Codex hook registration: {detail}\"),",
    "impl DaemonHandler for CodexLaunchHook {",
    "impl LaunchContributor for CodexLaunchHook {",
    "impl StagedUpdate for StagedCodexLaunch {",
    "let config_file = match directory.read_optional(\"config.toml\", \"Codex config.toml\") {",
    "let directory = match super::TrustedDir::open(home, \"Codex config directory\") {",
    "let hooks_file = match directory.read_optional(\"hooks.json\", \"Codex hooks.json\") {",
    "let mut owned = model_request::codex_state_hook_commands(&state_path);",
    "let mut report = super::uninstall::uninstall_codex(dir)?;",
    "let trusted_hash = super::codex_command_hook_trusted_hash(",
    "owned.extend(super::codex_notify_hook_commands(&notify_path));",
    "pub(crate) const HOOKS_DISABLED_WARNING_PREFIX: &str = \"the user's Codex config turns hooks off\";",
    "pub(crate) const UNINSPECTED_WARNING_PREFIX: &str = \"the Codex config could not be inspected\";",
    "pub(super) const COEXISTING_HANDLER_ID: &str = \"codex-hook-v1\";",
    "pub(super) const HANDLER_ID: &str = \"codex-launch-hook-v1\";",
    "pub(super) static CODEX_LAUNCH_HOOK: CodexLaunchHook = CodexLaunchHook;",
    "pub(super) struct CodexLaunchHook;",
    "return Err(super::config_dir_missing(StatusAgent::Codex, dir));",
    "struct StagedCodexLaunch {",
    "super::CODEX_REPORTED_ACTIONS",
    "super::managed_hook_path(home, StatusAgent::Codex, super::NOTIFY_HOOK_INSTALL_NAME);",
    "super::managed_hook_path(home, StatusAgent::Codex, super::STATE_HOOK_INSTALL_NAME);",
    "super::validate_config_dir(dir.to_path_buf(), \"Codex config directory\")?;",
]),
        Owner::Handlers,
        "compiled Codex launch-hook handler implementation: it owns its provider id, the private hook files it places and the inspection of the Codex hooks.json and config.toml for an earlier install",
    ),
    (
        "crates/daemon/src/integration/doctor.rs",
        Approved::Lines(&[
    "(IntegrationFindingCode::CodexHooksFeatureDisabled, install)",
    "(IntegrationFindingCode::CodexTrustDrift, install)",
    "IntegrationFindingCode::ClaudeHooksDisabled,",
    "IntegrationFindingCode::CodexHooksFeatureDisabled,",
    "if warning.starts_with(super::claude_launch::HOOKS_DISABLED_WARNING_PREFIX) {",
    "if warning.starts_with(super::claude_launch::LEGACY_HOOKS_WARNING_PREFIX) {",
    "if warning.starts_with(super::claude_launch::UNINSPECTED_WARNING_PREFIX) {",
    "if warning.starts_with(super::codex_launch::HOOKS_DISABLED_WARNING_PREFIX) {",
    "if warning.starts_with(super::codex_launch::LEGACY_HOOKS_WARNING_PREFIX) {",
    "if warning.starts_with(super::codex_launch::UNINSPECTED_WARNING_PREFIX) {",
    "uninstall(\"Claude\", super::claude_launch::COEXISTING_HANDLER_ID),",
    "uninstall(\"Codex\", super::codex_launch::COEXISTING_HANDLER_ID),",
    "} else if warning.contains(\"Codex hooks feature is not enabled\") {",
]),
        Owner::Handlers,
        "compiled Claude and Codex handler implementations: they own their provider ids, paths and asset code",
    ),
    (
        "crates/daemon/src/integration/launch_warning.rs",
        Approved::Lines(&[
    "\"the user's Claude settings disable all hooks (`disableAllHooks`), so the agent reports nothing: remove the key from the agent's settings.json\",",
    "\"the user's Codex config turns hooks off (`features.hooks = false`), so the agent reports nothing: remove the key from the agent's config.toml\",",
    "(\"hooks.json\", \"Codex\", codex_launch::COEXISTING_HANDLER_ID)",
    "(\"settings\", \"Claude\", claude_launch::COEXISTING_HANDLER_ID)",
    "claude_launch, codex_launch, handler, outdated_warning_from, ConfigHomes, HomeSelection,",
    "claude_launch::HOOKS_DISABLED_WARNING_PREFIX,",
    "claude_launch::LEGACY_HOOKS_WARNING_PREFIX,",
    "claude_launch::UNINSPECTED_WARNING_PREFIX,",
    "codex_launch::HOOKS_DISABLED_WARNING_PREFIX,",
    "codex_launch::LEGACY_HOOKS_WARNING_PREFIX,",
    "codex_launch::UNINSPECTED_WARNING_PREFIX,",
    "if warning.starts_with(claude_launch::HOOKS_DISABLED_WARNING_PREFIX) {",
    "if warning.starts_with(claude_launch::UNINSPECTED_WARNING_PREFIX) {",
    "if warning.starts_with(codex_launch::HOOKS_DISABLED_WARNING_PREFIX) {",
    "if warning.starts_with(codex_launch::LEGACY_HOOKS_WARNING_PREFIX) {",
    "if warning.starts_with(codex_launch::UNINSPECTED_WARNING_PREFIX) {",
]),
        Owner::Handlers,
        "the session warning of a launch-injected integration: it recognizes each launch handler's status warnings",
    ),
    (
        "crates/daemon/src/integration/mod.rs",
        Approved::Digest(245, "e8082e754766f02ca1bc7dfc5f448da24444d8d3c31179f3486a78807d823989"),
        Owner::Handlers,
        "compiled Claude and Codex handler implementations: they own their provider ids, paths and asset code",
    ),
    (
        "crates/daemon/src/integration/model_request.rs",
        Approved::Lines(&[
    "CodexManagedHook {",
    "CodexManagedHook {",
    "hook_command, CodexManagedHook, HookSpec, HOOK_ACTION, HOOK_TIMEOUT_SECS,",
    "label: \"Codex PostModelRequest\".to_owned(),",
    "label: \"Codex PreModelRequest\".to_owned(),",
    "pub(super) fn codex_state_hook_commands(hook_path: &Path) -> Vec<String> {",
    "pub(super) fn managed_hooks(hook_path: &Path) -> [CodexManagedHook; 2] {",
]),
        Owner::Handlers,
        "compiled Claude and Codex handler implementations: they own their provider ids, paths and asset code",
    ),
    (
        "crates/daemon/src/integration/provider_handlers.rs",
        Approved::Lines(&[
    "\"claude-hook-v1\"",
    "\"codex-hook-v1\"",
    "CLAUDE_REPORTED_ACTIONS",
    "CODEX_REPORTED_ACTIONS",
    "Handler::CliRun(&HERMES_HOOK),",
    "Handler::Daemon(&ClaudeHook),",
    "Handler::Daemon(&CodexHook),",
    "Handler::Daemon(&super::claude_launch::CLAUDE_LAUNCH_HOOK),",
    "Handler::Daemon(&super::codex_launch::CODEX_LAUNCH_HOOK),",
    "Ok(Box::new(stage_claude(dir)?))",
    "Ok(Box::new(stage_codex(dir)?))",
    "Some(&CLAUDE_RETIRED)",
    "Some(&CODEX_RETIRED)",
    "Some(&CodexHook)",
    "StagedCodex, StatusAgent, CLAUDE_REPORTED_ACTIONS, CODEX_REPORTED_ACTIONS,",
    "actions: HERMES_REPORTED_ACTIONS,",
    "config_default: \".claude\",",
    "config_default: \".codex\",",
    "config_env: \"CLAUDE_CONFIG_DIR\",",
    "config_env: \"CODEX_HOME\",",
    "const HERMES_REPORTED_ACTIONS: &[HookAction] = &[",
    "const STOP_IDENTITY_NOTE: &str = \"Until then a Claude session whose SessionStart hook was killed before it reported keeps no native reference, so resume refuses it; hooks of integration version 16 or newer recover it at the end of the next turn.\";",
    "display_name: \"Claude Code\",",
    "display_name: \"Codex\",",
    "id: \"hermes-hook-v1\",",
    "impl DaemonHandler for ClaudeHook {",
    "impl DaemonHandler for CodexHook {",
    "impl LaunchContributor for CodexHook {",
    "impl StagedUpdate for StagedClaude {",
    "impl StagedUpdate for StagedCodex {",
    "let mut report = super::uninstall::uninstall_claude(dir)?;",
    "let mut report = super::uninstall::uninstall_codex(dir)?;",
    "reported_agent_status(StatusAgent::Claude, home)",
    "reported_agent_status(StatusAgent::Codex, home)",
    "reported_agent_status, stage_claude, stage_codex, AssetManifest, InstallPaths, StagedClaude,",
    "runtime_id: \"claude\",",
    "runtime_id: \"codex\",",
    "static CLAUDE_RETIRED: RetiredBuiltin = RetiredBuiltin {",
    "static CODEX_RETIRED: RetiredBuiltin = RetiredBuiltin {",
    "static HERMES_HOOK: CliRunHandler = CliRunHandler {",
    "struct ClaudeHook;",
    "struct CodexHook;",
]),
        Owner::Handlers,
        "compiled Claude and Codex handler implementations: they own their provider ids, paths and asset code; CODEX_RETIRED and CLAUDE_RETIRED are the frozen descriptor data of the retired 0.34 built-in Codex and Claude, which bind each alias to its handler by name for inspecting and removing existing hooks only, never for an install",
    ),
    (
        "crates/daemon/src/integration/uninstall.rs",
        Approved::Lines(&[
    "\"invalid TOML in Codex config.toml: {}\",",
    "(NOTIFY_HOOK_INSTALL_NAME, \"Claude notification hook\"),",
    "(NOTIFY_HOOK_INSTALL_NAME, \"Codex notification hook\"),",
    "(STATE_HOOK_INSTALL_NAME, \"Claude state hook\"),",
    "(STATE_HOOK_INSTALL_NAME, \"Codex state hook\"),",
    ".map(|file| (\"settings.json\", \"Claude settings.json\", file))",
    "RuntimeRef::claude(),",
    "RuntimeRef::codex(),",
    "apply_trust_moves, claude_notify_hook_commands, claude_state_hook_commands,",
    "claude_dir,",
    "claude_dir: &Path,",
    "codex_dir,",
    "codex_dir: &Path,",
    "codex_managed_hooks, codex_notify_hook_commands, config_dir_is_symlink, config_path_kind,",
    "const CLAUDE_OWNERSHIP_MARKER: &str = \"# POHUNEK_INTEGRATION_ID=claude\";",
    "const CODEX_OWNERSHIP_MARKER: &str = \"# POHUNEK_INTEGRATION_ID=codex\";",
    "fn strip_codex_trust(",
    "fn unchanged_codex_inputs<'a>(",
    "if !config_dir_present(claude_dir, \"Claude config directory\")? {",
    "if !config_dir_present(codex_dir, \"Codex config directory\")? {",
    "label: \"Claude settings.json\",",
    "label: \"Codex config.toml\",",
    "label: \"Codex hooks.json\",",
    "let config_file = root.read_optional(\"config.toml\", \"Codex config.toml\")?;",
    "let config_path = codex_dir.join(\"config.toml\");",
    "let hook_path = claude_dir.join(\"hooks\").join(STATE_HOOK_INSTALL_NAME);",
    "let hook_path = codex_dir.join(STATE_HOOK_INSTALL_NAME);",
    "let hooks = root.open_child(\"hooks\", \"Claude hooks directory\")?;",
    "let hooks_file = root.read_optional(\"hooks.json\", \"Codex hooks.json\")?;",
    "let hooks_path = codex_dir.join(\"hooks.json\");",
    "let managed_hooks = codex_managed_hooks(&hook_path, &notify_path);",
    "let mut owned = claude_state_hook_commands(&hook_path);",
    "let mut owned = super::model_request::codex_state_hook_commands(&hook_path);",
    "let notify_path = claude_dir.join(\"hooks\").join(NOTIFY_HOOK_INSTALL_NAME);",
    "let notify_path = codex_dir.join(NOTIFY_HOOK_INSTALL_NAME);",
    "let root = TrustedDir::open(claude_dir, \"Claude config directory\")?;",
    "let root = TrustedDir::open(codex_dir, \"Codex config directory\")?;",
    "let settings = root.read_optional(\"settings.json\", \"Claude settings.json\")?;",
    "let settings_path = claude_dir.join(\"settings.json\");",
    "let unchanged = unchanged_codex_inputs(",
    "managed_hooks: &[CodexManagedHook],",
    "marker: CLAUDE_OWNERSHIP_MARKER,",
    "marker: CODEX_OWNERSHIP_MARKER,",
    "owned.extend(claude_notify_hook_commands(&notify_path));",
    "owned.extend(codex_notify_hook_commands(&notify_path));",
    "pub fn uninstall_claude(claude_dir: &Path) -> Result<IntegrationUninstallReport, ProtocolError> {",
    "pub fn uninstall_codex(codex_dir: &Path) -> Result<IntegrationUninstallReport, ProtocolError> {",
    "pub(super) fn uninstall_claude_gated(",
    "pub(super) fn uninstall_codex_gated(",
    "return Ok(empty_report(RuntimeRef::claude()));",
    "return Ok(empty_report(RuntimeRef::codex()));",
    "strip_codex_trust(",
    "unchanged.push((\"config.toml\", \"Codex config.toml\", file));",
    "unchanged.push((\"hooks.json\", \"Codex hooks.json\", file));",
    "uninstall_claude_gated(claude_dir, &mut |_index, _name| Ok(()))",
    "uninstall_codex_gated(codex_dir, &mut |_index, _name| Ok(()))",
    "validate_config_dir, CodexManagedHook, ConfigPath, LoadedFile, OwnedTrustHashes, TrustedDir,",
]),
        Owner::Handlers,
        "compiled Claude and Codex handler implementations: they own their provider ids, paths and asset code",
    ),
    (
        "crates/daemon/src/sandbox_host/login.rs",
        Approved::Lines(&[
            "\"a Claude subscription login allows no extra paths\",",
            "\"a Claude subscription login always uses https://api.anthropic.com\",",
            "\"a Claude subscription login chooses no auth mode\",",
            "\"a Claude subscription login holds no secret\",",
            "\"a Claude subscription login only speaks the anthropic protocol\",",
            "\"an API key or Claude subscription login requires https\",",
            "\"remove --origin and use --claude-subscription\",",
            "\"remove and re-add it with `pohunek sandbox login add {name} --claude-subscription`\"",
            "\"the Claude subscription login `{name}` has not accepted terms version \\",
            "(Source::ClaudeSubscription, _) => CLAUDE_SUBSCRIPTION_PATHS,",
            "(Source::ClaudeSubscription, _) | (_, Protocol::Responses | Protocol::Chat) => {",
            ".map(|(version, _)| format!(\"{CLAUDE_ACKNOWLEDGEMENT_PREFIX}{version}\")),",
            ".ok_or_else(|| refusal(\"the Claude handover cannot find `claude` on this computer\"))?;",
            ".ok_or_else(|| refusal(\"the Claude handover cannot find the owner's home\"))?;",
            "CLAUDE_TERMS_TEXT.to_owned(),",
            "CLAUDE_TERMS_VERSION.to_owned(),",
            "Ok(ClaudeHandover {",
            "SandboxLoginSource::ClaudeSubscription => Ok(Source::ClaudeSubscription),",
            "Source::ClaudeSubscription => \"claude-subscription\",",
            "Source::ClaudeSubscription => (CLAUDE_ORIGIN.to_owned(), String::new()),",
            "Source::ClaudeSubscription => CLAUDE_ORIGIN,",
            "Source::ClaudeSubscription => SandboxLoginProtocol::Anthropic,",
            "Source::ClaudeSubscription => SandboxLoginSource::ClaudeSubscription,",
            "Source::ClaudeSubscription => Some(claude_handover()?),",
            "const CLAUDE_ACKNOWLEDGEMENT_PREFIX: &str = \"claude-terms-v\";",
            "const CLAUDE_ORIGIN: &str = \"https://api.anthropic.com\";",
            "const CLAUDE_SUBSCRIPTION_PATHS: &[(&str, &str)] = &[",
            "crate::sandbox_host::unavailable(what, \"run `claude` on this computer and sign in\")",
            "fn claude_handover() -> Result<ClaudeHandover, ProtocolError> {",
            "fn validate_claude_request(",
            "if file.source == Source::ClaudeSubscription",
            "if source != Source::ClaudeSubscription {",
            "if source == Source::ClaudeSubscription && !params.accept_claude_terms_risk {",
            "if source == Source::ClaudeSubscription {",
            "let config_dir = env::var_os(\"CLAUDE_CONFIG_DIR\")",
            "let expected_acknowledgement = format!(\"{CLAUDE_ACKNOWLEDGEMENT_PREFIX}{CLAUDE_TERMS_VERSION}\");",
            "let program = find_program(\"claude\", &path)",
            "let terms = (source == Source::ClaudeSubscription).then(|| {",
            "pub(crate) const CLAUDE_TERMS_TEXT: &str = \"Using a personal Claude subscription inside an \\",
            "pub(crate) const CLAUDE_TERMS_VERSION: &str = \"1\";",
            "terms state that developers \\\"may not collect, store, or intermediate Claude.ai credentials \\",
            "use pohunek_sandbox::{ClaudeHandover, LoginUse};",
            "validate_claude_request(params, source)?;",
            "{CLAUDE_TERMS_VERSION}\"",
        ]),
        Owner::Data,
        "Claude subscription login terms, source spelling and host handover environment; no agent dispatch",
    ),
    (
        "crates/daemon/src/sandbox_host/tools.rs",
        Approved::Lines(&[
    "\".claude\",",
    "\".claude.json\",",
    "\".codex\",",
    "\".hermes\",",
    "const COPIED_LOGIN_FILE: &str = \".claude.json\";",
    "let agents = [\"CLAUDE_CONFIG_DIR\", \"CODEX_HOME\", \"PI_CODING_AGENT_DIR\"]",
]),
        Owner::Data,
        "agent homes a sandbox never reads, wherever the environment puts them",
    ),
    (
        "crates/daemon/src/session/reconcile/upgrade_preflight.rs",
        Approved::Lines(&[
    "RuntimeId::CLAUDE,",
    "RuntimeId::CODEX,",
    "include_str!(\"../../../../../compat/claude/builtin-v0.34/detect.toml\"),",
    "include_str!(\"../../../../../compat/claude/builtin-v0.34/runtime.toml\"),",
    "include_str!(\"../../../../../compat/codex/builtin-v0.34/detect.toml\"),",
    "include_str!(\"../../../../../compat/codex/builtin-v0.34/runtime.toml\"),",
]),
        Owner::Data,
        "#1065 upgrade-source rule: frozen v0.34.2 built-in descriptors; a reported reference adopted from a schema-5 (v0.34.x) store is already_not_resumable only when the adopting package declares the same native reference check; never used to launch",
    ),
    (
        "crates/daemon-store/src/lib.rs",
        Approved::Lines(&[
            r#"pub const LEGACY_BASE_RUNTIME_IDS: [&str; 4] = ["shell", "codex", "claude", "hermes"];"#,
        ]),
        Owner::Data,
        "LEGACY_BASE_RUNTIME_IDS: the frozen v0.33 built-in runtime ids whose stored lines name their own base; a daemon test pins the set into RESERVED_RUNTIME_IDS",
    ),
    (
        "crates/daemon-store/src/legacy_binding.rs",
        Approved::Lines(&[
    "id: \"claude\",",
    "id: \"codex\",",
    "id: \"hermes\",",
]),
        Owner::Data,
        "launch specs v0.33 compiled in, frozen for the store migration of v0.33 records",
    ),
    (
        "crates/daemon/src/session/sandbox/repository.rs",
        Approved::Lines(&[
    "\".claude\",",
    "\".codex\",",
    "\"claude.local.md\",",
    "\"claude.md\",",
]),
        Owner::Data,
        "files tools run or obey by themselves, which `sandbox take` asks about",
    ),
];

/// Trimmed text of every line of `file` that names a built-in agent outside
/// comments and test code, sorted. A line counts once however often it names
/// an agent.
fn finding_lines(file: &SourceFile) -> Occurrences {
    let code = &file.views().code;
    let lowered = code.to_ascii_lowercase();
    let lines: BTreeSet<usize> = AGENT_NAMES
        .iter()
        .flat_map(|name| lowered.match_indices(name).map(|(offset, _)| offset))
        .filter(|&offset| !file.in_test_code(offset))
        .map(|offset| file.line_of(offset))
        .collect();
    let mut texts: Vec<String> = lines
        .into_iter()
        .filter_map(|line| code.lines().nth(line - 1))
        .map(|text| text.trim().to_owned())
        .collect();
    texts.sort();
    texts
}

fn digest_of(lines: &[String]) -> String {
    let mut hasher = Sha256::new();
    for line in lines {
        hasher.update(line.as_bytes());
        hasher.update(b"\n");
    }
    hasher
        .finalize()
        .iter()
        .fold(String::new(), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

/// Occurrences per scanned file for `files` (workspace-relative path to text).
fn scan_files(files: &BTreeMap<String, String>) -> BTreeMap<String, Occurrences> {
    classify(files)
        .values()
        .filter(|file| is_scanned(file.path()))
        .map(|file| (file.path().to_owned(), finding_lines(file)))
        .filter(|(_, lines)| !lines.is_empty())
        .collect()
}

fn scan_tree(root: &Path) -> BTreeMap<String, Occurrences> {
    let files = read_sources(root).unwrap_or_else(|e| panic!("read workspace sources: {e}"));
    scan_files(&files)
}

/// Lines in `found` that `approved` lacks and the reverse (multiset difference).
fn line_difference(found: &[String], approved: &[&str]) -> (Vec<String>, Vec<String>) {
    let mut remaining: Vec<&str> = approved.to_vec();
    let mut added = Vec::new();
    for line in found {
        match remaining.iter().position(|text| *text == line) {
            Some(at) => {
                remaining.swap_remove(at);
            }
            None => added.push(line.clone()),
        }
    }
    (added, remaining.into_iter().map(str::to_owned).collect())
}

/// Compares `found` with `allow`: unlisted files, new or changed lines, removed
/// lines and entries of files that no longer name an agent.
fn mismatches(found: &BTreeMap<String, Occurrences>, allow: &[Entry]) -> Vec<String> {
    let mut problems = Vec::new();
    for (path, lines) in found {
        let Some(&(_, approved, owner, _)) = allow.iter().find(|entry| entry.0 == path) else {
            problems.push(format!(
                "{path}: names a built-in agent on {lines:?}; resolve agents through the runtime \
                 registry"
            ));
            continue;
        };
        match approved {
            Approved::Lines(approved) => {
                let (added, removed) = line_difference(lines, approved);
                if !added.is_empty() {
                    problems.push(format!(
                        "{path}: new or changed lines naming a built-in agent (allowed for {}): \
                         {added:?}",
                        owner.issue()
                    ));
                }
                if !removed.is_empty() {
                    problems.push(format!(
                        "{path}: approved lines are gone or changed; update the allow-list entry: \
                         {removed:?}"
                    ));
                }
            }
            Approved::Digest(count, digest) => {
                if lines.len() != count || digest_of(lines) != digest {
                    problems.push(format!(
                        "{path}: the lines naming a built-in agent differ from the approved \
                         digest for {} ({} lines now, {count} approved); inspect the diff and run \
                         `regenerate_allow_list`",
                        owner.issue(),
                        lines.len()
                    ));
                }
            }
        }
    }
    for (path, ..) in allow {
        if !found.contains_key(*path) {
            problems.push(format!(
                "{path}: no longer names a built-in agent; remove its entry"
            ));
        }
    }
    problems
}

#[test]
fn production_code_names_no_builtin_agent_outside_the_allow_list() {
    let found = scan_tree(&pohunek_test_support::workspace_root());
    let problems = mismatches(&found, ALLOW_LIST);
    assert!(problems.is_empty(), "{problems:#?}");
}

#[test]
fn allow_list_entries_are_unique_existing_files_with_a_reason() {
    let root = pohunek_test_support::workspace_root();
    let mut seen = BTreeSet::new();
    for (path, approved, _, reason) in ALLOW_LIST {
        assert!(is_scanned(path), "{path} is not scanned");
        assert!(root.join(path).is_file(), "{path} does not exist");
        assert!(seen.insert(*path), "{path} is listed twice");
        assert!(!reason.trim().is_empty(), "{path} has no reason");
        match approved {
            Approved::Lines(lines) => {
                assert!(!lines.is_empty(), "{path} approves no lines");
                assert!(
                    lines.len() <= DIGEST_THRESHOLD,
                    "{path} should pin a digest"
                );
            }
            Approved::Digest(count, digest) => {
                assert!(*count > DIGEST_THRESHOLD, "{path} should list its lines");
                assert_eq!(digest.len(), 64, "{path} digest is not a SHA-256 hex");
            }
        }
    }
}

/// Prints the allow-list entries of the current tree (owner and reason are
/// kept from the existing entries, `data` and `TODO` for new files).
#[test]
#[ignore = "prints the allow-list for the current tree"]
fn regenerate_allow_list() {
    let found = scan_tree(&pohunek_test_support::workspace_root());
    for (path, lines) in &found {
        let known = ALLOW_LIST.iter().find(|entry| entry.0 == path);
        let owner = known.map_or("Data", |entry| match entry.2 {
            Owner::Handlers => "Handlers",
            Owner::Doctor => "Doctor",
            Owner::Data => "Data",
        });
        let reason = known.map_or("TODO", |entry| entry.3);
        let approved = if lines.len() > DIGEST_THRESHOLD {
            format!("Approved::Digest({}, {:?})", lines.len(), digest_of(lines))
        } else {
            format!("Approved::Lines(&{lines:#?})")
        };
        println!("    (\n        {path:?},\n        {approved},\n        Owner::{owner},\n        {reason:?},\n    ),");
    }
}

fn scan_one(path: &str, text: &str) -> Occurrences {
    let files = BTreeMap::from([(path.to_owned(), text.to_owned())]);
    scan_files(&files).remove(path).unwrap_or_default()
}

const PATH: &str = "crates/daemon/src/x.rs";

#[test]
fn flags_literals_and_identifiers_in_any_letter_case() {
    let text = "fn f() {\n    let a = \"codex\";\n    let b = AgentKind::Claude;\n    let c = run_hermes_probe();\n    let d = \"HERMES\";\n}\n";
    assert_eq!(
        scan_one(PATH, text),
        [
            "let a = \"codex\";",
            "let b = AgentKind::Claude;",
            "let c = run_hermes_probe();",
            "let d = \"HERMES\";",
        ]
    );
}

#[test]
fn counts_a_line_once_however_often_it_names_an_agent() {
    let text = "const T: [&str; 3] = [\"codex\", \"claude\", \"hermes\"];\n";
    assert_eq!(scan_one(PATH, text).len(), 1);
}

#[test]
fn ignores_comments_and_test_code() {
    let text = "// codex\n/// claude\n/* hermes */\nfn f() {}\n\n#[cfg(test)]\nmod tests {\n    fn t() {\n        let a = \"codex\";\n    }\n}\n";
    assert!(scan_one(PATH, text).is_empty());
    assert!(scan_one("crates/daemon/src/session/tests.rs", "let a = \"codex\";\n").is_empty());
}

#[test]
fn ignores_files_outside_the_scanned_sources() {
    assert!(scan_one("crates/cli/src/x.rs", "let a = \"codex\";\n").is_empty());
    assert!(scan_one("crates/daemon/tests/x.rs", "let a = \"codex\";\n").is_empty());
    assert!(scan_one("crates/daemon-store/tests/x.rs", "let a = \"codex\";\n").is_empty());
}

#[test]
fn scans_the_extracted_store_and_native_session_crates() {
    // The store and native-session crates hold daemon-side production code, so a
    // special case there must fail the scan instead of leaving it silently.
    assert_eq!(
        scan_one("crates/daemon-store/src/x.rs", "let a = \"codex\";\n"),
        ["let a = \"codex\";"]
    );
    assert_eq!(
        scan_one("crates/native-session/src/x.rs", "let a = \"claude\";\n"),
        ["let a = \"claude\";"]
    );
}

fn found(path: &str, text: &str) -> BTreeMap<String, Occurrences> {
    BTreeMap::from([(path.to_owned(), scan_one(path, text))])
}

const ENTRY_OK: &[Entry] = &[(
    PATH,
    Approved::Lines(&["\"codex\" => data(),"]),
    Owner::Data,
    "data",
)];

#[test]
fn an_exact_allow_list_has_no_mismatch() {
    let scan = found(PATH, "fn f() {\n    \"codex\" => data(),\n}\n");
    assert!(mismatches(&scan, ENTRY_OK).is_empty());
}

#[test]
fn a_replaced_occurrence_in_an_allow_listed_file_fails() {
    // One approved line is removed and a different one added: the count is
    // unchanged, the content is not.
    let scan = found(PATH, "fn f() {\n    \"claude\" => spawn(),\n}\n");
    let problems = mismatches(&scan, ENTRY_OK);
    assert_eq!(problems.len(), 2, "{problems:#?}");
    assert!(problems
        .iter()
        .any(|p| p.contains("new or changed") && p.contains("spawn")));
    assert!(problems.iter().any(|p| p.contains("gone or changed")));
}

#[test]
fn new_dispatch_on_a_line_that_already_names_an_agent_fails() {
    let scan = found(
        PATH,
        "fn f() {\n    \"codex\" => data(), \"hermes\" => run(),\n}\n",
    );
    assert_eq!(mismatches(&scan, ENTRY_OK).len(), 2);
}

#[test]
fn an_unlisted_file_and_a_stale_entry_fail() {
    let scan = found("crates/daemon/src/y.rs", "let a = \"codex\";\n");
    let problems = mismatches(&scan, ENTRY_OK);
    assert_eq!(problems.len(), 2, "{problems:#?}");
    assert!(problems
        .iter()
        .any(|p| p.contains("y.rs") && p.contains("runtime registry")));
    assert!(problems.iter().any(|p| p.contains("remove its entry")));
}

#[test]
fn a_removed_occurrence_fails_until_the_entry_is_updated() {
    let two: &[Entry] = &[(
        PATH,
        Approved::Lines(&["\"claude\" => data(),", "\"codex\" => data(),"]),
        Owner::Data,
        "data",
    )];
    let scan = found(PATH, "fn f() {\n    \"codex\" => data(),\n}\n");
    let problems = mismatches(&scan, two);
    assert_eq!(problems.len(), 1, "{problems:#?}");
    assert!(problems[0].contains("gone or changed"));
}

#[test]
fn duplicate_lines_are_counted() {
    let scan = found(PATH, "\"codex\" => data(),\n\"codex\" => data(),\n");
    assert_eq!(mismatches(&scan, ENTRY_OK).len(), 1);
}

#[test]
fn a_digest_entry_detects_a_replaced_or_changed_line() {
    let text = "let a = \"codex\";\nlet b = \"claude\";\n";
    let scan = found(PATH, text);
    let lines = &scan[PATH];
    let digest = Box::leak(digest_of(lines).into_boxed_str());
    let entry = |count| -> Vec<Entry> {
        vec![(
            PATH,
            Approved::Digest(count, digest),
            Owner::Handlers,
            "wholesale",
        )]
    };
    assert!(mismatches(&scan, &entry(2)).is_empty());
    let replaced = found(PATH, "let a = \"codex\";\nlet b = \"hermes\";\n");
    assert_eq!(mismatches(&replaced, &entry(2)).len(), 1);
    let extended = found(PATH, "let a = \"codex\";\nlet b = \"claude\"; run();\n");
    assert_eq!(mismatches(&extended, &entry(2)).len(), 1);
}
