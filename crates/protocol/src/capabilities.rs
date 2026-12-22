//! Host capability snapshot payloads.
//!
//! These types define the JSON shape carried inside the `ok` value of a
//! `host.inspect` response (see `crate::method::HOST_INSPECT`). A capability
//! snapshot is a live view of what a host can do: which protocol version its
//! daemon speaks, which agent kinds it supports, which agent runtimes are
//! actually installed there, and whether git-backed worktree sessions are
//! available. The CLI uses it to decide where a session can run before it asks
//! the host to start one.
//!
//! Like every other protocol payload, these are additive: unknown fields are
//! ignored and absent optional fields default, so a newer peer and an older peer
//! interoperate on the common subset.

use serde::{Deserialize, Serialize};

use crate::{version::ProtocolVersion, AgentOption, AttachOwnership, RuntimeRef};

/// Who an agent profile is shown to: the pickers a profile appears in.
///
/// The audience lives in the profile file; absent means `Owner`, so old
/// profiles keep showing in owner pickers after the upgrade. `Agent` marks
/// a profile meant for agent-driven launches, `Hidden` hides it everywhere.
/// Presentation only: it never enters a profile revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", remote = "Self")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "ProfileAudience.ts"))]
pub enum ProfileAudience {
    /// The profile shows in owner pickers (the default when unset).
    Owner,
    /// The profile shows in agent-driven pickers.
    Agent,
    /// The profile is hidden from pickers.
    Hidden,
    /// A value a newer daemon sent that this build does not know. Only the
    /// client's [`tolerant`](crate::tolerant) decode produces it; plain decoding
    /// rejects the value and the daemon never holds or emits one.
    #[doc(hidden)]
    #[serde(rename = "unknown", skip_deserializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

crate::tolerant_enum!(ProfileAudience);

impl std::fmt::Display for ProfileAudience {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            ProfileAudience::Owner => "owner",
            ProfileAudience::Agent => "agent",
            ProfileAudience::Hidden => "hidden",
            ProfileAudience::Unknown => "unknown",
        };
        f.write_str(s)
    }
}

/// One agent runtime's availability on a host.
///
/// Reports whether a given agent profile's backing binary is present on the
/// host, and, when known, the resolved path to it. The shell runtime is always
/// available and typically carries no path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "AgentRuntime.ts"))]
pub struct AgentRuntime {
    /// Agent profile or built-in base name this runtime entry describes.
    pub agent: String,
    /// Runtime identity this entry launches, when reported by the daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub agent_base: Option<RuntimeRef>,
    /// Whether the agent's backing binary is available on the host.
    pub available: bool,
    /// Resolved path to the agent binary, when one was found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub path: Option<String>,
    /// Normalized runtime version, when a provider-specific probe recognized it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub version: Option<String>,
    /// Whether the detected version is supported by this daemon.
    ///
    /// `None` means the runtime has no version policy. A present runtime with a
    /// policy always reports `Some(_)`: `Some(false)` for an unparseable or
    /// unaccepted version, so clients treat `Some(false)` as not launchable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub supported: Option<bool>,
    /// Whether the detected version is forward-compatible but untested: at or
    /// beyond the declared upper bound in the same major, so this daemon
    /// launches it and marks it untested (#2917).
    ///
    /// Only `true` travels on the wire; absent means the version is inside the
    /// declared range or refused. A forward-compatible entry still reports
    /// `supported: Some(false)` (outside the declared range); clients that
    /// treat `Some(false)` alone as not launchable get the previous refusal
    /// with an older daemon or client, and treat `version_untested: true` as
    /// launchable and untested.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub version_untested: bool,
    /// Opaque, non-secret identifier of the config home a launch of this entry
    /// gives its agent, for grouping entries that share an account.
    ///
    /// Two entries carry the same value exactly when their launches resolve to
    /// the same directory. The value is a keyed digest under a secret of the
    /// reporting host: it is stable on that host, differs between hosts, and
    /// reveals neither the path nor any environment value, so it is not
    /// comparable across hosts. Absent when the runtime declares no config home,
    /// the home cannot be resolved, or the host cannot key the digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub config_home_id: Option<String>,
    /// Human label from the profile file, when the profile sets one.
    /// Reported only for profiles; bare runtimes never carry one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub display_name: Option<String>,
    /// Picker audience from the profile file, when the profile sets one.
    /// Absent on the wire means the owner audience.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub audience: Option<ProfileAudience>,
    /// The options the profile declares, in option-id order, each choice
    /// with its availability on this host. Empty (absent on the wire) for a
    /// bare runtime and a profile without options.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(optional, as = "Option<Vec<AgentOption>>"))]
    pub options: Vec<AgentOption>,
}

/// Optional parameters for `host.inspect`.
///
/// A daemon that predates the parameters ignores them and answers the full
/// inventory, so a client that sets one must still accept a complete answer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "HostInspectParams.ts"))]
pub struct HostInspectParams {
    /// Answer only the feature flags, `daemon_version` and `git_available`:
    /// `supported_agents` and `runtimes` are empty and no agent runtime is
    /// resolved or probed. For a client that only gates a request on a
    /// capability flag. Absent or `false` keeps the full inventory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub skip_runtime_probes: Option<bool>,
}

/// Live capability snapshot returned by `host.inspect`.
///
/// Built from the host's running daemon on each request: the presence of every
/// agent program on its `PATH` is resolved afresh, and the version probes
/// behind `runtimes` are shared with earlier requests for as long as the probed
/// file is unchanged and the daemon's probe cache lifetime has not passed, so
/// a result may be up to that lifetime old.
#[expect(
    clippy::struct_excessive_bools,
    reason = "the wire snapshot exposes independent host feature flags"
)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "HostCapabilities.ts"))]
pub struct HostCapabilities {
    /// Version string of the daemon answering on the host.
    pub daemon_version: String,
    /// Protocol version the host's daemon negotiated for the connection that asked.
    pub protocol_version: ProtocolVersion,
    /// Agent profile and built-in base names the host's daemon knows how to launch.
    pub supported_agents: Vec<String>,
    /// Per-agent runtime availability on the host.
    pub runtimes: Vec<AgentRuntime>,
    /// Whether `git` is present on the host. When true, repo/worktree-bound
    /// sessions are supported there.
    pub git_available: bool,
    /// Whether worktree-per-session is supported on the host (currently implied
    /// by [`git_available`](Self::git_available)).
    pub worktree_supported: bool,
    /// Whether managed sessions support point-in-time terminal snapshots.
    pub terminal_read_supported: bool,
    /// Whether managed sessions support bounded retained-output reads.
    pub output_read_supported: bool,
    /// Whether managed sessions support bounded `session.wait` long polls.
    pub session_wait_supported: bool,
    /// Whether the daemon serves `session.search` over the retained output
    /// rings.
    ///
    /// A daemon that predates the method omits the field, which decodes as
    /// `false`; it answers `method_not_found` for the method. `false` is
    /// likewise omitted on the wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub session_search_supported: bool,
    /// Whether the daemon serves `session.wait_turn` turn-event waits.
    ///
    /// A daemon that predates the method omits the field, which decodes as
    /// `false`; `false` is likewise omitted on the wire, so a snapshot from
    /// such a daemon round-trips unchanged.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub session_wait_turn_supported: bool,
    /// Whether `session.new` starts an in-place session in the requested `cwd`:
    /// an absolute path of an existing directory, also below a checkout root
    /// and with `project` or `repo`, where a missing directory is refused.
    ///
    /// A daemon that predates the behavior omits the field, which decodes as
    /// `false`; it starts such a session in the checkout. `false` is likewise
    /// omitted on the wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub session_new_cwd_supported: bool,
    /// Whether `session.new` honors `branch_source` and `on_diverged`.
    ///
    /// A daemon that predates them ignores both and checks out the local branch
    /// as it is, so a client checks this flag before it sends either. Omitted
    /// when `false`, which is how an older daemon decodes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub session_new_branch_source_supported: bool,
    /// Whether `session.new` honors `input_ack_timeout_ms` and reports
    /// `prompt_delivered`.
    ///
    /// A daemon that predates the field omits it, which decodes as `false`; it
    /// would drop `input_ack_timeout_ms` silently. `false` is likewise omitted
    /// on the wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub session_new_input_ack_supported: bool,
    /// Whether `session.new` honors `secret_env`.
    ///
    /// A daemon that predates the field omits the flag, which decodes as
    /// `false`; it would drop `secret_env` silently. `false` is likewise
    /// omitted on the wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub session_new_secret_env_supported: bool,
    /// Whether `session.new` honors `client_request_id` and answers a repeated
    /// key with the same session.
    ///
    /// A daemon that predates the field omits the flag, which decodes as
    /// `false`; it would drop `client_request_id` silently and a retry would
    /// create a second session. `false` is likewise omitted on the wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub session_new_request_id_supported: bool,
    /// Whether `session.new` honors `context_package_digest`.
    ///
    /// A daemon that predates the field omits it, which decodes as `false`; it
    /// would drop `context_package_digest` silently and leave the context
    /// files unpinned. `false` is likewise omitted on the wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub session_new_context_pin_supported: bool,
    /// Whether `session.new` honors `fetch_ref` and pins the fetched commit
    /// under `refs/pohunek/sessions/<session_id>/fetched`.
    ///
    /// A daemon that predates the field omits it, which decodes as `false`; it
    /// would drop `fetch_ref` silently and start the session without the extra
    /// ref. `false` is likewise omitted on the wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub session_new_fetch_ref_supported: bool,
    /// Whether `session.new` honors `agent_options`: it selects the named
    /// choices of the profile's options and refuses an undeclared or
    /// unavailable one.
    ///
    /// A daemon that predates the field omits it, which decodes as `false`; it
    /// would drop `agent_options` silently and launch every option with its
    /// default. `false` is likewise omitted on the wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub session_new_agent_options_supported: bool,
    /// Whether `session.new` honors `skip_repo_hooks`: the session runs none
    /// of the in-repo hook layer (`.pohunek/hooks/<event>`, `.pohunek/setup`)
    /// for any lifecycle hook, also after a resume or a daemon restart.
    ///
    /// A daemon that predates the field omits it, which decodes as `false`; it
    /// would drop `skip_repo_hooks` silently and run the repository's hooks,
    /// so a client refuses to send the switch without it. `false` is likewise
    /// omitted on the wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub session_new_skip_repo_hooks_supported: bool,
    /// Whether the daemon runs sessions in a sandbox when `session.new` asks
    /// for one.
    ///
    /// A daemon that predates the field omits it, which decodes as `false`; it
    /// would drop `sandbox` silently and start the agent on the host, so a
    /// client refuses to send the switch without it. `false` is likewise
    /// omitted on the wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub session_new_sandbox_supported: bool,
    /// Whether the daemon isolates the attention of descendants of a session
    /// carrying the reserved [`crate::session::ATTENTION_CHILDREN_METADATA_KEY`]
    /// metadata key set to
    /// [`crate::session::ATTENTION_CHILDREN_ISOLATE`].
    ///
    /// A daemon that predates the field omits it, which decodes as `false`;
    /// it stores the key and ignores it, so a client checks the flag before
    /// sending the key (a set or `session.new` metadata carrying it is refused
    /// with `session_attention_isolation_unsupported` without being sent).
    /// `false` is likewise omitted on the wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub session_attention_isolation_supported: bool,
    /// Whether `session.list` honors the `top_level` and `has_spawned_by`
    /// filters and reports `children` on every listed session.
    ///
    /// A daemon that predates the flag omits it, which decodes as `false`; it
    /// would ignore the tree filters and leave `children` unset. `false` is
    /// likewise omitted on the wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub session_list_tree_filters_supported: bool,
    /// Whether `session.retention.sweep` honors the `spawned_by` and
    /// `session_ids` selectors and sweeps only that subset.
    ///
    /// A daemon that predates the fields omits it, which decodes as `false`;
    /// it would ignore a selector and sweep everything eligible. `false` is
    /// likewise omitted on the wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub session_retention_selector_supported: bool,
    /// Whether the daemon accepts `session.remove_tree`, removing a session
    /// together with its descendants deepest first.
    ///
    /// A daemon that predates the method omits it, which decodes as `false`;
    /// it would answer `method_not_found`. `false` is likewise omitted on
    /// the wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub session_remove_tree_supported: bool,
    /// Whether the daemon accepts `session.loss_groups`, the read-only
    /// listing of lost sessions by loss group with an optional recovery
    /// preflight.
    ///
    /// A daemon that predates the method omits it, which decodes as `false`;
    /// it would answer `method_not_found`. `false` is likewise omitted on
    /// the wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub session_loss_groups_supported: bool,
    /// Whether the daemon accepts `session.adopt`, which gives a session a
    /// new parent.
    ///
    /// A daemon that predates the method omits it, which decodes as `false`;
    /// it would answer `method_not_found`. `false` is likewise omitted on
    /// the wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub session_adopt_supported: bool,
    /// Whether `session.screen` reports `links`.
    ///
    /// A daemon that predates the field omits the flag, which decodes as
    /// `false`; its screen result has no `links`, so a client cannot tell a
    /// screen without links from a daemon that does not look for them without
    /// this flag. `false` is likewise omitted on the wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub session_screen_links_supported: bool,
    /// Whether repository hook scripts run only after the owner allows them
    /// (`project.allow_hooks`, `project.revoke_hooks`).
    ///
    /// A daemon that predates the field omits it, which decodes as `false`;
    /// it runs every repository script. `false` is likewise omitted on the
    /// wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub project_hooks_supported: bool,
    /// The `heartbeat_ms` bounds `subscribe` accepts, when the daemon serves
    /// heartbeats.
    ///
    /// A daemon that predates the field omits it, which decodes as `None`; its
    /// `subscribe` ignores params, so a client sends `heartbeat_ms` only when
    /// this is present. `None` is likewise omitted on the wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub subscribe_heartbeat: Option<crate::SubscribeHeartbeatCapability>,
    /// Whether `package.install` and `package.link` accept `accept_commands`
    /// and install packages that declare commands.
    ///
    /// A daemon that predates the field omits it, which decodes as `false`; its
    /// params are strict and would reject `accept_commands`, so a client sends
    /// the field only when this is `true`. `false` is likewise omitted on the
    /// wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub package_install_commands_supported: bool,
    /// Whether the daemon serves `package.setup_resolve` and lists setup
    /// entries in the package install and inspect results.
    ///
    /// A daemon that predates the field omits it, which decodes as `false`;
    /// `false` is likewise omitted on the wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub package_setup_supported: bool,
    /// Whether `package.create_profile` accepts `program`.
    ///
    /// A daemon that predates the field omits it, which decodes as `false`; its
    /// params are strict and would reject `program`, so a client sends the
    /// field only when this is `true`. `false` is likewise omitted on the wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub package_create_profile_program_supported: bool,
    /// Whether the daemon holds a plugin index channel beside its trust
    /// anchor and accepts `package.install` with `PackageTrust::Index`.
    ///
    /// A daemon that predates the field omits it, which decodes as `false`; its
    /// params are strict and would reject the `index` trust kind, so a client
    /// sends that kind only when this is `true`. `false` is likewise omitted on
    /// the wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub package_install_index_supported: bool,
    /// Whether the plugin index the daemon reads may carry `context` entries
    /// (index schema 2), so `package.install` with `PackageTrust::Index` can
    /// authorize a context package such as `pohunek.context.assistant`.
    ///
    /// A daemon that predates the field omits it, which decodes as `false`; it
    /// reads schema 1 only and refuses a context package under the index
    /// trust kind, so a client resolves a context package through the index
    /// only when this is `true`. `false` is likewise omitted on the wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub package_install_index_context_supported: bool,
    /// Whether `package.bind_profile` accepts `expected_previous` and refuses a
    /// bind whose expected pin is not the profile's current one.
    ///
    /// A daemon that predates the field omits it, which decodes as `false`; its
    /// params are strict and would reject `expected_previous`, so a client sends
    /// the field only when this is `true`. `false` is likewise omitted on the
    /// wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub package_bind_profile_expected_supported: bool,
    /// Whether the daemon serves `package.create_profile`.
    ///
    /// A daemon that predates the field omits it, which decodes as `false`; it
    /// answers the method with `method_not_found`, so a client sends the call
    /// only when this is `true`. `false` is likewise omitted on the wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub package_create_profile_supported: bool,
    /// Whether `package.create_profile` accepts `options_toml`, the
    /// `[options]` tables of the new profile.
    ///
    /// A daemon that predates the field omits it, which decodes as `false`;
    /// its params are strict and would reject `options_toml`, so a client
    /// sends the field only when this is `true`. `false` is likewise omitted
    /// on the wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub package_create_profile_options_supported: bool,
    /// Whether the daemon serves `package.create_preset`.
    ///
    /// A daemon that predates the field omits it, which decodes as `false`; it
    /// answers the method with `method_not_found`, so a client sends the call
    /// only when this is `true`. `false` is likewise omitted on the wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub package_create_preset_supported: bool,
    /// Whether the daemon serves `package.remove_profile`.
    ///
    /// A daemon that predates the field omits it, which decodes as `false`; it
    /// answers the method with `method_not_found`, so a client sends the call
    /// only when this is `true`. `false` is likewise omitted on the wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub package_remove_profile_supported: bool,
    /// Whether the daemon serves `plugin.index.apply`.
    ///
    /// A daemon that predates the field omits it, which decodes as `false`; it
    /// answers the method with `method_not_found`, so a client sends the call
    /// only when this is `true`. `false` is likewise omitted on the wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub package_index_apply_supported: bool,
    /// Whether the daemon implements the agent skill install:
    /// `integration.install` accepts `skill`, `integration.uninstall` accepts
    /// `skill_only`, and `integration.status` reports a `skill` per home.
    ///
    /// A daemon that predates the field omits it, which decodes as `false`; its
    /// params are strict and would reject `skill` and `skill_only`, so a client
    /// sends them only when this is `true`. `false` is likewise omitted on the
    /// wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub integration_agent_skill_supported: bool,
    /// Whether the daemon serves `session.claim_ownership`, which promotes an
    /// already connected attach stream to the session owner.
    ///
    /// A daemon that predates the method omits it, which decodes as `false`;
    /// it would answer `method_not_found`. `false` is likewise omitted on the
    /// wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub session_claim_ownership_supported: bool,
    /// The role the host recommends a client asks for when it attaches to a
    /// session for the first time, from the `[attach] ownership` policy of the
    /// daemon's `service.toml`.
    ///
    /// [`AttachOwnership::Take`] under the `last_wins` policy and
    /// [`AttachOwnership::Auto`] under `sticky`; [`AttachOwnership::Viewer`] is
    /// never reported, because the policy says nothing about a client that
    /// asked to stay a viewer. An automatic reconnect keeps
    /// [`AttachOwnership::Auto`](crate::AttachOwnership::Auto) whatever the
    /// policy: a waking client must not take the role back from a terminal that
    /// took it on purpose.
    ///
    /// A daemon that predates the field omits it, which decodes as `None`: the
    /// client keeps the historical `auto` instead of taking a role the host
    /// never asked for. `None` is likewise omitted on the wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub attach_default_ownership: Option<AttachOwnership>,
    /// Which lifecycle events have a host-global hook script
    /// (`<config_dir>/hooks/<event>`) that would run when the event fires now.
    /// It names no path and no content. Read at the time of the answer: a
    /// script added or removed later changes what runs. Answered with
    /// `skip_runtime_probes` too.
    ///
    /// A daemon that predates the field omits it, which decodes as `None`:
    /// unknown, not "no scripts".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub host_hooks: Option<HostHookScripts>,
    /// The `runtime_api` generation this core accepts in a runtime package
    /// descriptor (`runtime_api = N`). Answered with `skip_runtime_probes` too.
    ///
    /// A daemon that predates the field omits it, which decodes as `None`:
    /// unknown, not "no support". It travels with
    /// [`runtime_features`](Self::runtime_features), so a client decides on
    /// this field, never on the list being empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub runtime_api: Option<u32>,
    /// The runtime feature ids this core implements, in the order they were
    /// added: the ids a runtime package descriptor may list in `requires`.
    /// Answered with `skip_runtime_probes` too.
    ///
    /// A daemon that predates the field omits it, which decodes as an empty
    /// list; an empty list also never appears on the wire. A client reads it
    /// only when [`runtime_api`](Self::runtime_api) is present.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(optional, as = "Option<Vec<String>>"))]
    pub runtime_features: Vec<String>,
}

/// Whether the host-global hook layer has a script for each lifecycle event.
///
/// `true` means `<config_dir>/hooks/<event>` is a file, which the daemon runs
/// for every session when the event fires, before the in-repo layer and also
/// for a session started with `skip_repo_hooks`. A host whose host-global
/// layer is disabled reports every event `false`.
#[expect(
    clippy::struct_excessive_bools,
    reason = "one independent presence flag per lifecycle hook event"
)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export, export_to = "HostHookScripts.ts"))]
pub struct HostHookScripts {
    /// `pre-create`: before `git worktree add`, in the source repository.
    pub pre_create: bool,
    /// `post-create`: after `git worktree add`, in the new worktree.
    pub post_create: bool,
    /// `pre-remove`: before `git worktree remove`, in the worktree.
    pub pre_remove: bool,
    /// `post-remove`: after `git worktree remove`, in the source repository.
    pub post_remove: bool,
    /// `session-start`: after the session's PTY launched, in its cwd.
    pub session_start: bool,
    /// `session-stop`: when the session reaches a terminal state, in its cwd.
    pub session_stop: bool,
    /// `agent-state`: when the detected agent activity changes, in its cwd.
    pub agent_state: bool,
}
