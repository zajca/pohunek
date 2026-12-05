//! Core-owned hook schemas.
//!
//! A hook schema is a finite, compiled-in description of what a runtime's
//! lifecycle hooks may report to the PTY-owning worker and what the daemon
//! accepts when it re-imports that state. A runtime descriptor names a schema
//! by id and never carries its contents; the registry below is the closed set
//! of ids. The schema only selects which core validators apply and with which
//! finite enumeration: the ancestry matcher, the launch-process rule, the
//! subagent sequence rule, and the optional subagent fields are declared by the
//! schema through the types below. The worker applies all of them when a hook
//! reports; the daemon re-applies the ancestry matcher and the subagent fields
//! when it imports worker state, and leaves the launch-process rule and the
//! subagent sequence rule to the worker. Expiry and self-target checks stay in
//! the worker and the daemon and are never relaxed by a schema.

// Rust guideline compliant 2026-10-12

use std::fmt::{Display, Formatter};

/// Hook operation a schema may admit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HookAction {
    /// Reports the active provider identity and its native reference.
    IdentityReport,
    /// Releases the active provider identity.
    IdentityRelease,
    /// Records the start of a provider-managed subagent.
    SubagentStart,
    /// Records the end of a provider-managed subagent.
    SubagentStop,
    /// Reports the provider's own list of live background tasks at the end of
    /// a main-agent turn, which settles subagents whose stop was missed.
    SubagentSnapshot,
    /// Reports that the provider accepted a submitted prompt, as delivery
    /// evidence only; it never reports activity.
    PromptAccepted,
    /// Forwards a provider notification.
    Notification,
}

impl HookAction {
    /// Stable lowercase name used in logs and diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::IdentityReport => "identity_report",
            Self::IdentityRelease => "identity_release",
            Self::SubagentStart => "subagent_start",
            Self::SubagentStop => "subagent_stop",
            Self::SubagentSnapshot => "subagent_snapshot",
            Self::PromptAccepted => "prompt_accepted",
            Self::Notification => "notification_create",
        }
    }
}

impl Display for HookAction {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Shape of a provider-native session reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReferenceKind {
    /// An opaque session identifier.
    Id,
    /// A transcript or session file path.
    Path,
}

impl ReferenceKind {
    /// Wire spelling of the kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Id => "id",
            Self::Path => "path",
        }
    }

    /// Parses the wire spelling of a kind.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "id" => Some(Self::Id),
            "path" => Some(Self::Path),
            _ => None,
        }
    }
}

/// How a reporting process must relate to the managed PTY tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AncestryMatcher {
    /// The reported process is the PTY's root process or one of its
    /// descendants.
    ManagedPtyDescendant,
}

/// Where a reported process sits relative to the managed PTY tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PtyRelation {
    /// The process is the PTY's root process or one of its descendants.
    InTree,
    /// The process is not part of the PTY's tree.
    Outside,
}

impl PtyRelation {
    /// The relation of a process that is, or is not, in the PTY's tree.
    #[must_use]
    pub const fn from_in_tree(in_tree: bool) -> Self {
        if in_tree {
            Self::InTree
        } else {
            Self::Outside
        }
    }
}

impl AncestryMatcher {
    /// The matcher every claim is held to when no schema names one, such as a
    /// launch identity reported by a session without a hook schema.
    pub const CORE: Self = Self::ManagedPtyDescendant;

    /// Whether a process in `relation` to the PTY satisfies the matcher.
    #[must_use]
    pub const fn admits(self, relation: PtyRelation) -> bool {
        match self {
            Self::ManagedPtyDescendant => matches!(relation, PtyRelation::InTree),
        }
    }
}

/// Which process may establish a session's launch identity.
///
/// The worker accepts a hook-reported native reference as the session's
/// recovery reference only from the process this rule designates. The worker
/// alone applies the rule; the daemon holds an imported launch identity to
/// [`AncestryMatcher::CORE`]. Every rule fails closed: when the evidence it
/// needs is unavailable, no claim is accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchProcess {
    /// The earliest-started process at or below the PTY root whose executable
    /// file name contains the provider name or whose resolved executable is a
    /// release image `<provider>/versions/<release>` of the provider's native
    /// installer, or the provider's hook-helper child of it.
    ///
    /// An interpreter or an interpreter's script argument never qualifies, so
    /// this rule fits a runtime whose running process image is named for the
    /// provider (a native binary or a launcher named for it).
    NamedForProvider,
    /// Only the PTY root, and only while it still runs the entrypoint image the
    /// worker froze when it started the runtime.
    ///
    /// At start the worker records the launched executable and, when that file
    /// is a script with an absolute single-path shebang, the interpreter it
    /// names. A claim is accepted only from the root process whose command
    /// line is exactly the frozen argv, whose executable is the frozen image,
    /// and whose frozen files are unchanged, and only when the root files it
    /// in process: the kernel peer of the report must be the root itself. A
    /// report naming the root from any other process, a descendant included,
    /// is refused, and every later native reference of the root is verified
    /// again before it is kept. This fits a runtime launched through an
    /// interpreted entrypoint that reports from its own process, whose process
    /// image is the interpreter rather than a file named for the provider.
    FrozenRootEntrypoint,
    /// Only the PTY root, and only while the root still has the generation the
    /// worker started: its process id and kernel start identity.
    ///
    /// A report qualifies only when the kernel peer of the report is the root
    /// itself, so a descendant can never speak for the root even when it names
    /// it. The rule pins no image and no command line, so a root that replaces
    /// its own program in place (`exec`) keeps the generation and stays the
    /// launch process. This fits a runtime whose process image cannot be
    /// pinned, such as an interpreted agent that rewrites its own command line,
    /// and that reports from the root process itself.
    RootInProcess,
}

impl LaunchProcess {
    /// The rule the worker freezes for a session without a hook schema.
    ///
    /// It is never reached: [`admit_hook`] admits no report of a session
    /// without a schema.
    pub const CORE: Self = Self::NamedForProvider;
}

/// Ordering a schema requires between the claims of one subagent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubagentSequence {
    /// Claims of one subagent are ordered by their sequence.
    ///
    /// A start opens a run. A start for a subagent that is still running
    /// changes nothing. A start whose sequence is greater than the recorded
    /// claim reopens a terminal subagent, because a provider may resume a
    /// finished subagent under the same id. A stop ends a running subagent
    /// when its sequence is greater than the recorded claim. A stop with no
    /// recorded claim is admitted only for a provider whose stop does not
    /// require a start ([`HookSchema::stop_requires_start`]); such a stop
    /// records a subagent that is already terminal. A stop ordered after the
    /// recorded claim of a terminal subagent of a provider that reports every
    /// completed turn ([`HookSchema::stop_is_turn`]) records one more completed
    /// turn; for any other provider it only raises the recorded sequence.
    StopAfterStart,
}

impl SubagentSequence {
    /// Whether a start claim carrying `reported` is ordered after the claim
    /// recorded for the same subagent, if any.
    ///
    /// The recorded claim is the last start or stop the worker kept for the
    /// subagent; with none recorded every start is ordered.
    #[must_use]
    pub const fn admits_start(self, recorded: Option<u64>, reported: u64) -> bool {
        match self {
            Self::StopAfterStart => match recorded {
                Some(recorded) => reported > recorded,
                None => true,
            },
        }
    }

    /// Whether a stop claim carrying `reported` is ordered after the claim
    /// recorded for the same subagent, if any.
    ///
    /// This is the ordering half of the rule only. With no recorded claim the
    /// stop is ordered, and the schema's [`HookSchema::stop_requires_start`]
    /// decides whether its provider may record it at all.
    #[must_use]
    pub const fn admits_stop(self, recorded: Option<u64>, reported: u64) -> bool {
        match self {
            Self::StopAfterStart => match recorded {
                Some(recorded) => reported > recorded,
                None => true,
            },
        }
    }
}

/// Optional field of a subagent claim that a schema may admit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubagentField {
    /// The identifier of the subagent's parent.
    ParentId,
    /// The provider-defined subagent type.
    AgentType,
    /// The terminal outcome carried by a stop claim.
    Outcome,
}

/// Why a schema refuses a hook operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookDenial {
    /// The session has no schema, or the schema does not admit the action.
    ActionNotAllowed,
    /// The provider is outside the schema's provider set for the action.
    ProviderNotAllowed,
}

/// Checks one hook operation against a session's schema.
///
/// This is the single admission rule the worker applies to its socket and the
/// daemon applies to the public socket, so a refusal on one path cannot be
/// bypassed through the other. A session without a schema admits nothing.
///
/// # Errors
///
/// Returns [`HookDenial::ActionNotAllowed`] when `schema` is absent or does
/// not admit `action`, and [`HookDenial::ProviderNotAllowed`] when `provider`
/// may not report that action for a session launched as `launch_runtime`.
pub fn admit_hook(
    schema: Option<&'static HookSchema>,
    action: HookAction,
    provider: &str,
    launch_runtime: Option<&str>,
) -> Result<&'static HookSchema, HookDenial> {
    let schema = schema
        .filter(|schema| schema.allows(action))
        .ok_or(HookDenial::ActionNotAllowed)?;
    let admitted = match action {
        HookAction::SubagentStart | HookAction::SubagentStop | HookAction::SubagentSnapshot => {
            schema.admits_subagent_provider(provider)
        }
        HookAction::PromptAccepted => schema.admits_prompt_provider(provider, launch_runtime),
        HookAction::IdentityReport | HookAction::IdentityRelease | HookAction::Notification => {
            schema.admits_identity_provider(provider, launch_runtime)
        }
    };
    if admitted {
        Ok(schema)
    } else {
        Err(HookDenial::ProviderNotAllowed)
    }
}

/// One compiled hook schema.
#[derive(Debug, PartialEq, Eq)]
pub struct HookSchema {
    /// Registry id a runtime descriptor names.
    pub id: &'static str,
    /// Integration handler ids that drive this schema.
    pub handlers: &'static [&'static str],
    /// Provider ids other than the session's own runtime that may report
    /// identity and notifications while hosted in the foreground.
    pub identity_providers: &'static [&'static str],
    /// Provider ids allowed to report subagent lifecycle.
    pub subagent_providers: &'static [&'static str],
    /// Provider ids allowed to report prompt acceptance, each only inside a
    /// session launched as that provider.
    pub prompt_providers: &'static [&'static str],
    /// Hook operations the schema admits.
    pub actions: &'static [HookAction],
    /// Native-reference kinds a report may carry.
    pub reference_kinds: &'static [ReferenceKind],
    /// Ancestry rule for the reported process.
    pub ancestry: AncestryMatcher,
    /// Which process may establish the session's launch identity.
    pub launch_process: LaunchProcess,
    /// Whether a provider other than the session's launch runtime may become
    /// the active identity.
    pub nested_active: bool,
    /// Optional subagent claim fields the schema admits.
    pub subagent_fields: &'static [SubagentField],
    /// Ordering rule of subagent claims. A schema that admits subagent
    /// operations declares one; a schema without one admits no subagent record.
    pub subagent_sequence: Option<SubagentSequence>,
    /// Subagent providers whose stop is admitted only after a recorded start.
    ///
    /// Such a provider also reports stop-only events that are not subagents,
    /// so a stop without a recorded start creates no record. A subagent
    /// provider outside this list may report a stop without a start for a
    /// real subagent, which is then recorded as terminal.
    pub stop_requires_start: &'static [&'static str],
    /// Subagent providers whose every stop is one completed turn of the
    /// subagent.
    ///
    /// Such a provider sends a stop after each turn of a child, including the
    /// turns of a follow-up or of a resumed child, which send no start. A stop
    /// ordered after a terminal record of the subagent is then a new completed
    /// turn and not a repeat.
    pub turn_stop_providers: &'static [&'static str],
}

impl HookSchema {
    /// Whether the schema admits `action`.
    #[must_use]
    pub fn allows(&self, action: HookAction) -> bool {
        self.actions.contains(&action)
    }

    /// Whether `provider` may report identity for a session launched as
    /// `launch_runtime`.
    ///
    /// The launch runtime itself is always the session's own provider. Any
    /// other provider is a nested active identity, which the schema must
    /// enable and list.
    #[must_use]
    pub fn admits_identity_provider(&self, provider: &str, launch_runtime: Option<&str>) -> bool {
        launch_runtime == Some(provider)
            || (self.nested_active && self.identity_providers.contains(&provider))
    }

    /// Whether `provider` may report prompt acceptance for a session launched
    /// as `launch_runtime`.
    ///
    /// Only the session's own launch runtime qualifies, so an agent hosted in
    /// the foreground of another runtime never reports it.
    #[must_use]
    pub fn admits_prompt_provider(&self, provider: &str, launch_runtime: Option<&str>) -> bool {
        launch_runtime == Some(provider) && self.prompt_providers.contains(&provider)
    }

    /// Whether `provider` may report subagent lifecycle.
    #[must_use]
    pub fn admits_subagent_provider(&self, provider: &str) -> bool {
        self.subagent_providers.contains(&provider)
    }

    /// Whether the schema admits a native reference of the wire `kind`.
    #[must_use]
    pub fn admits_reference_kind(&self, kind: &str) -> bool {
        ReferenceKind::parse(kind).is_some_and(|kind| self.reference_kinds.contains(&kind))
    }

    /// Whether the schema admits subagent records at all: it admits a subagent
    /// provider and declares how their claims are ordered.
    #[must_use]
    pub fn admits_subagents(&self) -> bool {
        self.subagent_sequence.is_some() && !self.subagent_providers.is_empty()
    }

    /// Whether a stop of `provider` is admitted only after a recorded start.
    #[must_use]
    pub fn stop_requires_start(&self, provider: &str) -> bool {
        self.stop_requires_start.contains(&provider)
    }

    /// Whether every stop of `provider` is one completed turn of its subagent.
    #[must_use]
    pub fn stop_is_turn(&self, provider: &str) -> bool {
        self.turn_stop_providers.contains(&provider)
    }

    /// Whether the schema admits the optional subagent `field`.
    #[must_use]
    pub fn admits_subagent_field(&self, field: SubagentField) -> bool {
        self.subagent_fields.contains(&field)
    }

    /// Whether the integration handler `handler` drives this schema.
    #[must_use]
    pub fn supports_handler(&self, handler: &str) -> bool {
        self.handlers.contains(&handler)
    }
}

/// Provider ids whose hooks may report identity inside any session that has
/// an identity schema: the session's own runtime and the agents a session can
/// host in the foreground.
///
/// A schema that admits a different set declares its own list. Widening this
/// one widens every schema that reads it, so a schema added for one runtime
/// takes its own lists instead of adding the runtime here.
const HOOKED_PROVIDERS: &[&str] = &["shell", "codex", "claude", "hermes", "muse", "cline"];

/// Provider ids whose hooks report provider-managed subagents.
const SUBAGENT_PROVIDERS: &[&str] = &["codex", "claude", "muse", "cline"];

/// Subagent providers whose stop is admitted only after a recorded start.
///
/// Claude Code fires `SubagentStop` without a preceding `SubagentStart` for its
/// prompt-suggestion helper after every main-agent turn, which is not a
/// subagent. Codex reports a resumed child with a stop alone, so it is absent.
const STOP_REQUIRES_START_PROVIDERS: &[&str] = &["claude", "muse"];

/// Subagent providers whose every stop is one completed turn of the subagent.
///
/// Codex fires `SubagentStop` once per completed child turn: after the first
/// turn, after each follow-up and after each turn of a resumed child, which
/// sends no `SubagentStart`. Claude Code and Muse stop a helper once per run,
/// so a later stop for a finished one carries no turn.
const TURN_STOP_PROVIDERS: &[&str] = &["codex"];

/// Provider ids whose hooks report prompt acceptance.
const PROMPT_PROVIDERS: &[&str] = &["claude"];

/// Provider ids the identity-and-prompt schema admits as a nested active
/// identity: the agents a `pi` session may host in the foreground.
///
/// It repeats [`HOOKED_PROVIDERS`] on purpose. A schema owns the list it
/// admits, so a later change for one schema cannot silently widen another.
const IDENTITY_PROMPT_NESTED_PROVIDERS: &[&str] =
    &["shell", "codex", "claude", "hermes", "muse", "cline"];

/// Provider ids the identity-and-prompt schema admits for prompt acceptance.
///
/// Only the session's own launch runtime may report acceptance, and this
/// schema serves `pi`, so the list names `pi` alone. The runtime never needs a
/// nested-identity entry: a schema always admits the provider the session was
/// launched as.
const IDENTITY_PROMPT_PROMPT_PROVIDERS: &[&str] = &["pi"];

/// Hook operations of a runtime that reports identity and notifications only.
const IDENTITY_ACTIONS: &[HookAction] = &[
    HookAction::IdentityReport,
    HookAction::IdentityRelease,
    HookAction::Notification,
];

/// Hook operations of a runtime that reports identity, release, and prompt
/// acceptance, without a notification or subagent surface.
const IDENTITY_PROMPT_ACTIONS: &[HookAction] = &[
    HookAction::IdentityReport,
    HookAction::IdentityRelease,
    HookAction::PromptAccepted,
];

/// Hook operations of a runtime that also reports subagent lifecycle.
const IDENTITY_SUBAGENT_ACTIONS: &[HookAction] = &[
    HookAction::IdentityReport,
    HookAction::IdentityRelease,
    HookAction::SubagentStart,
    HookAction::SubagentStop,
    HookAction::SubagentSnapshot,
    HookAction::PromptAccepted,
    HookAction::Notification,
];

/// Native-reference kinds every shipped runtime reports.
const REFERENCE_KINDS: &[ReferenceKind] = &[ReferenceKind::Id, ReferenceKind::Path];

/// Identity, release, and notification reports without subagents.
const IDENTITY_V1: HookSchema = HookSchema {
    id: "identity-v1",
    handlers: &["hermes-hook-v1"],
    identity_providers: HOOKED_PROVIDERS,
    subagent_providers: &[],
    prompt_providers: &[],
    actions: IDENTITY_ACTIONS,
    reference_kinds: REFERENCE_KINDS,
    ancestry: AncestryMatcher::ManagedPtyDescendant,
    launch_process: LaunchProcess::FrozenRootEntrypoint,
    nested_active: true,
    subagent_fields: &[],
    subagent_sequence: None,
    stop_requires_start: &[],
    turn_stop_providers: &[],
};

/// Identity, release, notification, and subagent lifecycle reports.
const IDENTITY_SUBAGENT_V1: HookSchema = HookSchema {
    id: "identity-subagent-v1",
    handlers: &[
        "codex-hook-v1",
        "claude-hook-v1",
        "muse-hook-v1",
        "cline-hook-v1",
        "claude-launch-hook-v1",
        "codex-launch-hook-v1",
    ],
    identity_providers: HOOKED_PROVIDERS,
    subagent_providers: SUBAGENT_PROVIDERS,
    prompt_providers: PROMPT_PROVIDERS,
    actions: IDENTITY_SUBAGENT_ACTIONS,
    reference_kinds: REFERENCE_KINDS,
    ancestry: AncestryMatcher::ManagedPtyDescendant,
    launch_process: LaunchProcess::NamedForProvider,
    nested_active: true,
    subagent_fields: &[
        SubagentField::ParentId,
        SubagentField::AgentType,
        SubagentField::Outcome,
    ],
    subagent_sequence: Some(SubagentSequence::StopAfterStart),
    stop_requires_start: STOP_REQUIRES_START_PROVIDERS,
    turn_stop_providers: TURN_STOP_PROVIDERS,
};

/// Identity, release, and prompt acceptance from the PTY root reported in
/// process, without subagents or notifications.
///
/// It is the schema of a runtime that reports from the process the worker
/// started and cannot be recognized by its executable name, so it takes the
/// launch rule that designates the root alone ([`LaunchProcess::RootInProcess`]).
///
/// The `pi-launch-hook-v1` handler drives it. A runtime definition may also
/// name this schema without a handler (`[integration] hook_schema`), which is
/// how a runtime reports hooks core runs for it.
///
/// Both provider lists are the schema's own
/// ([`IDENTITY_PROMPT_NESTED_PROVIDERS`], [`IDENTITY_PROMPT_PROMPT_PROVIDERS`]).
/// It shares none with `identity-v1` or `identity-subagent-v1`, because a shared
/// list admits a provider to every schema that reads it.
const IDENTITY_PROMPT_V1: HookSchema = HookSchema {
    id: "identity-prompt-v1",
    handlers: &["pi-launch-hook-v1"],
    identity_providers: IDENTITY_PROMPT_NESTED_PROVIDERS,
    subagent_providers: &[],
    prompt_providers: IDENTITY_PROMPT_PROMPT_PROVIDERS,
    actions: IDENTITY_PROMPT_ACTIONS,
    reference_kinds: REFERENCE_KINDS,
    ancestry: AncestryMatcher::ManagedPtyDescendant,
    launch_process: LaunchProcess::RootInProcess,
    nested_active: true,
    subagent_fields: &[],
    subagent_sequence: None,
    stop_requires_start: &[],
    turn_stop_providers: &[],
};

/// The closed set of hook schemas, in a stable order.
///
/// A schema is added only at the end, so the id of a running session keeps
/// naming the schema its worker froze.
static REGISTRY: [&HookSchema; 3] = [&IDENTITY_V1, &IDENTITY_SUBAGENT_V1, &IDENTITY_PROMPT_V1];

/// Resolves a schema id against the closed registry.
#[must_use]
pub fn hook_schema(id: &str) -> Option<&'static HookSchema> {
    REGISTRY.iter().copied().find(|schema| schema.id == id)
}

/// Every registered schema, in a stable order.
#[must_use]
pub fn hook_schemas() -> &'static [&'static HookSchema] {
    &REGISTRY
}

/// The schema an integration handler drives, when exactly one registered
/// schema does.
///
/// A handler that drives several schemas (or none) has no unambiguous schema,
/// so the answer is `None`.
#[must_use]
pub fn hook_schema_for_handler(handler: &str) -> Option<&'static HookSchema> {
    let mut driven = REGISTRY
        .iter()
        .copied()
        .filter(|schema| schema.supports_handler(handler));
    let first = driven.next()?;
    driven.next().is_none().then_some(first)
}

/// Whether any registered schema is driven by the integration handler
/// `handler`.
#[must_use]
pub fn is_known_hook_handler(handler: &str) -> bool {
    REGISTRY
        .iter()
        .any(|schema| schema.supports_handler(handler))
}

#[cfg(test)]
mod tests {
    use super::{
        hook_schema, hook_schemas, is_known_hook_handler, AncestryMatcher, HookAction, HookSchema,
        LaunchProcess, PtyRelation, ReferenceKind, SubagentField, SubagentSequence,
    };

    #[test]
    fn registry_is_a_closed_set_with_unique_ids() {
        let ids: Vec<&str> = hook_schemas().iter().map(|schema| schema.id).collect();
        assert_eq!(
            ids,
            ["identity-v1", "identity-subagent-v1", "identity-prompt-v1"]
        );
        for id in &ids {
            assert_eq!(hook_schema(id).map(|schema| schema.id), Some(*id));
        }
        for unknown in ["", "identity", "Identity-V1", "identity-v1 ", "identity-v2"] {
            assert!(
                hook_schema(unknown).is_none(),
                "{unknown:?} must be refused"
            );
        }
    }

    #[test]
    fn every_handler_belongs_to_exactly_one_schema() {
        for handler in [
            "codex-hook-v1",
            "claude-hook-v1",
            "hermes-hook-v1",
            "pi-launch-hook-v1",
        ] {
            assert!(is_known_hook_handler(handler), "{handler}");
            let owners = hook_schemas()
                .iter()
                .filter(|schema| schema.supports_handler(handler))
                .count();
            assert_eq!(owners, 1, "{handler}");
        }
        assert!(!is_known_hook_handler("acme-v1"));
        assert!(!is_known_hook_handler(""));
    }

    #[test]
    fn a_handler_resolves_to_a_schema_only_when_exactly_one_is_driven() {
        assert_eq!(
            super::hook_schema_for_handler("hermes-hook-v1").map(|schema| schema.id),
            Some("identity-v1")
        );
        assert_eq!(
            super::hook_schema_for_handler("codex-hook-v1").map(|schema| schema.id),
            Some("identity-subagent-v1")
        );
        assert!(
            super::hook_schema_for_handler("pi-launch-hook-v1").is_some(),
            "the Pi launch handler drives the prompt schema"
        );
        assert_eq!(
            super::hook_schema_for_handler("pi-launch-hook-v1").map(|schema| schema.id),
            Some("identity-prompt-v1")
        );
        assert!(super::hook_schema_for_handler("acme-v1").is_none());
    }

    #[test]
    fn the_prompt_schema_admits_identity_release_and_prompt_acceptance_only() {
        let schema = hook_schema("identity-prompt-v1").expect("registered");
        assert_eq!(schema.handlers, &["pi-launch-hook-v1"]);
        assert_eq!(schema.launch_process, LaunchProcess::RootInProcess);
        assert_eq!(schema.ancestry, AncestryMatcher::ManagedPtyDescendant);
        for action in [
            HookAction::IdentityReport,
            HookAction::IdentityRelease,
            HookAction::PromptAccepted,
        ] {
            assert!(schema.allows(action), "{action}");
        }
        for action in [
            HookAction::SubagentStart,
            HookAction::SubagentStop,
            HookAction::SubagentSnapshot,
            HookAction::Notification,
        ] {
            assert!(!schema.allows(action), "{action}");
        }
        assert!(!schema.admits_subagents());
        assert!(!schema.admits_subagent_field(SubagentField::ParentId));
        for kind in ["id", "path"] {
            assert!(schema.admits_reference_kind(kind), "{kind}");
        }
    }

    #[test]
    fn the_prompt_schema_admits_pi_for_its_own_session_claims() {
        let schema = hook_schema("identity-prompt-v1").expect("registered");
        assert!(schema.admits_prompt_provider("pi", Some("pi")));
        assert!(!schema.admits_prompt_provider("codex", Some("codex")));
        assert!(!schema.admits_prompt_provider("pi", Some("claude")));
        // The runtime is admitted as the session's launch runtime, not through
        // the nested list, which names the agents a `pi` session may host.
        assert!(schema.admits_identity_provider("pi", Some("pi")));
        assert!(!schema.admits_identity_provider("pi", Some("claude")));
        assert!(schema.admits_identity_provider("claude", Some("pi")));
        assert!(!schema.admits_identity_provider("acme", Some("pi")));
    }

    /// One line naming everything `schema` grants, for the snapshot below.
    fn schema_snapshot(schema: &HookSchema) -> String {
        let actions: Vec<&str> = schema
            .actions
            .iter()
            .map(|action| action.as_str())
            .collect();
        format!(
            "{} handlers={:?} identity={:?} subagent={:?} prompt={:?} actions={actions:?} \
             launch={:?} ancestry={:?} nested_active={}",
            schema.id,
            schema.handlers,
            schema.identity_providers,
            schema.subagent_providers,
            schema.prompt_providers,
            schema.launch_process,
            schema.ancestry,
            schema.nested_active,
        )
    }

    /// Provider lists, actions and rule of every schema, pinned one by one.
    ///
    /// The lists were shared constants once, and a provider added for one
    /// schema silently widened every schema that read the same list: adding
    /// `pi` for the identity-and-prompt schema made `identity-v1` and
    /// `identity-subagent-v1` admit `pi` as a nested active identity, and made
    /// `identity-subagent-v1` accept `pi` prompt acceptance under the
    /// named-for-provider rule. Each schema owns its lists now, and this
    /// snapshot fails on any change to one of them, so a widening is a
    /// deliberate edit here and not a side effect of another schema.
    #[test]
    fn every_schema_pins_its_provider_lists_and_actions() {
        let snapshot: Vec<String> = hook_schemas()
            .iter()
            .map(|schema| schema_snapshot(schema))
            .collect();
        assert_eq!(
            snapshot,
            [
                "identity-v1 handlers=[\"hermes-hook-v1\"] identity=[\"shell\", \"codex\", \"claude\", \"hermes\", \"muse\", \"cline\"] subagent=[] prompt=[] actions=[\"identity_report\", \"identity_release\", \"notification_create\"] launch=FrozenRootEntrypoint ancestry=ManagedPtyDescendant nested_active=true",
                "identity-subagent-v1 handlers=[\"codex-hook-v1\", \"claude-hook-v1\", \"muse-hook-v1\", \"cline-hook-v1\", \"claude-launch-hook-v1\", \"codex-launch-hook-v1\"] identity=[\"shell\", \"codex\", \"claude\", \"hermes\", \"muse\", \"cline\"] subagent=[\"codex\", \"claude\", \"muse\", \"cline\"] prompt=[\"claude\"] actions=[\"identity_report\", \"identity_release\", \"subagent_start\", \"subagent_stop\", \"subagent_snapshot\", \"prompt_accepted\", \"notification_create\"] launch=NamedForProvider ancestry=ManagedPtyDescendant nested_active=true",
                "identity-prompt-v1 handlers=[\"pi-launch-hook-v1\"] identity=[\"shell\", \"codex\", \"claude\", \"hermes\", \"muse\", \"cline\"] subagent=[] prompt=[\"pi\"] actions=[\"identity_report\", \"identity_release\", \"prompt_accepted\"] launch=RootInProcess ancestry=ManagedPtyDescendant nested_active=true",
            ]
        );
    }

    /// The admission the shared lists caused before each schema owned its
    /// lists: `pi` as a nested active identity of both existing schemas, and
    /// `pi` prompt acceptance under the named-for-provider rule.
    #[test]
    fn the_existing_schemas_do_not_admit_pi() {
        for id in ["identity-v1", "identity-subagent-v1"] {
            let schema = hook_schema(id).expect("registered");
            assert!(
                !schema.admits_identity_provider("pi", Some("claude")),
                "{id} must not admit pi as a nested active identity"
            );
            assert!(
                !schema.admits_prompt_provider("pi", Some("pi")),
                "{id} must not admit pi prompt acceptance"
            );
        }
    }

    #[test]
    fn the_existing_schemas_keep_their_rule_and_actions() {
        let identity = hook_schema("identity-v1").expect("registered");
        assert_eq!(identity.id, "identity-v1");
        assert_eq!(identity.handlers, &["hermes-hook-v1"]);
        assert_eq!(identity.launch_process, LaunchProcess::FrozenRootEntrypoint);
        for action in [
            HookAction::IdentityReport,
            HookAction::IdentityRelease,
            HookAction::Notification,
        ] {
            assert!(identity.allows(action), "{action}");
        }
        assert!(!identity.allows(HookAction::PromptAccepted));
        let subagent = hook_schema("identity-subagent-v1").expect("registered");
        assert_eq!(subagent.launch_process, LaunchProcess::NamedForProvider);
        assert!(subagent.allows(HookAction::Notification));
        assert!(subagent.allows(HookAction::PromptAccepted));
        assert_eq!(
            subagent.handlers,
            &[
                "codex-hook-v1",
                "claude-hook-v1",
                "muse-hook-v1",
                "cline-hook-v1",
                "claude-launch-hook-v1",
                "codex-launch-hook-v1",
            ]
        );
    }

    #[test]
    fn identity_schema_has_no_subagent_surface() {
        let schema = hook_schema("identity-v1").expect("registered");
        assert!(schema.allows(HookAction::IdentityReport));
        assert!(schema.allows(HookAction::IdentityRelease));
        assert!(schema.allows(HookAction::Notification));
        assert!(!schema.allows(HookAction::SubagentStart));
        assert!(!schema.allows(HookAction::SubagentStop));
        assert!(!schema.admits_subagent_provider("codex"));
        assert!(!schema.admits_subagent_field(SubagentField::ParentId));
    }

    #[test]
    fn subagent_schema_admits_only_the_subagent_providers() {
        let schema = hook_schema("identity-subagent-v1").expect("registered");
        for provider in ["codex", "claude"] {
            assert!(schema.admits_subagent_provider(provider), "{provider}");
        }
        for provider in ["", "shell", "hermes", "Codex", "codex "] {
            assert!(!schema.admits_subagent_provider(provider), "{provider:?}");
        }
        assert!(schema.allows(HookAction::SubagentStart));
        assert!(schema.allows(HookAction::SubagentStop));
        assert!(schema.admits_subagent_field(SubagentField::Outcome));
    }

    #[test]
    fn identity_provider_set_is_exact() {
        for schema in hook_schemas() {
            for provider in ["shell", "codex", "claude", "hermes", "muse", "cline"] {
                assert!(
                    schema.admits_identity_provider(provider, Some("codex")),
                    "{} must admit {provider}",
                    schema.id
                );
            }
            for provider in ["", "Hermes", "HERMES", "hermes ", "unknown"] {
                assert!(
                    !schema.admits_identity_provider(provider, Some("codex")),
                    "{} must refuse {provider:?}",
                    schema.id
                );
            }
        }
    }

    #[test]
    fn reference_kinds_parse_exactly() {
        let schema = hook_schema("identity-v1").expect("registered");
        assert!(schema.admits_reference_kind("id"));
        assert!(schema.admits_reference_kind("path"));
        for kind in ["", "ID", "Path", "uri", "id "] {
            assert!(!schema.admits_reference_kind(kind), "{kind:?}");
        }
        assert_eq!(ReferenceKind::parse("id"), Some(ReferenceKind::Id));
        assert_eq!(ReferenceKind::Path.as_str(), "path");
    }

    #[test]
    fn nested_switching_off_pins_the_launch_runtime() {
        let mut schema = super::HookSchema {
            ..*hook_schema("identity-v1").expect("registered")
        };
        schema.nested_active = false;
        assert!(schema.admits_identity_provider("codex", Some("codex")));
        assert!(!schema.admits_identity_provider("claude", Some("codex")));
        assert!(!schema.admits_identity_provider("codex", None));
    }

    #[test]
    fn a_schema_admits_subagent_operations_only_with_a_declared_sequence_rule() {
        for schema in hook_schemas() {
            let operations =
                schema.allows(HookAction::SubagentStart) || schema.allows(HookAction::SubagentStop);
            assert_eq!(
                schema.allows(HookAction::SubagentStart),
                schema.allows(HookAction::SubagentStop),
                "{} admits both subagent operations or neither",
                schema.id
            );
            assert_eq!(
                operations,
                schema.subagent_sequence.is_some(),
                "{}",
                schema.id
            );
            assert_eq!(operations, schema.admits_subagents(), "{}", schema.id);
            assert_eq!(
                operations,
                !schema.subagent_providers.is_empty(),
                "{}",
                schema.id
            );
            assert_eq!(
                operations,
                !schema.subagent_fields.is_empty(),
                "{}",
                schema.id
            );
        }
    }

    #[test]
    fn a_missing_sequence_rule_or_provider_set_admits_no_subagents() {
        let mut schema = super::HookSchema {
            ..*hook_schema("identity-subagent-v1").expect("registered")
        };
        assert!(schema.admits_subagents());
        schema.subagent_sequence = None;
        assert!(!schema.admits_subagents());
        schema.subagent_sequence = Some(SubagentSequence::StopAfterStart);
        schema.subagent_providers = &[];
        assert!(!schema.admits_subagents());
    }

    #[test]
    fn a_stop_must_be_ordered_after_its_recorded_claim() {
        let rule = SubagentSequence::StopAfterStart;
        assert!(rule.admits_stop(None, 0));
        assert!(rule.admits_stop(Some(5), 6));
        assert!(!rule.admits_stop(Some(5), 5));
        assert!(!rule.admits_stop(Some(5), 4));
        assert!(rule.admits_stop(Some(0), 1));
        assert!(!rule.admits_stop(Some(u64::MAX), u64::MAX));
    }

    #[test]
    fn the_ancestry_matcher_admits_the_pty_tree_only() {
        for matcher in [AncestryMatcher::ManagedPtyDescendant, AncestryMatcher::CORE] {
            assert!(matcher.admits(PtyRelation::InTree));
            assert!(!matcher.admits(PtyRelation::Outside));
        }
        assert_eq!(PtyRelation::from_in_tree(true), PtyRelation::InTree);
        assert_eq!(PtyRelation::from_in_tree(false), PtyRelation::Outside);
        for schema in hook_schemas() {
            assert_eq!(schema.ancestry, AncestryMatcher::ManagedPtyDescendant);
        }
    }
}
