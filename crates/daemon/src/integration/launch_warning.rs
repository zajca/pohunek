//! The session warning a launch carries about its agent's hook integration.

use protocol::RuntimeRef;

use super::{
    claude_launch, codex_launch, handler, outdated_warning_from, ConfigHomes, HomeSelection,
};

/// The launch warning of `agent`'s runtime: the outdated-asset warning of a
/// v1 handler, or the legacy-registration warning of a launch handler.
///
/// A launch handler must not inject while an earlier delivery's hooks are
/// still registered, because the agent would then fire every event twice, so
/// its warning names the uninstall that switches the runtime to launch
/// injection instead of an install.
///
/// The branch follows the handler of the definition the launch's home
/// resolves through (a profile's pinned package, else the runtime's selected
/// one), the same one status inspects with. The inspection reads a few small
/// files off the async runtime and is best effort: a home that cannot be
/// resolved yields no warning and never fails the launch.
#[must_use]
pub fn session_hook_warning(
    homes: &ConfigHomes,
    agent: &RuntimeRef,
    profile: Option<String>,
) -> Option<protocol::SessionWarning> {
    let label = agent.as_wire().to_owned();
    let selection = HomeSelection::from_params(profile.clone(), false).ok()?;
    let targets = homes.existing_targets(Some(agent), &selection).ok()?;
    let target = targets.first()?;
    let status = handler::inspect_target(target);
    if !target.resolved.handler.injects_hooks_at_launch() {
        return outdated_warning_from(&status, &label, profile);
    }
    let warning = status.warnings.iter().find(|warning| {
        LAUNCH_WARNING_PREFIXES
            .iter()
            .any(|prefix| warning.starts_with(prefix))
    })?;
    let hook = |message: String| {
        Some(protocol::SessionWarning {
            kind: protocol::SessionWarningKind::Hook,
            message,
            detail: None,
        })
    };
    if warning.starts_with(claude_launch::UNINSPECTED_WARNING_PREFIX) {
        return hook(format!(
            "{warning}: repair the agent's settings.json by hand (owner, mode, type, contents)"
        ));
    }
    if warning.starts_with(codex_launch::UNINSPECTED_WARNING_PREFIX) {
        return hook(format!(
            "{warning}: repair the agent's hooks.json and config.toml by hand (owner, mode, type, contents)"
        ));
    }
    if warning.starts_with(claude_launch::HOOKS_DISABLED_WARNING_PREFIX) {
        return hook(String::from(
            "the user's Claude settings disable all hooks (`disableAllHooks`), so the agent reports nothing: remove the key from the agent's settings.json",
        ));
    }
    if warning.starts_with(codex_launch::HOOKS_DISABLED_WARNING_PREFIX) {
        return hook(String::from(
            "the user's Codex config turns hooks off (`features.hooks = false`), so the agent reports nothing: remove the key from the agent's config.toml",
        ));
    }
    let scope = profile.map_or_else(String::new, |name| format!(" --profile {name}"));
    let (registration, product, installing_handler) =
        if warning.starts_with(codex_launch::LEGACY_HOOKS_WARNING_PREFIX) {
            ("hooks.json", "Codex", codex_launch::COEXISTING_HANDLER_ID)
        } else {
            ("settings", "Claude", claude_launch::COEXISTING_HANDLER_ID)
        };
    hook(format!(
        "the installed {label} hook scripts are still registered in the agent's {registration}, so the launch does not inject hooks and the installed ones are used instead: run `pohunek integration uninstall --agent {label}{scope}` on the daemon host to switch to launch injection, once no session or host profile still uses a {product} package version that installs its hooks (`{installing_handler}`), whose sessions report only through them"
    ))
}

/// The starts of the status warnings a launch handler's session warning
/// reports.
const LAUNCH_WARNING_PREFIXES: [&str; 6] = [
    claude_launch::LEGACY_HOOKS_WARNING_PREFIX,
    claude_launch::HOOKS_DISABLED_WARNING_PREFIX,
    claude_launch::UNINSPECTED_WARNING_PREFIX,
    codex_launch::LEGACY_HOOKS_WARNING_PREFIX,
    codex_launch::HOOKS_DISABLED_WARNING_PREFIX,
    codex_launch::UNINSPECTED_WARNING_PREFIX,
];
