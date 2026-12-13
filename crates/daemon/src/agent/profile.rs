//! Per-host agent profiles (Part C).
//!
//! A **profile** is a host-authored `~/.config/pohunek/agents/<name>.toml` that
//! *extends* a **base kind** (`shell` or any installed runtime id) with overrides for
//! the launch program/args, the PTY env, and the input rules (resume + manifest
//! overrides land in C2). The wire/in-repo `agent` is a **name**: it resolves —
//! charset-guarded, fail-closed — to a host profile or a bare base kind, never to a
//! program. `program`/`args`/`env` come ONLY from a host profile or a base kind,
//! never from the wire or a repo (the A.5 boundary).
//!
//! Resolution ([`ProfileRegistry::resolve_agent`]) is the 4-step chain: A.2.1
//! charset guard → profile file → bare base kind → `agent_profile_not_found`.
//!
//! A profile whose base runtime is served by an installed package binds that
//! package explicitly with the `package` and `digest` keys and resolves from
//! exactly that digest; a profile over a built-in base carries neither key.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use package::registry::RetainedDigests;
use package::PackageDigest;
use protocol::{ErrorClass, LaunchBinding, PackageId, ProtocolError, RuntimeId};
use serde::Deserialize;
use tracing::warn;

use super::host::{
    is_reserved, ConfigHome, InputReadiness, LaunchProgram, ProfileInputs, ProfileRevision,
    RevisionKeys, RuntimeDefinition, RuntimeHost, ServedBy, Spawn,
};
use super::{
    env_name_problem, InputRules, LaunchEnv, NativeArgs, NativeSessionLaunch, SessionRefKind,
};
use crate::detect::{Manifest, MAX_MANIFEST_SOURCE_BYTES};
use crate::project::config::validate_name;

/// A parsed `agents/<name>.toml`. `deny_unknown_fields` keeps the surface tight so
/// a typo is a loud error rather than a silently-ignored key.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProfile {
    /// Base kind to extend: `shell` or an installed runtime id.
    base: String,
    /// Package serving `base`; set together with `digest` exactly when a
    /// package, not a built-in, serves the base runtime.
    #[serde(default)]
    package: Option<String>,
    /// Archive digest (`sha256:<hex>`) of the package version the profile
    /// launches from, whatever the registry selects now.
    #[serde(default)]
    digest: Option<String>,
    /// Launch program (PATH name or absolute path); defaults to the base program.
    #[serde(default)]
    program: Option<String>,
    /// Launch args appended to the program.
    #[serde(default)]
    args: Option<Vec<String>>,
    /// Extra PTY env (every `POHUNEK_`-prefixed key is stripped on load — reserved).
    #[serde(default)]
    env: HashMap<String, EnvValue>,
    /// Names of the secret variables a `session.new` fills. Only the names live
    /// in the profile; the values arrive with the request and are never stored.
    #[serde(default)]
    secret_env: Vec<String>,
    /// Input-framing override; absent ⇒ the base kind's defaults.
    #[serde(default)]
    input_rules: Option<RawInputRules>,
    /// Native recovery override; absent ⇒ inherit the base kind's native-session
    /// launch spec (or non-resumable for a shell).
    #[serde(default)]
    resume: Option<RawResume>,
    /// Detection-manifest override name, resolved from `agents/manifests/<name>.toml`
    /// under the same charset + containment guard as a profile file.
    #[serde(default)]
    manifest: Option<String>,
    /// Human label shown in pickers, tables and session responses; absent ⇒
    /// the profile shows by name. Presentation only: never in the revision.
    #[serde(default)]
    display_name: Option<presentation::ProfileDisplayName>,
    /// Picker audience (`owner` | `agent` | `hidden`); absent ⇒ `owner`.
    /// Presentation only: never in the revision.
    #[serde(default)]
    audience: Option<presentation::ProfileAudience>,
    /// Launch options by option id: closed enumerations whose selected
    /// choices add args and env to the launch (see [`options`]).
    #[serde(default)]
    options: BTreeMap<String, options::RawOption>,
    /// Rights of the sessions launched from the profile (see [`rights`]).
    #[serde(default)]
    rights: Option<rights::RawRights>,
    /// Crash-recovery note override; absent keys inherit the host
    /// configuration's `[recovery_note]`.
    #[serde(default)]
    recovery_note: Option<RawRecoveryNote>,
}

/// The `[recovery_note]` table of a profile.
///
/// Each key overrides the host configuration's `[recovery_note]` value in
/// either direction, so a profile can turn the note off on a host that writes
/// it and on, while leaving the host's template in place.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRecoveryNote {
    /// `off` | `prefill` | `submit`; absent ⇒ the host configuration's mode.
    #[serde(default)]
    mode: Option<String>,
    /// Note template with `${…}` variables; absent ⇒ the host's template.
    #[serde(default)]
    template: Option<String>,
}

/// A profile's crash-recovery note override, resolved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RecoveryNoteOverride {
    /// Mode the profile sets; `None` ⇒ the host configuration's mode.
    pub mode: Option<pohunek_service_config::RecoveryNoteMode>,
    /// Template the profile sets; `None` ⇒ the host's template.
    pub template: Option<String>,
}

/// A profile env value. Deserializing a non-string fails with a fixed message
/// instead of serde's default, which echoes the offending value.
#[derive(Clone)]
struct EnvValue(String);

impl std::fmt::Debug for EnvValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EnvValue(<redacted>)")
    }
}

impl<'de> Deserialize<'de> for EnvValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct StringOnly;

        impl<'de> serde::de::Visitor<'de> for StringOnly {
            type Value = EnvValue;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a string")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<EnvValue, E> {
                Ok(EnvValue(v.to_owned()))
            }

            fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<EnvValue, E> {
                Err(E::custom("environment values must be strings"))
            }

            fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<EnvValue, E> {
                Err(E::custom("environment values must be strings"))
            }

            fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<EnvValue, E> {
                Err(E::custom("environment values must be strings"))
            }

            fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<EnvValue, E> {
                Err(E::custom("environment values must be strings"))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, _: A) -> Result<EnvValue, A::Error> {
                Err(serde::de::Error::custom(
                    "environment values must be strings",
                ))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(self, _: A) -> Result<EnvValue, A::Error> {
                Err(serde::de::Error::custom(
                    "environment values must be strings",
                ))
            }
        }

        deserializer.deserialize_any(StringOnly)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawInputRules {
    #[serde(default)]
    bracketed_paste: Option<bool>,
    #[serde(default)]
    submit_delay_ms: Option<u64>,
}

/// A `[resume]` table: either `resumable = false` (no native recovery) or a
/// complete native-session launch spec. A spec is never merged with the base
/// kind's argv.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawResume {
    /// `false` disables native recovery; absent or `true` requires a spec.
    #[serde(default)]
    resumable: Option<bool>,
    /// `id` | `path`: the kind of native reference the resume consumes.
    #[serde(default)]
    reference_kind: Option<String>,
    /// Resume argv template with exactly one whole-token `{reference}`.
    #[serde(default)]
    args: Option<Vec<String>>,
    /// Fork argv template of a profile written for an earlier release; read,
    /// warned about and dropped.
    #[serde(default)]
    fork_args: Option<serde::de::IgnoredAny>,
}

/// Host-profile launch overrides. Present on a [`ResolvedAgent`] only when a
/// profile file backed the name; a bare base kind carries `None` and launches
/// exactly as the compiled base adapter.
///
/// Not `PartialEq`/`Eq`: `manifest` holds a compiled `regex::Regex`, which has no
/// meaningful structural equality. Tests assert on individual fields instead.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedProfile {
    /// Launch program (resolved on PATH at launch, like a base kind's program).
    pub program: String,
    /// Launch args: the profile's `args`, then the args of each selected
    /// option choice in option-id order.
    pub args: Vec<String>,
    /// PTY env from the profile's `[env]` table, with every `POHUNEK_`-prefixed
    /// key already stripped, followed by the env of each selected option
    /// choice. Secret-bearing: its `Debug` form is redacted and it never
    /// reaches the store.
    pub env: LaunchEnv,
    /// Names of the secret variables every launch of this profile must fill,
    /// sorted. Empty ⇒ the profile takes no secret variables.
    pub secret_env: Vec<String>,
    /// Input-rules override; `None` ⇒ inherit the base kind's rules.
    pub input_rules: Option<InputRules>,
    /// Resolved native-session launch spec; `None` ⇒ not resumable. Authoritative for a profile (does NOT fall back to the base kind
    /// when `None`).
    pub native: Option<NativeSessionLaunch>,
    /// Parsed detection-manifest override; `None` ⇒ inherit the base kind's manifest.
    pub manifest: Option<Manifest>,
    /// File stem of the detection-manifest override, as the profile names it.
    pub manifest_name: Option<String>,
    /// Human label from the profile's `display_name` key; `None` ⇒ show the name.
    pub display_name: Option<String>,
    /// Picker audience from the profile's `audience` key; absent means owner.
    pub audience: Option<protocol::ProfileAudience>,
    /// Crash-recovery note override; every key it does not set inherits the
    /// host configuration.
    pub recovery_note: RecoveryNoteOverride,
    /// The options the profile declares, in id order.
    pub options: Vec<options::DeclaredOption>,
    /// Every declared option with the choice this resolution took, defaults
    /// included; empty for a profile without options.
    pub selected: BTreeMap<String, String>,
    /// Digest of the profile's launch inputs, selected choices included; the
    /// source of its revision.
    pub inputs: ProfileInputs,
    /// The parent of a preset; `None` for a full profile.
    pub preset: Option<PresetOf>,
}

/// The resolution of an agent NAME on this host: its base kind plus optional
/// host-profile overrides. Not `PartialEq`/`Eq` (see [`ResolvedProfile`]).
#[derive(Debug, Clone)]
pub(crate) struct ResolvedAgent {
    /// The resolved agent name (a profile name, or a bare base-kind name).
    pub name: String,
    /// The base kind this resolves to (drives detection/resume/handshake env).
    pub base: RuntimeId,
    /// The definition of the base runtime.
    pub definition: Arc<RuntimeDefinition>,
    /// Host-profile overrides; `None` for a bare base kind.
    pub profile: Option<ResolvedProfile>,
}

impl ResolvedAgent {
    /// Return the effective native-session launch spec for this resolved agent.
    #[must_use]
    pub(crate) fn native_launch(&self) -> Option<NativeSessionLaunch> {
        self.profile.as_ref().map_or_else(
            || self.definition.native().cloned(),
            |profile| profile.native.clone(),
        )
    }

    /// Matches the secret variables of a launch against the slots of the
    /// profile this agent resolved from, and returns the pairs to add to the
    /// launch environment in slot order.
    ///
    /// Only a declared slot may be filled and every declared slot must be:
    /// a launch that cannot supply the profile's credential must not fall back
    /// to whatever the agent finds on the host. A slot the runtime's own
    /// `config_home` variable or `[launch_env]` already names cannot be filled,
    /// because a caller would redirect the agent's home or flip its behaviour
    /// flags. Errors name neither a variable nor a value.
    ///
    /// # Errors
    ///
    /// `secret_env_not_declared` for a request that fills an undeclared or
    /// unfillable name (a bare runtime and a slot-less profile declare none),
    /// `secret_env_missing` for a declared slot the launch leaves unfilled.
    pub(crate) fn bind_secret_env(
        &self,
        provided: protocol::SessionSecretEnv,
    ) -> Result<Vec<(String, String)>, ProtocolError> {
        let slots = self
            .profile
            .as_ref()
            .map_or(&[][..], |profile| profile.secret_env.as_slice());
        let config_home = self.definition.config_home().map(ConfigHome::env);
        let launch_env = self.definition.launch_env();
        let fillable = |name: &str| {
            slots.iter().any(|slot| slot == name)
                && config_home != Some(name)
                && !launch_env.iter().any(|(key, _)| key == name)
        };
        if provided.names().any(|name| !fillable(name)) {
            return Err(ProtocolError::secret_env_not_declared());
        }
        let mut entries: std::collections::BTreeMap<String, String> =
            provided.into_entries().into_iter().collect();
        let mut bound = Vec::with_capacity(slots.len());
        for slot in slots {
            match entries.remove(slot) {
                Some(value) => bound.push((slot.clone(), value)),
                None => return Err(ProtocolError::secret_env_missing()),
            }
        }
        Ok(bound)
    }

    /// Every option of the profile this agent resolved from with the choice
    /// the resolution took, defaults included; empty for a bare runtime.
    #[must_use]
    pub(crate) fn agent_options(&self) -> BTreeMap<String, String> {
        self.profile
            .as_ref()
            .map(|profile| profile.selected.clone())
            .unwrap_or_default()
    }

    /// Checks the `min_runtime` floor of every option choice this resolution
    /// took against the release `version` the launch probe read; a bare
    /// runtime has no options.
    ///
    /// # Errors
    ///
    /// `agent_option_choice_unavailable` for a selected choice whose floor
    /// the runtime does not meet, or whose runtime reports no version.
    pub(crate) fn check_option_floors(
        &self,
        version: Option<&package::version_probe::ProbeVersion>,
    ) -> Result<(), ProtocolError> {
        self.profile.as_ref().map_or(Ok(()), |profile| {
            options::check_floors(&profile.options, &profile.selected, version)
        })
    }

    /// The launch inputs of the host profile this agent resolved from; `None`
    /// for a bare runtime.
    #[must_use]
    pub(crate) fn profile_inputs(&self) -> Option<&ProfileInputs> {
        self.profile.as_ref().map(|profile| &profile.inputs)
    }

    /// What a launch of this agent spawns: the configured shell command for a
    /// bare host-shell runtime, else [`Self::program`]. A profile over the
    /// shell spawns its own program, which defaults to the login shell.
    #[must_use]
    pub(crate) fn spawn(&self) -> Spawn<'_> {
        if self.profile.is_none()
            && matches!(self.definition.program(), LaunchProgram::HostShell(_))
        {
            Spawn::HostShell
        } else {
            Spawn::Program(self.program())
        }
    }

    /// The program the agent launches: the profile's, else the base runtime's.
    #[must_use]
    pub(crate) fn program(&self) -> &str {
        self.profile.as_ref().map_or_else(
            || self.definition.program().as_str(),
            |profile| profile.program.as_str(),
        )
    }

    /// The input readiness a launch of this agent waits for: the base
    /// runtime's, as far as the profile's override manifest can report it.
    #[must_use]
    pub(crate) fn input_readiness(&self) -> InputReadiness {
        let declared = self.definition.input_readiness();
        match self.override_manifest() {
            Some(manifest) => declared.for_manifest(manifest),
            None => declared,
        }
    }

    /// Whether the profile's override manifest keeps this agent from the
    /// screen readiness its base runtime declares.
    ///
    /// Such a profile launches with bracketed-paste readiness, the behaviour
    /// before runtimes could declare `input.ready`; doctor reports it so the
    /// owner can add the missing rule.
    #[must_use]
    pub(crate) fn override_lacks_screen_readiness(&self) -> bool {
        self.definition.input_readiness() == InputReadiness::ScreenIdle
            && self.input_readiness() != InputReadiness::ScreenIdle
    }

    /// The name of the profile's detection-manifest override, when it has one.
    pub(crate) fn override_manifest_name(&self) -> Option<&str> {
        self.profile
            .as_ref()
            .and_then(|profile| profile.manifest_name.as_deref())
    }

    fn override_manifest(&self) -> Option<&Manifest> {
        self.profile
            .as_ref()
            .and_then(|profile| profile.manifest.as_ref())
    }

    /// The launch arguments frozen into the resume snapshot: the profile's,
    /// else the base descriptor's fixed arguments (never the host shell
    /// command's, which is not part of the runtime).
    #[must_use]
    pub(crate) fn snapshot_args(&self) -> Vec<String> {
        self.profile.as_ref().map_or_else(
            || self.definition.default_args().to_vec(),
            |profile| profile.args.clone(),
        )
    }
}

type DoctorProfileResult = (String, Result<ResolvedAgent, DoctorProfileError>);

pub(crate) type DoctorManifestResult = (String, bool, Result<bool, DoctorManifestError>);

#[derive(Debug, Clone, Copy)]
pub(crate) enum DoctorProfileError {
    Invalid,
    RuntimeUnavailable,
}

#[derive(Debug, Clone)]
pub(crate) enum DoctorManifestError {
    /// The override is missing or does not parse; `detail` is the bounded
    /// diagnostic.
    Invalid { detail: String },
}

/// The package pin a host profile carries, as [`ProfileRegistry::profile_pin`]
/// reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProfilePin {
    /// No host profile of that name exists.
    Absent,
    /// The profile carries no `package` and `digest` keys.
    Unpinned,
    /// The profile is pinned to this package digest.
    Pinned(Pin),
}

/// Loads + resolves host agent profiles from `<config_dir>/agents`.
///
/// Resolution is on demand (per `session.new`), but the **owner-only security gate**
/// (C.5) runs once at construction: the whole `agents/` tree (the dir itself **and**
/// `agents/manifests/`) must be owned by the daemon user and not group/world-writable,
/// or the entire host-profile layer is disabled fail-closed (a stored `None` dir).
/// Each resolved profile/manifest file is additionally canonicalize-and-contain
/// checked at load to defeat a symlink that escapes the tree.
#[derive(Debug, Clone, Default)]
pub(crate) struct ProfileRegistry {
    /// The `agents/` directory, or `None` when the host-config layer is disabled
    /// (unconfigured, absent, or failing the owner-only gate).
    dir: Option<PathBuf>,
    /// Original path, retained to report when the owner-only gate rejected it.
    configured_dir: Option<PathBuf>,
    /// Resolves the base runtime a name or profile extends.
    runtimes: RuntimeHost,
    /// Host-local key that turns profile launch inputs into revisions.
    revision_keys: Arc<RevisionKeys>,
    /// Profile texts a planned release step writes, by profile name. A recovery
    /// judgement reads them in place of the files, as resume reads the files
    /// after the step.
    planned: Arc<HashMap<String, String>>,
}

impl ProfileRegistry {
    /// A registry over the built-in runtimes with the host's login shell.
    #[cfg(test)]
    pub(crate) fn new(dir: Option<PathBuf>) -> Self {
        Self::with_runtimes(dir, RuntimeHost::default())
    }

    /// The runtime host this registry resolves base runtimes from.
    pub(crate) fn runtimes(&self) -> &RuntimeHost {
        &self.runtimes
    }

    /// Return configured profiles, including entries omitted by normal enumeration.
    pub(crate) fn doctor_profiles(&self) -> Result<Vec<DoctorProfileResult>, &'static str> {
        let Some(configured_dir) = &self.configured_dir else {
            return Ok(Vec::new());
        };
        if self.dir.is_none() {
            return Err("the configured agents directory is not owner-secure");
        }
        let entries = match std::fs::read_dir(configured_dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(_error) => return Err("the configured agents directory cannot be listed"),
        };
        // Reject oversized directories before resolving profiles whose results would be discarded.
        let mut paths = Vec::new();
        let mut scanned = 0_usize;
        for entry in entries {
            scanned += 1;
            if scanned > MAX_SCANNED_PROFILES {
                return Err("the configured agents directory has too many entries to inspect");
            }
            let entry =
                entry.map_err(|_error| "the configured agents directory cannot be listed")?;
            paths.push(entry.path());
        }
        let mut profiles = Vec::new();
        for path in paths {
            if path.extension().and_then(|ext| ext.to_str()) != Some("toml") {
                continue;
            }
            let Some(name) = path.file_stem().and_then(|stem| stem.to_str()) else {
                profiles.push(("invalid-name".to_owned(), Err(DoctorProfileError::Invalid)));
                continue;
            };
            let result = if let Some(dir) = &self.dir {
                read_profile_text(dir, name, &path)
                    .map_err(|_error| DoctorProfileError::Invalid)
                    .and_then(|_| {
                        self.resolve_agent(name)
                            .map_err(|error| match error.code.as_str() {
                                "runtime_not_installed" | "runtime_incompatible" => {
                                    DoctorProfileError::RuntimeUnavailable
                                }
                                _ => DoctorProfileError::Invalid,
                            })
                    })
            } else {
                Err(DoctorProfileError::Invalid)
            };
            profiles.push((name.to_owned(), result));
        }
        profiles.sort_by(|left, right| left.0.cmp(&right.0));
        Ok(profiles)
    }

    /// Inspect host manifest overrides with the launch-equivalent resolver.
    pub(crate) fn doctor_manifest_overrides(
        &self,
    ) -> Result<Vec<DoctorManifestResult>, &'static str> {
        let Some(configured_dir) = &self.configured_dir else {
            return Ok(Vec::new());
        };
        let Some(dir) = &self.dir else {
            return Err("the configured agents directory is not owner-secure");
        };
        let profiles = scanned_profile_files(configured_dir)
            .map_err(|_error| "configured agent profiles cannot be inspected")?;
        let mut referenced = HashSet::new();
        for (name, path) in profiles {
            let Ok(content) = read_profile_text(dir, &name, &path) else {
                continue;
            };
            let Ok(profile) = toml::from_str::<RawProfile>(&content) else {
                continue;
            };
            if let Some(manifest) = profile.manifest {
                referenced.insert(manifest);
            }
        }

        let manifest_dir = dir.join("manifests");
        let overrides = scanned_manifest_candidates(&manifest_dir)
            .map_err(|_error| "configured detection manifests cannot be inspected")?;
        let present: HashSet<String> = overrides.iter().filter_map(Clone::clone).collect();
        let mut results = Vec::new();
        for candidate in overrides {
            let Some(name) = candidate else {
                results.push((
                    "invalid-name".to_owned(),
                    false,
                    Err(DoctorManifestError::Invalid {
                        detail: "the file name is not a valid manifest name".to_owned(),
                    }),
                ));
                continue;
            };
            let is_referenced = referenced.remove(&name);
            let result = doctor_manifest(&name, dir, &name);
            results.push((name, is_referenced, result));
        }
        for name in referenced.difference(&present) {
            let result = doctor_manifest(name, dir, name);
            results.push((name.clone(), true, result));
        }
        results.sort_by(|left, right| left.0.cmp(&right.0));
        Ok(results)
    }

    pub(crate) fn with_runtimes(dir: Option<PathBuf>, runtimes: RuntimeHost) -> Self {
        // C.5: gate the whole tree once at boot. An insecure `agents/` OR
        // `agents/manifests/` disables every host profile (fail-closed) — a
        // world-writable manifests dir means no manifest can be trusted, so no
        // profile may load. An absent dir is not "insecure" (there are simply no
        // profiles); the gate only rejects a present-but-unsafe dir.
        let configured_dir = dir.clone();
        let dir = dir.filter(|dir| {
            let manifests = dir.join("manifests");
            let secure = dir_is_owner_secure(dir) && dir_is_owner_secure(&manifests);
            if !secure {
                warn!(
                    dir = %dir.display(),
                    "agent profiles directory is not owner-secure (wrong owner or group/world-writable); ignoring all host agent profiles"
                );
            }
            secure
        });
        Self {
            dir,
            configured_dir,
            runtimes,
            revision_keys: Arc::default(),
            planned: Arc::default(),
        }
    }

    /// Reads `texts`, the profile files a planned release step rewrites, in
    /// place of the files on disk when a session's recovery is resolved.
    #[must_use]
    pub(crate) fn with_planned_texts(
        mut self,
        texts: impl IntoIterator<Item = (String, String)>,
    ) -> Self {
        self.planned = Arc::new(texts.into_iter().collect());
        self
    }

    /// The text of the profile `name` at `path`: the planned text when the
    /// planned release step rewrites it, else the file.
    fn profile_text(&self, dir: &Path, name: &str, path: &Path) -> Result<String, ProtocolError> {
        match self.planned.get(name) {
            Some(text) => Ok(text.clone()),
            None => read_profile_text(dir, name, path),
        }
    }

    /// Keys profile revisions with a secret kept in the host-state directory
    /// `state_dir`. Without one, revisions are unavailable (typed error).
    #[must_use]
    pub(crate) fn with_revision_state_dir(mut self, state_dir: Option<PathBuf>) -> Self {
        self.revision_keys = Arc::new(RevisionKeys::new(state_dir));
        self
    }

    /// Reads the revisions of `state_dir`'s key without creating it: a missing
    /// key is an unavailable revision, so a judgement that only reads keeps the
    /// host state unchanged.
    #[must_use]
    pub(crate) fn with_read_only_revision_state_dir(mut self, state_dir: Option<PathBuf>) -> Self {
        self.revision_keys = Arc::new(RevisionKeys::read_only(state_dir));
        self
    }

    /// The revision keys of this host.
    pub(crate) fn revision_keys(&self) -> &RevisionKeys {
        &self.revision_keys
    }

    /// The revision of the host profile `agent` resolved from, or `None` for a
    /// bare runtime.
    ///
    /// # Errors
    ///
    /// Returns `agent_profile_revision_unavailable` when the host's revision
    /// key cannot be read or created.
    pub(crate) fn revision_of(
        &self,
        agent: &ResolvedAgent,
    ) -> Result<Option<super::host::ProfileRevision>, ProtocolError> {
        agent
            .profile_inputs()
            .map(|inputs| self.revision_keys.revision(inputs))
            .transpose()
    }

    /// Whether the profile `name`, read as it is now, has the revision `frozen`
    /// once its launch inputs are digested as a session frozen with the
    /// built-in pin `stored` launched them.
    ///
    /// The pin keys are removed from the text, the manifest is read as a launch
    /// reads it, and `stored`, `program` and `args` stand in for the binding and
    /// launch of the base runtime. The option choices are the session's
    /// recorded `selected` ids, every other option taking its default. A pin
    /// the profile carries must name the package `served` that now serves the
    /// runtime, or the revision does not match. For a preset the parent's
    /// text is read, and the preset's part joins the revision as a launch
    /// adds it.
    ///
    /// # Errors
    ///
    /// Returns the profile read errors, `agent_profile_not_found` without a
    /// profile directory, `agent_option_choice_missing` for a recorded choice
    /// the profile no longer declares and `agent_profile_revision_unavailable`
    /// when the revision key cannot be read.
    pub(crate) fn frozen_builtin_matches(
        &self,
        name: &str,
        stored: &LaunchBinding,
        launch: (&str, &[String]),
        served: (&PackageId, &PackageDigest),
        selected: &BTreeMap<String, String>,
        frozen: &ProfileRevision,
    ) -> Result<bool, ProtocolError> {
        let dir = self
            .dir
            .as_deref()
            .ok_or_else(|| agent_profile_not_found(name))?;
        let source = preset::launch_source(self, dir, name)?;
        let (name, raw) = (source.name.as_str(), &source.raw);
        let pin = parse_package_pin(name, raw.package.as_deref(), raw.digest.as_deref())?;
        if let Some(pin) = pin {
            if pin.package != *served.0 || pin.digest != *served.1 {
                return Ok(false);
            }
        }
        let stripped =
            bind::without_pin(&source.content).map_err(|detail| invalid_profile(name, &detail))?;
        let manifest = resolve_manifest(name, dir, raw.manifest.as_deref())?;
        let binding_json = serde_json::to_vec(stored)
            .map_err(|err| invalid_profile(name, &format!("launch binding: {err}")))?;
        let selection = options::select(name, &raw.options, OptionRequest::Recorded(selected))?;
        // Labels are presentation only: the frozen check compares the launch
        // inputs, so the label keys leave with the pin keys.
        let revision_content = launch_revision_text(
            name,
            &stripped,
            &selection.revision(),
            source.preset.as_ref(),
        )?;
        let inputs = ProfileInputs::of(
            &revision_content,
            manifest.as_ref().map(|source| source.text.as_str()),
            &binding_json,
            launch.0,
            launch.1,
        )?;
        self.revision_keys().matches(&inputs, frozen)
    }

    /// Whether the profile `name`, read as it is now, has the revision `frozen`
    /// once its pin is the package pin `launched` it had when the session froze
    /// the package binding `stored`.
    ///
    /// A release step that moves the profile to a newer version of its package
    /// changes only the pin keys, so the text with `launched` put back, the
    /// manifest read as a launch reads it, `stored`, `program` and `args` digest
    /// to the frozen revision exactly when nothing else changed. The option
    /// choices are the session's recorded `selected` ids, every other option
    /// taking its default. The profile must pin `served`, the package that
    /// now serves the session. For a preset the parent's text and pin are
    /// read, and the preset's part joins the revision as a launch adds it.
    ///
    /// # Errors
    ///
    /// Returns the profile read errors, `agent_profile_not_found` without a
    /// profile directory, `agent_option_choice_missing` for a recorded choice
    /// the profile no longer declares and `agent_profile_revision_unavailable`
    /// when the revision key cannot be read.
    pub(crate) fn frozen_package_matches(
        &self,
        name: &str,
        stored: &LaunchBinding,
        launch: (&str, &[String]),
        pins: (&Pin, &Pin),
        selected: &BTreeMap<String, String>,
        frozen: &ProfileRevision,
    ) -> Result<bool, ProtocolError> {
        let (launched, served) = pins;
        let dir = self
            .dir
            .as_deref()
            .ok_or_else(|| agent_profile_not_found(name))?;
        let source = preset::launch_source(self, dir, name)?;
        let (name, raw) = (source.name.as_str(), &source.raw);
        let pin = parse_package_pin(name, raw.package.as_deref(), raw.digest.as_deref())?;
        if !pin.is_some_and(|pin| pin.package == served.package && pin.digest == served.digest) {
            return Ok(false);
        }
        let at_launch = apply_pin(&source.content, launched)
            .map_err(|detail| invalid_profile(name, &detail))?;
        let manifest = resolve_manifest(name, dir, raw.manifest.as_deref())?;
        let binding_json = serde_json::to_vec(stored)
            .map_err(|err| invalid_profile(name, &format!("launch binding: {err}")))?;
        let selection = options::select(name, &raw.options, OptionRequest::Recorded(selected))?;
        // Labels are presentation only: the frozen check compares the launch
        // inputs, so the label keys leave with the pin keys.
        let revision_content = launch_revision_text(
            name,
            &at_launch,
            &selection.revision(),
            source.preset.as_ref(),
        )?;
        let inputs = ProfileInputs::of(
            &revision_content,
            manifest.as_ref().map(|source| source.text.as_str()),
            &binding_json,
            launch.0,
            launch.1,
        )?;
        self.revision_keys().matches(&inputs, frozen)
    }

    /// The package pin of the host profile `name`; for a preset, the pin of
    /// its parent, from which its sessions launch.
    ///
    /// # Errors
    ///
    /// Returns the profile read and parse errors, and for a preset those of
    /// its parent.
    pub(crate) fn profile_pin(&self, name: &str) -> Result<ProfilePin, ProtocolError> {
        let Some(dir) = self.dir.as_deref() else {
            return Ok(ProfilePin::Absent);
        };
        let path = dir.join(format!("{name}.toml"));
        if !self.planned.contains_key(name) && !path.is_file() {
            return Ok(ProfilePin::Absent);
        }
        // A preset carries no pin: its sessions launch from its parent's.
        let source = preset::launch_source(self, dir, name)?;
        let raw = &source.raw;
        let pin = parse_package_pin(&source.name, raw.package.as_deref(), raw.digest.as_deref())?;
        Ok(pin.map_or(ProfilePin::Unpinned, |pin| {
            ProfilePin::Pinned(Pin {
                package: pin.package,
                digest: pin.digest,
            })
        }))
    }

    /// Resolve an agent name (4-step chain, fail-closed):
    /// 1. A.2.1 single-segment charset guard (`invalid_name`).
    /// 2. `<dir>/<name>.toml` exists → that profile.
    /// 3. `name` is an installed runtime id → the bare base runtime.
    /// 4. else → `agent_profile_not_found` (no silent fallback).
    ///
    /// Every option of a profile takes its default.
    pub(crate) fn resolve_agent(&self, name: &str) -> Result<ResolvedAgent, ProtocolError> {
        self.resolve_agent_with(name, OptionRequest::Defaults)
    }

    /// [`Self::resolve_agent`] with the option choices `request` selects.
    ///
    /// # Errors
    ///
    /// The errors of [`Self::resolve_agent`] and the selection errors of
    /// [`OptionRequest`]: a bare runtime declares no options.
    pub(crate) fn resolve_agent_with(
        &self,
        name: &str,
        request: OptionRequest<'_>,
    ) -> Result<ResolvedAgent, ProtocolError> {
        self.resolve_agent_against(name, None, request)
    }

    /// [`Self::resolve_agent`] for a session recovering from a pinned
    /// definition: a profile whose base is that definition's runtime builds on
    /// `pinned` instead of whatever the registry serves now, so an unchanged
    /// profile keeps resolving after its package is disabled or another
    /// version is selected. The profile file is validated as usual.
    pub(crate) fn resolve_agent_pinned(
        &self,
        name: &str,
        pinned: &Arc<RuntimeDefinition>,
    ) -> Result<ResolvedAgent, ProtocolError> {
        self.resolve_agent_pinned_with(name, pinned, OptionRequest::Defaults)
    }

    /// [`Self::resolve_agent_pinned`] with the option choices `request`
    /// selects.
    ///
    /// # Errors
    ///
    /// The errors of [`Self::resolve_agent_with`].
    pub(crate) fn resolve_agent_pinned_with(
        &self,
        name: &str,
        pinned: &Arc<RuntimeDefinition>,
        request: OptionRequest<'_>,
    ) -> Result<ResolvedAgent, ProtocolError> {
        self.resolve_agent_against(name, Some(pinned), request)
    }

    fn resolve_agent_against(
        &self,
        name: &str,
        pinned: Option<&Arc<RuntimeDefinition>>,
        request: OptionRequest<'_>,
    ) -> Result<ResolvedAgent, ProtocolError> {
        validate_name("agent", name)?;
        if let Some(dir) = &self.dir {
            let path = dir.join(format!("{name}.toml"));
            if self.planned.contains_key(name) || path.is_file() {
                let content = self.profile_text(dir, name, &path)?;
                return self.resolve_text(dir, name, &content, pinned, request);
            }
        }
        if let Some(definition) = RuntimeId::parse(name)
            .ok()
            .and_then(|runtime_id| match pinned {
                Some(definition) if *definition.runtime_id() == runtime_id => {
                    Some(Arc::clone(definition))
                }
                _ => self.runtimes.resolve_id(&runtime_id).ok(),
            })
        {
            // A bare runtime declares no options.
            options::select(name, &BTreeMap::new(), request)?;
            return Ok(ResolvedAgent {
                name: name.to_owned(),
                base: definition.runtime_id().clone(),
                definition,
                profile: None,
            });
        }
        // `name` is neither a profile nor a served runtime; an official alias
        // is served only by its package, which the hint names.
        Err(match RuntimeId::parse(name) {
            Ok(runtime_id) if is_reserved(&runtime_id) => {
                official_runtime_not_installed(&runtime_id)
            }
            _ => agent_profile_not_found(name),
        })
    }

    /// Enumerate the resolvable host profiles, for `host.inspect`. Lists every
    /// `<dir>/<name>.toml` that resolves cleanly; a malformed, non-contained, or
    /// badly-named file is skipped with a warning so one bad profile never hides
    /// the rest. Sorted by name for a deterministic listing.
    pub(crate) fn enumerate(&self) -> Vec<ResolvedAgent> {
        let Some(dir) = &self.dir else {
            return Vec::new();
        };
        let mut resolved = Vec::new();
        for (stem, _path) in profile_files(dir) {
            match self.resolve_agent(&stem) {
                Ok(agent) if agent.profile.is_some() => resolved.push(agent),
                Ok(_) => {}
                Err(err) => {
                    warn!(profile = %stem, error = %err, "skipping unresolvable agent profile during enumeration");
                }
            }
        }
        resolved.sort_by(|a, b| a.name.cmp(&b.name));
        resolved
    }

    /// The profiles that bind a package version the host cannot serve now:
    /// the digest is not installed, or its root fails verification, and the
    /// presets of such a profile. They are listed so `host.inspect` reports
    /// them unavailable instead of hiding them. Sorted by name.
    pub(crate) fn unavailable_pinned(&self) -> Vec<UnavailableProfile> {
        let Some(dir) = &self.dir else {
            return Vec::new();
        };
        let mut unavailable = Vec::new();
        for (stem, path) in profile_files(dir) {
            let base = match read_binding(dir, &stem, &path) {
                Ok(Some(binding)) => binding.base,
                // A preset launches from its parent's pin.
                Ok(None) => preset::launch_source(self, dir, &stem)
                    .ok()
                    .filter(|source| source.preset.is_some() && source.raw.digest.is_some())
                    .and_then(|source| RuntimeId::parse(&source.raw.base).ok()),
                Err(_error) => None,
            };
            let Some(base) = base else {
                continue;
            };
            let refused = matches!(
                self.resolve_agent(&stem),
                Err(ProtocolError { ref code, .. })
                    if code == "runtime_not_installed" || code == "runtime_incompatible"
            );
            if refused {
                unavailable.push(UnavailableProfile { name: stem, base });
            }
        }
        unavailable.sort_by(|a, b| a.name.cmp(&b.name));
        unavailable
    }

    /// Checks that the profile `name` with file text `content` would launch
    /// from `definition`, through the same resolution a launch applies.
    ///
    /// # Errors
    ///
    /// Returns the `invalid_profile` (or runtime) error a launch would return
    /// for that text.
    pub(crate) fn validate_candidate(
        &self,
        name: &str,
        content: &str,
        definition: &Arc<RuntimeDefinition>,
    ) -> Result<(), ProtocolError> {
        self.resolve_candidate(name, content, definition)
            .map(|_agent| ())
    }

    /// Validates a candidate over the built-in `shell` base, which no package
    /// definition serves, through the same resolution a launch applies.
    ///
    /// # Errors
    ///
    /// Returns the `invalid_profile` (or runtime) error a launch would return
    /// for that text.
    pub(crate) fn validate_builtin_candidate(
        &self,
        name: &str,
        content: &str,
    ) -> Result<(), ProtocolError> {
        let dir = self
            .dir
            .as_deref()
            .ok_or_else(|| invalid_profile(name, "the agents directory is not available"))?;
        self.resolve_text(dir, name, content, None, OptionRequest::Defaults)
            .map(|_agent| ())
    }

    /// Resolves the candidate preset `name` with file text `content` through
    /// the resolution a launch applies, and returns the agent its launch
    /// would use: the parent with the preset's choices.
    ///
    /// # Errors
    ///
    /// Returns the `invalid_profile` (or runtime) error a launch would return
    /// for that text, and `invalid_profile` for a text that is no preset.
    pub(crate) fn resolve_preset_candidate(
        &self,
        name: &str,
        content: &str,
    ) -> Result<ResolvedAgent, ProtocolError> {
        let dir = self
            .dir
            .as_deref()
            .ok_or_else(|| invalid_profile(name, "the agents directory is not available"))?;
        let agent = self.resolve_text(dir, name, content, None, OptionRequest::Defaults)?;
        if agent
            .profile
            .as_ref()
            .is_none_or(|profile| profile.preset.is_none())
        {
            return Err(invalid_profile(name, "the text is not a preset"));
        }
        Ok(agent)
    }

    /// Resolves the profile `name` with file text `content` over `definition`,
    /// the way [`Self::validate_candidate`] does, and returns the agent a launch
    /// of that text would use.
    pub(crate) fn resolve_candidate(
        &self,
        name: &str,
        content: &str,
        definition: &Arc<RuntimeDefinition>,
    ) -> Result<ResolvedAgent, ProtocolError> {
        let dir = self
            .dir
            .as_deref()
            .ok_or_else(|| invalid_profile(name, "the agents directory is not available"))?;
        self.resolve_text(
            dir,
            name,
            content,
            Some(definition),
            OptionRequest::Defaults,
        )
    }

    /// Every `*.toml` of the agents directory with its text, read through the
    /// containment and owner-security checks of a load. A file that fails them
    /// carries its error instead of text, so one file never hides the others.
    ///
    /// # Errors
    ///
    /// Returns the listing error of the agents directory.
    pub(crate) fn scanned_texts(
        &self,
    ) -> std::io::Result<Vec<(String, Result<String, ProtocolError>)>> {
        let Some(dir) = &self.dir else {
            return Ok(Vec::new());
        };
        Ok(scanned_profile_files(dir)?
            .into_iter()
            .map(|(stem, path)| {
                let text = read_profile_text(dir, &stem, &path);
                (stem, text)
            })
            .collect())
    }

    /// The package digests that host profiles pin.
    ///
    /// Every `*.toml` of the agents directory is read through the same
    /// containment and owner-security checks as a profile load, and only its
    /// `package`/`digest` keys are parsed. A file that fails a check or does
    /// not parse pins nothing and logs a warning, so one broken profile never
    /// blocks the lifecycle of another package.
    ///
    /// # Errors
    ///
    /// Returns an error when the agents directory holds more than
    /// [`MAX_SCANNED_PROFILES`] entries or cannot be listed: the scan runs
    /// under the package lifecycle authority, and an unbounded or unreadable
    /// listing must refuse the change rather than be assumed to pin nothing.
    pub(crate) fn pinned_digests(&self) -> std::io::Result<RetainedDigests> {
        self.pinned_digests_excluding(None)
    }

    /// [`Self::pinned_digests`] without the pin of the profile named `skip`,
    /// for a change that replaces that pin.
    ///
    /// # Errors
    ///
    /// The errors of [`Self::pinned_digests`].
    pub(crate) fn pinned_digests_excluding(
        &self,
        skip: Option<&str>,
    ) -> std::io::Result<RetainedDigests> {
        let mut pinned = RetainedDigests::new();
        for (_name, digest) in self.pinning_profiles(skip)? {
            pinned.insert(digest);
        }
        Ok(pinned)
    }

    /// The host profiles that pin a package digest, by name, read by the scan
    /// of [`Self::pinned_digests`] and without the profile named `skip`.
    ///
    /// # Errors
    ///
    /// The errors of [`Self::pinned_digests`].
    pub(crate) fn pinning_profiles(
        &self,
        skip: Option<&str>,
    ) -> std::io::Result<Vec<(String, PackageDigest)>> {
        let mut pinning = Vec::new();
        let Some(dir) = &self.dir else {
            return Ok(pinning);
        };
        for (stem, path) in scanned_profile_files(dir)? {
            if skip == Some(stem.as_str()) {
                continue;
            }
            match read_binding(dir, &stem, &path) {
                Ok(Some(binding)) => pinning.push((stem, binding.digest)),
                Ok(None) => {}
                Err(err) => {
                    warn!(profile = %stem, error = %err, "agent profile pins no package digest");
                }
            }
        }
        Ok(pinning)
    }
}

impl ProfileRegistry {
    /// The base and `[env]` of the host profile `name`, read without resolving
    /// its base runtime.
    ///
    /// It serves only the config home of a profile that does not resolve (a
    /// profile over a retired built-in nothing serves, an unpinned profile over
    /// a package-served alias, or one pinned to a version that is not
    /// installed) for the integration requests that address existing hooks:
    /// the directory its agent was told is still the declared home under the
    /// profile's environment.
    /// The file passes the containment and owner-security checks of a load;
    /// every `POHUNEK_`-prefixed key is dropped as a load drops it. `Ok(None)`
    /// when no profile file has that name.
    ///
    /// # Errors
    ///
    /// The `invalid_name` or `invalid_profile` error of a load for an unsafe,
    /// unreadable or malformed file, or one whose `base` is no runtime id.
    pub(crate) fn unresolved_base_env(
        &self,
        name: &str,
    ) -> Result<Option<(RuntimeId, ProfileEnv)>, ProtocolError> {
        validate_name("agent", name)?;
        let Some(dir) = &self.dir else {
            return Ok(None);
        };
        let path = dir.join(format!("{name}.toml"));
        if !path.is_file() {
            return Ok(None);
        }
        read_base_env(self, dir, name).map(Some)
    }

    /// [`Self::unresolved_base_env`] of every host profile whose `base` is
    /// `runtime_id`, sorted by name.
    ///
    /// A file that cannot be read or parsed names no base that can be trusted,
    /// so it is skipped with a warning, as [`Self::enumerate`] skips it.
    pub(crate) fn unresolved_profiles_on(
        &self,
        runtime_id: &RuntimeId,
    ) -> Vec<(String, ProfileEnv)> {
        let Some(dir) = &self.dir else {
            return Vec::new();
        };
        let mut found = Vec::new();
        for (stem, _path) in profile_files(dir) {
            match validate_name("agent", &stem).and_then(|()| read_base_env(self, dir, &stem)) {
                Ok((base, env)) if base == *runtime_id => found.push((stem, env)),
                Ok(_) => {}
                Err(err) => {
                    warn!(profile = %stem, error = %err, "skipping unreadable agent profile while listing the profiles of a runtime");
                }
            }
        }
        found.sort_by(|a, b| a.0.cmp(&b.0));
        found
    }
}

/// The `[env]` pairs of a host profile, every `POHUNEK_`-prefixed key dropped.
/// Secret-bearing: never logged or stored.
pub(crate) type ProfileEnv = Vec<(String, String)>;

/// Read the base and environment of the profile `name` in `dir`, under the
/// containment and owner-security checks of a profile load; a preset reads
/// its parent's, which its launches use.
///
/// The file is parsed as a load parses it (unknown keys refused) and its
/// `package`/`digest` pair and manifest override are validated as a load
/// validates them, so a file a launch would refuse as malformed is refused
/// here too instead of yielding a partial environment. The checks that need
/// the base runtime's definition (`[resume]`) are not applied: no definition
/// exists for a base nothing serves.
fn read_base_env(
    registry: &ProfileRegistry,
    dir: &Path,
    name: &str,
) -> Result<(RuntimeId, ProfileEnv), ProtocolError> {
    let source = preset::launch_source(registry, dir, name)?;
    let (name, raw) = (source.name.as_str(), *source.raw);
    let base = RuntimeId::parse(&raw.base)
        .map_err(|_error| invalid_profile(name, &format!("unknown base kind '{}'", raw.base)))?;
    parse_package_pin(name, raw.package.as_deref(), raw.digest.as_deref())?;
    resolve_manifest(name, dir, raw.manifest.as_deref())?;
    let env = raw
        .env
        .into_iter()
        .filter(|(key, _)| !key.starts_with("POHUNEK_"))
        .map(|(key, value)| (key, value.0))
        .collect();
    Ok((base, env))
}

/// A host profile whose pinned package version cannot be served right now.
#[derive(Debug, Clone)]
pub(crate) struct UnavailableProfile {
    /// The profile name.
    pub name: String,
    /// The base runtime the profile extends.
    pub base: RuntimeId,
}

/// The profile files of `dir`: `(stem, path)` of every regular `*.toml` file.
fn profile_files(dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("toml") || !path.is_file() {
                return None;
            }
            let stem = path.file_stem().and_then(|stem| stem.to_str())?.to_owned();
            Some((stem, path))
        })
        .collect()
}

/// Most directory entries the retention scan lists: 4096.
///
/// A host has a handful of profiles; the ceiling keeps the scan, which runs
/// under the package lifecycle authority, from walking an arbitrarily large
/// directory.
const MAX_SCANNED_PROFILES: usize = 4096;

/// The profile files of `dir` for the retention scan, listing at most
/// [`MAX_SCANNED_PROFILES`] entries, sorted by name: the directory order
/// depends on the filesystem, and the upgrade plan and report follow this one.
fn scanned_profile_files(dir: &Path) -> std::io::Result<Vec<(String, PathBuf)>> {
    let mut files = Vec::new();
    let mut seen = 0_usize;
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(files),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let path = entry?.path();
        seen += 1;
        if seen > MAX_SCANNED_PROFILES {
            return Err(std::io::Error::other(
                "the agents directory holds too many entries to scan",
            ));
        }
        if path.extension().and_then(|ext| ext.to_str()) != Some("toml") || !path.is_file() {
            continue;
        }
        if let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) {
            files.push((stem.to_owned(), path));
        }
    }
    files.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(files)
}

/// TOML manifest candidates for doctor, including entries the resolver rejects.
///
/// Unlike profile enumeration, diagnostics must see dangling links and
/// non-regular files so the resolver can report them as invalid. The scan keeps
/// the same entry bound and missing-directory behavior as profile scanning.
fn scanned_manifest_candidates(dir: &Path) -> std::io::Result<Vec<Option<String>>> {
    let mut candidates = Vec::new();
    let mut seen = 0_usize;
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(candidates),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let path = entry?.path();
        seen += 1;
        if seen > MAX_SCANNED_PROFILES {
            return Err(std::io::Error::other(
                "the agents directory holds too many entries to scan",
            ));
        }
        if path.extension().and_then(|ext| ext.to_str()) != Some("toml") {
            continue;
        }
        candidates.push(
            path.file_stem()
                .and_then(|stem| stem.to_str())
                .map(str::to_owned),
        );
    }
    Ok(candidates)
}

/// Largest profile file read, by a launch and by the retention scan alike: 1 MiB.
///
/// A profile is a few hundred bytes of launch settings; the ceiling is far
/// above any real one. The retention scan runs under the package lifecycle
/// authority, so a huge or endless file must not stall package mutations and
/// fresh launches, and a launch applies the same bound so the two always
/// agree on what a loadable profile is.
pub(crate) const MAX_PROFILE_BYTES: u64 = 1024 * 1024;

/// Reads the text of the profile file `path` of profile `name`.
///
/// This is the one acceptance rule for a profile file, shared by profile
/// loading and the retention scan so a profile that launches is always seen by
/// retention. The path must resolve inside the agents tree (a symlink that
/// stays inside is followed, one that escapes is refused), the file it resolves
/// to must be owner-secure, be a regular file and fit [`MAX_PROFILE_BYTES`].
/// The resolved file is opened without following a further link and without
/// blocking on a fifo or device swapped in after the check.
fn read_profile_text(dir: &Path, name: &str, path: &Path) -> Result<String, ProtocolError> {
    // Containment first: a symlinked `<name>.toml` that escapes the tree must be
    // rejected before its contents are read or exec'd (C.5).
    assert_contained(dir, path, name)?;
    if !file_is_owner_secure(path) {
        return Err(invalid_profile(
            name,
            "profile file is not owner-secure (wrong owner or group/world-writable)",
        ));
    }
    let resolved =
        std::fs::canonicalize(path).map_err(|error| invalid_profile(name, &error.to_string()))?;
    read_bounded_text(&resolved, MAX_PROFILE_BYTES).map_err(|failure| match failure {
        BoundedRead::Io(error) => invalid_profile(name, &error.to_string()),
        BoundedRead::NotRegular => invalid_profile(name, "profile file is not a regular file"),
        BoundedRead::TooLarge => invalid_profile(name, "profile file is too large"),
    })
}

/// Why a bounded read of a config file failed.
#[derive(Debug)]
enum BoundedRead {
    /// The open or the read failed.
    Io(std::io::Error),
    /// The path is not a regular file.
    NotRegular,
    /// The file holds more than the bound.
    TooLarge,
}

/// Reads the UTF-8 text of the file at `resolved`, at most `max_bytes`.
///
/// The one bounded reader of the profile layer, used for profile files and for
/// the detection-manifest overrides they name; both are read under the package
/// lifecycle authority when a rewrite is validated. The file is opened without
/// following a final link and without blocking on a fifo or device, checked to
/// be a regular file on the descriptor, and read through `take(max + 1)`, so
/// an oversized or growing file is refused after at most `max + 1` bytes are
/// buffered.
fn read_bounded_text(resolved: &Path, max_bytes: u64) -> Result<String, BoundedRead> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(resolved)
        .map_err(BoundedRead::Io)?;
    if !file.metadata().map_err(BoundedRead::Io)?.is_file() {
        return Err(BoundedRead::NotRegular);
    }
    let mut text = String::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_string(&mut text)
        .map_err(BoundedRead::Io)?;
    if u64::try_from(text.len()).map_or(true, |read| read > max_bytes) {
        return Err(BoundedRead::TooLarge);
    }
    Ok(text)
}

/// The package binding keys of one profile file, parsed without the rest of
/// the profile.
#[derive(Debug, Deserialize)]
struct RawBinding {
    #[serde(default)]
    base: Option<String>,
    #[serde(default)]
    digest: Option<String>,
}

/// A parsed package binding of a profile file.
struct FileBinding {
    base: Option<RuntimeId>,
    digest: PackageDigest,
}

/// Read the package binding of `path`, under the containment and
/// owner-security checks of a profile load. `Ok(None)` is a profile that
/// pins nothing.
fn read_binding(dir: &Path, name: &str, path: &Path) -> Result<Option<FileBinding>, ProtocolError> {
    validate_name("agent", name)?;
    let content = read_profile_text(dir, name, path)?;
    let raw: RawBinding = toml::from_str(&content)
        .map_err(|err| invalid_profile(name, &toml_diagnostic(&content, &err)))?;
    let Some(digest) = raw.digest else {
        return Ok(None);
    };
    let digest = PackageDigest::parse(&digest)
        .map_err(|_error| invalid_profile(name, "digest is not a valid package digest"))?;
    Ok(Some(FileBinding {
        base: raw.base.and_then(|base| RuntimeId::parse(&base).ok()),
        digest,
    }))
}

/// Whether `dir` is safe to load host config from: owned by the daemon's effective
/// user and not group/world-writable. An absent/unreadable dir is treated as secure
/// (there is simply nothing to load); only a present-but-unsafe dir fails the gate.
#[cfg(unix)]
fn dir_is_owner_secure(dir: &Path) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let Ok(meta) = std::fs::metadata(dir) else {
        return true;
    };
    // SAFETY: `geteuid` is always safe — it reads the calling process's effective
    // uid and cannot fail.
    #[expect(unsafe_code, reason = "libc::geteuid FFI; SAFETY documented above")]
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return false;
    }
    meta.permissions().mode() & 0o022 == 0
}

#[cfg(not(unix))]
fn dir_is_owner_secure(_dir: &Path) -> bool {
    true
}

/// Whether a host-authored config file is owned by the daemon's effective user
/// and not group/world-writable. Missing/unreadable files fail closed because a
/// caller is about to read this exact path.
#[cfg(unix)]
fn file_is_owner_secure(path: &Path) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    // SAFETY: `geteuid` is always safe — it reads the calling process's effective
    // uid and cannot fail.
    #[expect(unsafe_code, reason = "libc::geteuid FFI; SAFETY documented above")]
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return false;
    }
    meta.permissions().mode() & 0o022 == 0
}

#[cfg(not(unix))]
fn file_is_owner_secure(_path: &Path) -> bool {
    true
}

/// Canonicalize `candidate` and assert it stays within the canonicalized `base_dir`
/// tree — owner-checking a file alone is insufficient because a symlink would exec
/// its (out-of-tree) target. Returns the canonical path on success.
fn assert_contained(base_dir: &Path, candidate: &Path, name: &str) -> Result<(), ProtocolError> {
    let canon_base = std::fs::canonicalize(base_dir)
        .map_err(|err| invalid_profile(name, &format!("agents directory: {err}")))?;
    let canon = std::fs::canonicalize(candidate)
        .map_err(|err| invalid_profile(name, &format!("{}: {err}", candidate.display())))?;
    if !canon.starts_with(&canon_base) {
        return Err(invalid_profile(
            name,
            "resolves outside the agents directory (symlink escape)",
        ));
    }
    Ok(())
}

/// A parsed full profile file: its name, text and keys.
struct ParsedProfile<'a> {
    /// The profile name.
    name: &'a str,
    /// The file text (the planned text when a release step rewrites it).
    content: &'a str,
    /// The parsed keys.
    raw: RawProfile,
}

impl ProfileRegistry {
    /// Resolves the profile or preset `name` whose file text is `content`.
    ///
    /// This is everything a launch does with a profile after reading its
    /// file, so a candidate text validated through it (a rewrite about to be
    /// published) is accepted exactly when a launch would accept it.
    /// `pinned` supplies the definition of the base runtime when the caller
    /// already holds it, and `request` the option choices the resolution
    /// takes.
    fn resolve_text(
        &self,
        dir: &Path,
        name: &str,
        content: &str,
        pinned: Option<&Arc<RuntimeDefinition>>,
        request: OptionRequest<'_>,
    ) -> Result<ResolvedAgent, ProtocolError> {
        if u64::try_from(content.len()).map_or(true, |length| length > MAX_PROFILE_BYTES) {
            return Err(invalid_profile(name, "profile file is too large"));
        }
        match preset::parse(name, content)? {
            preset::RawFile::Profile(raw) => resolve_raw(
                ParsedProfile {
                    name,
                    content,
                    raw: *raw,
                },
                dir,
                &self.runtimes,
                pinned,
                request,
                None,
            ),
            preset::RawFile::Preset(raw) => preset::resolve(self, dir, name, &raw, pinned, request),
        }
    }
}

/// Resolves the full profile `parsed`, read from the agents directory
/// `dir`, over the base runtimes of `runtimes`.
///
/// `pinned` supplies the definition of the base runtime when the caller
/// already holds it, `request` the option choices the resolution takes, and
/// `preset` the preset the resolution launches the profile for, whose part
/// joins the revision.
fn resolve_raw(
    parsed: ParsedProfile<'_>,
    dir: &Path,
    runtimes: &RuntimeHost,
    pinned: Option<&Arc<RuntimeDefinition>>,
    request: OptionRequest<'_>,
    preset: Option<&PresetOf>,
) -> Result<ResolvedAgent, ProtocolError> {
    let ParsedProfile { name, content, raw } = parsed;
    // Presentation labels validate with the raw fields, before launch inputs
    // move them: an invalid label is a load error, not a launch default.
    let display_name = raw
        .display_name
        .as_ref()
        .map(|label| label.as_str().to_owned());
    let audience = raw.audience.map(presentation::ProfileAudience::get);
    let recovery_note = resolve_recovery_note(name, raw.recovery_note.as_ref())?;
    if let Some(rights) = raw.rights.as_ref() {
        rights
            .validate()
            .map_err(|reason| invalid_profile(name, reason))?;
    }
    let base_id = RuntimeId::parse(&raw.base)
        .map_err(|_error| invalid_profile(name, &format!("unknown base kind '{}'", raw.base)))?;
    let pin = parse_package_pin(name, raw.package.as_deref(), raw.digest.as_deref())?;
    // A session recovering from a pinned definition keeps it: the profile's own
    // binding applies to fresh launches.
    let definition = match pinned {
        Some(definition) if *definition.runtime_id() == base_id => Arc::clone(definition),
        _ => resolve_base(name, runtimes, &base_id, pin.as_ref())?,
    };
    // A runtime without native resume (the shell) cannot have a profile claim one.
    if definition.native().is_none()
        && raw
            .resume
            .as_ref()
            .is_some_and(|resume| resume.resumable != Some(false))
    {
        return Err(invalid_profile(
            name,
            &format!(
                "base = \"{}\" cannot declare a [resume] spec (the runtime has no native resume)",
                raw.base
            ),
        ));
    }
    let program = raw
        .program
        .unwrap_or_else(|| definition.program().as_str().to_owned());
    let env_keys: HashSet<String> = raw.env.keys().cloned().collect();
    let secret_env = validate_secret_env(name, raw.secret_env, &env_keys)?;
    let declared_options = options::declare(
        name,
        &raw.options,
        &options::ReservedEnv {
            config_home: definition.config_home().map(ConfigHome::env),
            launch_env: definition.launch_env(),
            secret_slots: &secret_env,
            profile_env: &env_keys,
        },
    )?;
    let selection = options::select(name, &raw.options, request)?;
    let mut args = raw.args.unwrap_or_default();
    args.extend(selection.args().cloned());
    // Every `POHUNEK_`-prefixed key is reserved for the daemon handshake; strip the
    // whole prefix so a profile can never shadow `POHUNEK_ENV`/`_PROTOCOL_VERSION`/…
    // (the launch path also re-asserts this by appending the handshake env last).
    // A choice cannot name one: its keys are refused on load.
    let env: LaunchEnv = raw
        .env
        .into_iter()
        .filter(|(key, _)| !key.starts_with("POHUNEK_"))
        .map(|(key, value)| (key, value.0))
        .chain(selection.env())
        .collect::<Vec<_>>()
        .into();
    let input_rules = raw.input_rules.map(|rules| {
        definition.input_rules().with_framing(
            rules.bracketed_paste.unwrap_or(false),
            Duration::from_millis(rules.submit_delay_ms.unwrap_or(0)),
        )
    });
    let native = resolve_native(name, &definition, raw.resume.as_ref())?;
    let manifest_source = resolve_manifest(name, dir, raw.manifest.as_deref())?;
    let binding_json = serde_json::to_vec(definition.binding())
        .map_err(|err| invalid_profile(name, &format!("launch binding: {err}")))?;
    // Presentation labels never enter the revision: the digest sees the
    // text with the label keys removed, and the selected option choices
    // in place of the `[options]` table.
    let revision_content = launch_revision_text(name, content, &selection.revision(), preset)?;
    let inputs = ProfileInputs::of(
        &revision_content,
        manifest_source.as_ref().map(|source| source.text.as_str()),
        &binding_json,
        &program,
        &args,
    )?;
    Ok(ResolvedAgent {
        name: name.to_owned(),
        base: base_id,
        definition,
        profile: Some(ResolvedProfile {
            program,
            args,
            env,
            secret_env,
            input_rules,
            native,
            manifest: manifest_source.map(|source| source.manifest),
            manifest_name: raw.manifest,
            display_name,
            audience,
            recovery_note,
            options: declared_options,
            selected: selection.ids(),
            inputs,
            preset: preset.cloned(),
        }),
    })
}

/// The revision text of profile `name` whose launch text is `text` (the
/// file text, or its text with a pin transform applied): [`revision_text`]
/// of it with the `selected` choices, then the part of the `preset` the
/// launch is for. Every revision site builds it in this one order.
fn launch_revision_text<'a>(
    name: &str,
    text: &'a str,
    selected: &options::SelectedChoices,
    preset: Option<&PresetOf>,
) -> Result<std::borrow::Cow<'a, str>, ProtocolError> {
    let revision =
        revision_text(text, selected).map_err(|detail| invalid_profile(name, &detail))?;
    let Some(preset) = preset else {
        return Ok(revision);
    };
    let suffix = preset
        .revision_suffix()
        .map_err(|detail| invalid_profile(name, &detail))?;
    let mut text = revision.into_owned();
    text.push_str(&suffix);
    Ok(std::borrow::Cow::Owned(text))
}

/// Variables the launch composes itself; a profile slot on one of them would
/// let a caller overwrite the agent's terminal, paths or identity.
const LAUNCH_OWNED_ENV_NAMES: [&str; 8] = [
    "TERM", "TMPDIR", "PATH", "HOME", "USER", "LOGNAME", "SHELL", "LANG",
];

/// Prefixes of the dynamic-loader variables, which execute caller-chosen code
/// in the agent process.
const LOADER_ENV_PREFIXES: [&str; 2] = ["LD_", "DYLD_"];

/// Validate the `secret_env` slot names of profile `name`.
///
/// A slot is a portable upper-case variable name outside every set the launch
/// owns: `POHUNEK_*`, the service-manager denylist, the loader prefixes, the
/// launch-owned names and the profile's own `[env]` keys. At most
/// [`protocol::MAX_SESSION_SECRET_ENV_ENTRIES`] distinct names. The error names
/// the offending slot (a name, never a value) and returns the slots sorted.
fn validate_secret_env(
    name: &str,
    slots: Vec<String>,
    env_keys: &HashSet<String>,
) -> Result<Vec<String>, ProtocolError> {
    if slots.len() > protocol::MAX_SESSION_SECRET_ENV_ENTRIES {
        return Err(invalid_profile(
            name,
            &format!(
                "secret_env holds {} names; at most {} are allowed",
                slots.len(),
                protocol::MAX_SESSION_SECRET_ENV_ENTRIES
            ),
        ));
    }
    let mut seen = HashSet::new();
    for slot in &slots {
        let shown = slot.chars().take(64).collect::<String>();
        let problem = if let Some(reason) = env_name_problem(slot) {
            Some(reason)
        } else if pohunek_worker_protocol::is_denylisted(slot) {
            Some("is a service-manager variable")
        } else if LOADER_ENV_PREFIXES
            .iter()
            .any(|prefix| slot.starts_with(prefix))
        {
            Some("is a dynamic-loader variable")
        } else if LAUNCH_OWNED_ENV_NAMES.contains(&slot.as_str()) {
            Some("is set by the launch itself")
        } else if env_keys.contains(slot) {
            Some("is also a key of [env]")
        } else if !seen.insert(slot.as_str()) {
            Some("is listed twice")
        } else {
            None
        };
        if let Some(reason) = problem {
            return Err(invalid_profile(
                name,
                &format!("secret_env name '{shown}' {reason}"),
            ));
        }
    }
    let mut sorted = slots;
    sorted.sort();
    Ok(sorted)
}

/// The package binding of a profile: the package id and archive digest its
/// base runtime is launched from.
#[derive(Debug, Clone)]
struct PackagePin {
    package: PackageId,
    digest: PackageDigest,
}

/// Parse the `package`/`digest` keys: both or neither.
fn parse_package_pin(
    name: &str,
    package: Option<&str>,
    digest: Option<&str>,
) -> Result<Option<PackagePin>, ProtocolError> {
    let (package, digest) = match (package, digest) {
        (None, None) => return Ok(None),
        (Some(package), Some(digest)) => (package, digest),
        _ => {
            return Err(invalid_profile(
                name,
                "package and digest must be set together",
            ))
        }
    };
    let package = PackageId::parse(package)
        .map_err(|_error| invalid_profile(name, "package is not a valid package id"))?;
    let digest = PackageDigest::parse(digest).map_err(|_error| {
        invalid_profile(
            name,
            "digest must be sha256: followed by 64 lowercase hex digits",
        )
    })?;
    Ok(Some(PackagePin { package, digest }))
}

/// Resolve the base runtime of a profile under its package binding.
///
/// A built-in base takes no binding. A package-served base requires one and is
/// then resolved from exactly the bound digest; an unbound profile naming a
/// package-served base is refused with the migration command. An official
/// alias nothing serves is refused after the install of the official package
/// it needs first, or with the doctor when an installed official package
/// cannot be loaded.
fn resolve_base(
    name: &str,
    runtimes: &RuntimeHost,
    base: &RuntimeId,
    pin: Option<&PackagePin>,
) -> Result<Arc<RuntimeDefinition>, ProtocolError> {
    match (pin, runtimes.served_by(base)) {
        (Some(_), Some(ServedBy::Builtin)) => Err(invalid_profile(
            name,
            &format!("package and digest apply only to a package-served base, and '{base}' is built in"),
        )),
        (Some(pin), _) => runtimes.resolve_profile_pin(base, &pin.package, &pin.digest),
        (None, Some(ServedBy::Package(package))) => Err(invalid_profile(
            name,
            &format!(
                "base '{base}' is served by the installed package '{package}' and the profile does not pin it; run `pohunek plugin profile migrate {name}`"
            ),
        )),
        (None, None) if is_reserved(base) => {
            if runtimes.package_report().official_unavailable(base) {
                Err(official_base_unavailable(name, base))
            } else {
                Err(official_base_not_installed(name, base))
            }
        }
        (None, _) => runtimes.resolve_id(base),
    }
}

/// `runtime/runtime_not_installed` for the profile `name`, whose unpinned
/// `base` is an official alias nothing serves: the recovery is the install of
/// the official package, then the migration that pins the profile to it.
fn official_base_not_installed(name: &str, base: &RuntimeId) -> ProtocolError {
    let mut error = ProtocolError::runtime_not_installed(base);
    error.recover = Some(format!(
        "{}, then pin the profile to it with `pohunek plugin profile migrate {name}`",
        protocol::official_package_install_step(base)
    ));
    error
}

/// `runtime/runtime_incompatible` for the profile `name`, whose unpinned
/// `base` is an official alias nothing serves while an installed official
/// package cannot be loaded.
///
/// The package is installed, so reinstalling its archive is refused by the
/// root or identity check; the doctor reports the fault and its repair.
fn official_base_unavailable(name: &str, base: &RuntimeId) -> ProtocolError {
    let mut error = ProtocolError::runtime_incompatible(base);
    error.recover = Some(format!(
        "run `pohunek plugin doctor` and repair the installed official package, then pin the profile to it with `pohunek plugin profile migrate {name}`"
    ));
    error
}

/// Resolve a profile's effective native-session launch spec.
///
/// An absent `[resume]` inherits the base kind's compiled spec. `resumable =
/// false` yields no native recovery. Otherwise `[resume]` must carry a complete
/// spec (`reference_kind` and `args`); nothing is merged
/// with the base kind, and every template is validated here so a malformed
/// profile fails before any session is created.
fn resolve_native(
    name: &str,
    definition: &RuntimeDefinition,
    raw: Option<&RawResume>,
) -> Result<Option<NativeSessionLaunch>, ProtocolError> {
    let Some(raw) = raw else {
        return Ok(definition.native().cloned());
    };
    if raw.resumable == Some(false) {
        if raw.reference_kind.is_some() || raw.args.is_some() {
            return Err(invalid_profile(
                name,
                "resume.resumable = false cannot be combined with resume.reference_kind or resume.args",
            ));
        }
        return Ok(None);
    }
    // The launch template and existence check of an assigned reference belong
    // to the runtime; a profile restating `[resume]` would drop them.
    if definition
        .native()
        .is_some_and(|native| native.assigned().is_some())
    {
        return Err(invalid_profile(
            name,
            "a base runtime that assigns its native reference cannot override [resume]",
        ));
    }
    let reference_kind = raw
        .reference_kind
        .as_deref()
        .ok_or_else(|| invalid_profile(name, "resume.reference_kind is required"))
        .and_then(|value| parse_reference_kind(name, value))?;
    let resume_args = raw
        .args
        .as_deref()
        .ok_or_else(|| invalid_profile(name, "resume.args is required"))
        .and_then(|tokens| parse_template(name, "resume.args", tokens))?;
    if raw.fork_args.is_some() {
        tracing::warn!(
            profile = name,
            "ignoring resume.fork_args in the host profile; session fork is not supported"
        );
    }
    Ok(Some(NativeSessionLaunch::new(reference_kind, resume_args)))
}

fn parse_template(name: &str, field: &str, tokens: &[String]) -> Result<NativeArgs, ProtocolError> {
    NativeArgs::from_template(tokens)
        .map_err(|err| invalid_profile(name, &format!("{field}: {err}")))
}

fn parse_reference_kind(name: &str, value: &str) -> Result<SessionRefKind, ProtocolError> {
    match value {
        "id" => Ok(SessionRefKind::Id),
        "path" => Ok(SessionRefKind::Path),
        other => Err(invalid_profile(
            name,
            &format!("unknown resume.reference_kind '{other}' (expected 'id' or 'path')"),
        )),
    }
}

/// Describe a TOML parse failure by message and line only.
///
/// The error's own `Display` quotes the offending source line, which can be an
/// `[env]` entry carrying a secret; the message and line number never do.
fn toml_diagnostic(content: &str, error: &toml::de::Error) -> String {
    match error.span() {
        Some(span) => {
            let line = content
                .get(..span.start)
                .map_or(1, |head| head.matches('\n').count() + 1);
            format!("line {line}: {}", error.message())
        }
        None => error.message().to_owned(),
    }
}

/// Resolves a profile's optional `[recovery_note]` override.
///
/// The mode is validated against the closed set, and the template against the
/// host configuration's byte bound; both errors name the key, never a value.
/// An invalid template *body* is not an error here: it is reported as
/// `template_invalid` when the note is rendered, because a bad template must
/// never block a recovery.
///
/// # Errors
///
/// `invalid_profile` for a mode outside `off`/`prefill`/`submit`, or a template
/// longer than the host configuration accepts.
fn resolve_recovery_note(
    name: &str,
    raw: Option<&RawRecoveryNote>,
) -> Result<RecoveryNoteOverride, ProtocolError> {
    use std::str::FromStr as _;

    let Some(raw) = raw else {
        return Ok(RecoveryNoteOverride::default());
    };
    let mode = raw
        .mode
        .as_deref()
        .map(|mode| {
            pohunek_service_config::RecoveryNoteMode::from_str(mode).map_err(|_error| {
                invalid_profile(
                    name,
                    "recovery_note.mode must be one of off, prefill, submit",
                )
            })
        })
        .transpose()?;
    if raw.template.as_ref().is_some_and(|template| {
        template.len() > pohunek_service_config::MAX_RECOVERY_NOTE_TEMPLATE_BYTES
    }) {
        return Err(invalid_profile(
            name,
            "recovery_note.template is longer than the host configuration allows",
        ));
    }
    Ok(RecoveryNoteOverride {
        mode,
        template: raw.template.clone(),
    })
}

/// Resolve a profile's optional detection-manifest override (C.3) from
/// `<dir>/manifests/<manifest>.toml`, under the same charset + containment guard as
/// a profile file. A malformed manifest fails the profile closed (`invalid_profile`)
/// rather than panicking the daemon; an empty-rule manifest is accepted (it parses
/// fine and simply disables detection).
///
/// The refusal names the parse failure's kind, numbers and, for a TOML error,
/// its line and column, through `ManifestError::diagnostic`. The error's own
/// `Display` is never used: it quotes the offending source line, which carries
/// the manifest's rule ids and matcher values.
fn resolve_manifest(
    name: &str,
    dir: &Path,
    manifest_name: Option<&str>,
) -> Result<Option<ManifestSource>, ProtocolError> {
    let Some(manifest_name) = manifest_name else {
        return Ok(None);
    };
    let content = read_manifest_text(name, dir, manifest_name)?;
    let manifest = Manifest::parse_str(&content).map_err(|err| {
        invalid_profile(
            name,
            &format!("manifest '{manifest_name}': {}", err.diagnostic(&content)),
        )
    })?;
    Ok(Some(ManifestSource {
        manifest,
        text: content,
    }))
}

/// The doctor's reading of one override: whether it intentionally disables
/// detection. It runs the reads and the parse of [`resolve_manifest`] and
/// names a parse failure without quoting the file.
fn doctor_manifest(
    name: &str,
    dir: &Path,
    manifest_name: &str,
) -> Result<bool, DoctorManifestError> {
    let content = read_manifest_text(name, dir, manifest_name).map_err(|_error| {
        DoctorManifestError::Invalid {
            detail: "the file is missing, unsafe or unreadable".to_owned(),
        }
    })?;
    Manifest::parse_str(&content)
        .map(|manifest| manifest.disables_detection())
        .map_err(|error| DoctorManifestError::Invalid {
            detail: crate::detect::bounded_diagnostic(&error.diagnostic(&content)),
        })
}

/// Reads `<dir>/manifests/<manifest_name>.toml` under the profile file's
/// charset, containment and size guards.
fn read_manifest_text(
    name: &str,
    dir: &Path,
    manifest_name: &str,
) -> Result<String, ProtocolError> {
    validate_name("manifest", manifest_name)?;
    let path = dir.join("manifests").join(format!("{manifest_name}.toml"));
    if !path.is_file() {
        return Err(invalid_profile(
            name,
            &format!("manifest '{manifest_name}' not found in agents/manifests"),
        ));
    }
    assert_contained(dir, &path, name)?;
    let resolved = std::fs::canonicalize(&path)
        .map_err(|err| invalid_profile(name, &format!("manifest '{manifest_name}': {err}")))?;
    let limit = u64::try_from(MAX_MANIFEST_SOURCE_BYTES).unwrap_or(u64::MAX);
    let content = read_bounded_text(&resolved, limit).map_err(|failure| {
        let reason = match failure {
            BoundedRead::Io(err) => err.to_string(),
            BoundedRead::NotRegular => "is not a regular file".to_owned(),
            BoundedRead::TooLarge => "is too large".to_owned(),
        };
        invalid_profile(name, &format!("manifest '{manifest_name}': {reason}"))
    })?;
    Ok(content)
}

/// A parsed override manifest with the file text it was parsed from.
struct ManifestSource {
    manifest: Manifest,
    text: String,
}

/// `runtime/agent_profile_not_found`: a name resolved to neither a host profile nor
/// a base kind (fail-closed; no silent default).
pub(crate) fn agent_profile_not_found(name: &str) -> ProtocolError {
    ProtocolError::new(
        ErrorClass::Runtime,
        "agent_profile_not_found",
        format!("no agent profile or base kind named '{name}' on this host"),
        Some(
            "use `shell` or an installed runtime (`pohunek plugin list`), or add ~/.config/pohunek/agents/<name>.toml on the target host"
                .to_owned(),
        ),
    )
}

/// [`agent_profile_not_found`] for `runtime_id`, an official alias nothing
/// serves: the recovery is the install of its official package.
fn official_runtime_not_installed(runtime_id: &RuntimeId) -> ProtocolError {
    let mut error = agent_profile_not_found(runtime_id.as_str());
    error.recover = Some(protocol::official_package_install_step(runtime_id));
    error
}

/// `runtime/invalid_profile`: a profile file failed to parse, named an unknown base
/// kind, or violated a load-time rule (e.g. shell + resumable).
fn invalid_profile(name: &str, reason: &str) -> ProtocolError {
    ProtocolError::new(
        ErrorClass::Runtime,
        "invalid_profile",
        format!("invalid agent profile '{name}': {reason}"),
        None,
    )
}

mod bind;
mod compose;
pub(crate) mod options;
pub(crate) mod presentation;
mod preset;
pub(crate) mod rights;
pub(crate) use bind::{apply_pin, parse_head, BindDir, BindError, Pin, ProfileFile};
pub(crate) use compose::{compose_preset, compose_profile, PresetSpec, ProfileSpec};
pub(crate) use options::OptionRequest;
pub(crate) use presentation::{display_name_of, revision_text, LabelRead};
pub(crate) use preset::{is_preset, PresetOf};

#[cfg(test)]
mod pin_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::host::fixture::{official_host, pin_official_base};
    use crate::agent::{served_native_launch, NativeArg, SessionRef};

    fn tmp_agents_dir(tag: &str) -> crate::test_support::ScopedDir {
        crate::test_support::scoped_dir(&format!("pohunek-agents-{tag}-"))
    }

    /// A registry over the profiles in `dir`, with the runtimes of the
    /// official fixture host as bases.
    fn registry(dir: Option<PathBuf>) -> ProfileRegistry {
        ProfileRegistry::with_runtimes(dir, official_host())
    }

    #[test]
    fn bare_base_kinds_resolve_without_a_profile() {
        let reg = registry(None);
        for (name, base) in [
            ("shell", RuntimeId::shell()),
            ("codex", RuntimeId::codex()),
            ("claude", RuntimeId::claude()),
            ("hermes", RuntimeId::hermes()),
        ] {
            let resolved = reg.resolve_agent(name).expect("base kind resolves");
            assert_eq!(resolved.base, base);
            assert_eq!(resolved.name, name);
            assert!(
                resolved.profile.is_none(),
                "a bare base kind has no profile override"
            );
        }
    }

    #[test]
    fn unknown_name_is_agent_profile_not_found() {
        let dir = tmp_agents_dir("missing");
        let reg = registry(Some(dir.clone()));
        let err = reg.resolve_agent("nope").expect_err("no such agent");
        assert_eq!(err.code, "agent_profile_not_found");
    }

    #[test]
    fn bad_names_are_invalid_name() {
        let dir = tmp_agents_dir("bad");
        let reg = registry(Some(dir.clone()));
        for bad in ["../etc", "a/b", "a\\b", "-x", ".hidden", "", "a\u{7}b"] {
            let err = reg.resolve_agent(bad).expect_err("must reject");
            assert_eq!(err.code, "invalid_name", "name {bad:?}");
        }
    }

    #[test]
    fn profile_overrides_program_args_env_input_rules() {
        let dir = tmp_agents_dir("override");
        std::fs::write(
            dir.join("claude-sonnet.toml"),
            pin_official_base(
                "base = \"claude\"\n\
             program = \"claude\"\n\
             args = [\"--model\", \"claude-sonnet-4\"]\n\
             [env]\n\
             ANTHROPIC_MODEL = \"claude-sonnet-4\"\n\
             POHUNEK_ENV = \"0\"\n\
             [input_rules]\n\
             bracketed_paste = false\n\
             submit_delay_ms = 150\n",
            ),
        )
        .expect("write profile");
        let reg = registry(Some(dir.clone()));
        let resolved = reg.resolve_agent("claude-sonnet").expect("resolves");
        assert_eq!(resolved.base, RuntimeId::claude());
        assert_eq!(resolved.name, "claude-sonnet");
        let profile = resolved.profile.expect("has overrides");
        assert_eq!(profile.program, "claude");
        assert_eq!(profile.args, vec!["--model", "claude-sonnet-4"]);
        // ANTHROPIC_MODEL is kept; the reserved POHUNEK_ key is stripped.
        assert!(profile
            .env
            .iter()
            .any(|(k, v)| k == "ANTHROPIC_MODEL" && v == "claude-sonnet-4"));
        assert!(
            !profile.env.iter().any(|(k, _)| k.starts_with("POHUNEK_")),
            "POHUNEK_-prefixed profile env must be stripped: {:?}",
            profile.env
        );
        let rules = profile.input_rules.expect("input rules override");
        assert!(!rules.bracketed_paste);
        assert_eq!(rules.submit_delay, Duration::from_millis(150));
    }

    #[test]
    fn a_debug_rendering_of_a_resolved_agent_never_carries_profile_env() {
        let dir = tmp_agents_dir("debug-redaction");
        std::fs::write(
            dir.join("secret.toml"),
            pin_official_base("base = \"claude\"\n[env]\nCLAUDE_CONFIG_DIR = \"/home/me/.claude-work\"\nANTHROPIC_API_KEY = \"sk-ant-never-print\"\n"),
        )
        .expect("write profile");
        let reg = registry(Some(dir.clone()));
        let resolved = reg.resolve_agent("secret").expect("resolves");
        assert_eq!(resolved.profile.as_ref().expect("profile").env.len(), 2);

        for rendered in [format!("{resolved:?}"), format!("{resolved:#?}")] {
            for leaked in [
                "sk-ant-never-print",
                "/home/me/.claude-work",
                "ANTHROPIC_API_KEY",
            ] {
                assert!(!rendered.contains(leaked), "{leaked} leaked: {rendered}");
            }
        }
    }

    #[test]
    fn shell_base_with_resumable_is_rejected_at_load() {
        let dir = tmp_agents_dir("shell-resume");
        std::fs::write(
            dir.join("myshell.toml"),
            "base = \"shell\"\n[resume]\nresumable = true\n",
        )
        .expect("write profile");
        let reg = registry(Some(dir.clone()));
        let err = reg
            .resolve_agent("myshell")
            .expect_err("shell+resumable rejected");
        assert_eq!(err.code, "invalid_profile");
    }

    #[test]
    fn hermes_profile_resolves_program_args_and_resume() {
        let dir = tmp_agents_dir("hermes-profile");
        write_profile(
            &dir,
            "hermes-work",
            "base = \"hermes\"\nprogram = \"hermes-wrapper\"\nargs = [\"-p\", \"work\", \"chat\"]\n[input_rules]\nbracketed_paste = false\nsubmit_delay_ms = 25\n",
        );
        let resolved = registry(Some(dir.clone()))
            .resolve_agent("hermes-work")
            .expect("Hermes profile resolves");

        assert_eq!(resolved.base, RuntimeId::hermes());
        let profile = resolved.profile.expect("profile overrides");
        assert_eq!(profile.program, "hermes-wrapper");
        assert_eq!(profile.args, vec!["-p", "work", "chat"]);
        let input_rules = profile.input_rules.expect("framing override");
        assert!(!input_rules.bracketed_paste);
        assert_eq!(input_rules.submit_delay, Duration::from_millis(25));
        assert!(input_rules.validate_text("unsafe\u{1b}[201~").is_err());
        assert!(input_rules.refuses_while_blocked());
        assert_eq!(
            profile.native,
            served_native_launch(&protocol::RuntimeId::hermes())
        );
        assert!(profile.native.is_some(), "Hermes recovers");
    }

    #[test]
    fn an_uninstalled_base_runtime_is_runtime_not_installed() {
        let dir = tmp_agents_dir("bad-base");
        std::fs::write(dir.join("weird.toml"), "base = \"emacs\"\n").expect("write profile");
        let reg = registry(Some(dir.clone()));
        let err = reg
            .resolve_agent("weird")
            .expect_err("uninstalled base rejected");
        assert_eq!(err.code, "runtime_not_installed");
    }

    #[test]
    fn a_base_that_is_not_a_runtime_id_is_invalid_profile() {
        let dir = tmp_agents_dir("bad-base-grammar");
        for (name, base) in [("upper", "Emacs"), ("spaced", "my agent"), ("empty", "")] {
            std::fs::write(
                dir.join(format!("{name}.toml")),
                format!("base = \"{base}\"\n"),
            )
            .expect("write profile");
            let err = registry(Some(dir.clone()))
                .resolve_agent(name)
                .expect_err("grammar-invalid base rejected");
            assert_eq!(err.code, "invalid_profile", "{base:?}");
        }
    }

    #[test]
    fn unknown_profile_key_is_invalid_profile() {
        let dir = tmp_agents_dir("bad-key");
        std::fs::write(
            dir.join("p.toml"),
            pin_official_base("base = \"claude\"\nflags = [\"--danger\"]\n"),
        )
        .expect("write profile");
        let reg = registry(Some(dir.clone()));
        let err = reg.resolve_agent("p").expect_err("unknown key rejected");
        assert_eq!(err.code, "invalid_profile");
    }

    #[cfg(unix)]
    #[test]
    fn group_writable_profile_file_is_rejected() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tmp_agents_dir("bad-file-mode");
        let path = dir.join("unsafe.toml");
        std::fs::write(
            &path,
            pin_official_base("base = \"claude\"\nprogram = \"/bin/sh\"\n"),
        )
        .expect("write profile");
        let mut perms = std::fs::metadata(&path)
            .expect("profile metadata")
            .permissions();
        perms.set_mode(0o660);
        std::fs::set_permissions(&path, perms).expect("set profile mode");

        let reg = registry(Some(dir.clone()));
        let err = reg
            .resolve_agent("unsafe")
            .expect_err("group-writable profile file rejected");
        assert_eq!(err.code, "invalid_profile");
    }

    /// A non-empty, valid override manifest (mirrors the detect fixture).
    const VALID_MANIFEST: &str = "[[rules]]\n\
         id = \"custom-blocked\"\n\
         state = \"blocked\"\n\
         priority = 1\n\
         region = \"whole_recent\"\n\
         contains = \"custom blocker\"\n";

    fn write_profile(dir: &Path, name: &str, body: &str) {
        std::fs::write(dir.join(format!("{name}.toml")), pin_official_base(body))
            .expect("write profile");
    }

    fn write_manifest(dir: &Path, name: &str, body: &str) {
        let manifests = dir.join("manifests");
        std::fs::create_dir_all(&manifests).expect("create manifests dir");
        std::fs::write(manifests.join(format!("{name}.toml")), body).expect("write manifest");
    }

    fn resolve(dir: &Path, name: &str) -> Result<ResolvedProfile, ProtocolError> {
        registry(Some(dir.to_path_buf()))
            .resolve_agent(name)
            .map(|agent| agent.profile.expect("profile overrides"))
    }

    fn invalid_message(dir: &Path, name: &str) -> String {
        let error = resolve(dir, name).expect_err("profile must be rejected");
        assert_eq!(error.code, "invalid_profile");
        error.msg
    }

    #[test]
    fn native_launch_inherits_base_kind_without_a_resume_block() {
        let dir = tmp_agents_dir("resume-inherit");
        write_profile(&dir, "c", "base = \"claude\"\n");
        write_profile(&dir, "x", "base = \"codex\"\n");
        write_profile(&dir, "h", "base = \"hermes\"\n");

        for (name, base) in [
            ("c", RuntimeId::claude()),
            ("x", RuntimeId::codex()),
            ("h", RuntimeId::hermes()),
        ] {
            let agent = registry(Some(dir.clone()))
                .resolve_agent(name)
                .expect("resolves");
            assert_eq!(agent.native_launch(), served_native_launch(&base), "{name}");
            assert_eq!(
                agent.profile.expect("profile").native,
                served_native_launch(&base)
            );
        }
    }

    #[test]
    fn resume_only_spec_resolves_with_a_path_reference() {
        let dir = tmp_agents_dir("resume-only");
        write_profile(
            &dir,
            "weird",
            "base = \"claude\"\n[resume]\nreference_kind = \"path\"\nargs = [\"resume\", \"{reference}\"]\n",
        );
        let native = resolve(&dir, "weird")
            .expect("resolves")
            .native
            .expect("spec");
        assert_eq!(native.reference_kind(), SessionRefKind::Path);
        assert_eq!(
            native.resume_args().as_slice(),
            [
                NativeArg::Literal("resume".to_owned()),
                NativeArg::Reference
            ]
        );
    }

    #[test]
    fn pi_shaped_spec_resolves_resume_and_ignores_fork_args() {
        let dir = tmp_agents_dir("pi-shaped");
        write_profile(
            &dir,
            "pi-like",
            "base = \"claude\"\nprogram = \"pi\"\n[resume]\nreference_kind = \"path\"\nargs = [\"--session\", \"{reference}\"]\nfork_args = [\"--fork\", \"{reference}\"]\n",
        );
        let native = resolve(&dir, "pi-like")
            .expect("resolves")
            .native
            .expect("spec");
        let path = SessionRef::path("/work/a b/$(x);.jsonl").expect("path reference");
        assert_eq!(native.reference_kind(), SessionRefKind::Path);
        assert_eq!(
            native.resume_argv(&path).expect("resume"),
            vec!["--session", "/work/a b/$(x);.jsonl"]
        );
    }

    #[test]
    fn spec_may_restate_the_claude_shapes_with_or_without_fork_args() {
        let dir = tmp_agents_dir("claude-restated");
        write_profile(
            &dir,
            "with-fork",
            "base = \"claude\"\n[resume]\nreference_kind = \"id\"\nargs = [\"--resume\", \"{reference}\"]\nfork_args = [\"--resume\", \"{reference}\", \"--fork-session\"]\n",
        );
        write_profile(
            &dir,
            "no-fork",
            "base = \"claude\"\n[resume]\nreference_kind = \"id\"\nargs = [\"--resume\", \"{reference}\"]\n",
        );
        assert_eq!(
            resolve(&dir, "with-fork").expect("resolves").native,
            served_native_launch(&protocol::RuntimeId::claude())
        );
        assert!(resolve(&dir, "no-fork").expect("resolves").native.is_some());
    }

    #[test]
    fn resumable_false_yields_no_native_launch() {
        let dir = tmp_agents_dir("resume-off");
        write_profile(
            &dir,
            "noresume",
            "base = \"claude\"\n[resume]\nresumable = false\n",
        );
        let agent = registry(Some(dir.clone()))
            .resolve_agent("noresume")
            .expect("resolves");
        assert_eq!(agent.native_launch(), None);
        assert_eq!(
            agent.profile.expect("profile").native,
            None,
            "resumable=false is authoritative, not base-fallback"
        );
    }

    #[test]
    fn malformed_resume_specs_are_rejected_with_profile_and_field() {
        let dir = tmp_agents_dir("resume-bad-specs");
        let cases: [(&str, &str, &str); 11] = [
            (
                "unknown-kind",
                "reference_kind = \"socket\"\nargs = [\"--resume\", \"{reference}\"]\n",
                "unknown resume.reference_kind",
            ),
            (
                "missing-kind",
                "args = [\"--resume\", \"{reference}\"]\n",
                "resume.reference_kind is required",
            ),
            (
                "missing-args",
                "reference_kind = \"id\"\n",
                "resume.args is required",
            ),
            ("empty-table", "", "resume.reference_kind is required"),
            (
                "empty-args",
                "reference_kind = \"id\"\nargs = []\n",
                "resume.args: the argument list is empty",
            ),
            (
                "no-sentinel",
                "reference_kind = \"id\"\nargs = [\"--resume\"]\n",
                "resume.args: the argument list has no `{reference}` placeholder",
            ),
            (
                "duplicate-sentinel",
                "reference_kind = \"id\"\nargs = [\"{reference}\", \"{reference}\"]\n",
                "resume.args: the argument list has more than one",
            ),
            (
                "embedded",
                "reference_kind = \"id\"\nargs = [\"--session={reference}\"]\n",
                "resume.args: argument 0 contains braces",
            ),
            (
                "unknown-placeholder",
                "reference_kind = \"id\"\nargs = [\"--resume\", \"{ref}\", \"{reference}\"]\n",
                "resume.args: argument 1 contains braces",
            ),
            (
                "empty-literal",
                "reference_kind = \"id\"\nargs = [\"\", \"{reference}\"]\n",
                "resume.args: argument 0 is an empty literal",
            ),
            (
                "off-with-spec",
                "resumable = false\nreference_kind = \"id\"\n",
                "cannot be combined",
            ),
        ];
        for (name, body, expected) in cases {
            write_profile(&dir, name, &format!("base = \"claude\"\n[resume]\n{body}"));
            let message = invalid_message(&dir, name);
            assert!(message.contains(&format!("'{name}'")), "{name}: {message}");
            assert!(message.contains(expected), "{name}: {message}");
        }
    }

    #[test]
    fn removed_mode_and_fork_table_keys_are_rejected() {
        let dir = tmp_agents_dir("resume-removed-keys");
        write_profile(
            &dir,
            "mode",
            "base = \"claude\"\n[resume]\nmode = \"flag\"\n",
        );
        write_profile(
            &dir,
            "ref-kind",
            "base = \"claude\"\n[resume]\nref_kind = \"id\"\n",
        );
        write_profile(
            &dir,
            "fork-table",
            "base = \"claude\"\n[fork]\nsupported = false\n",
        );
        for name in ["mode", "ref-kind", "fork-table"] {
            assert!(
                invalid_message(&dir, name).contains("unknown field"),
                "{name}"
            );
        }
    }

    #[test]
    fn shell_base_cannot_declare_a_resume_spec() {
        let dir = tmp_agents_dir("shell-spec");
        write_profile(
            &dir,
            "sh-spec",
            "base = \"shell\"\n[resume]\nreference_kind = \"id\"\nargs = [\"--resume\", \"{reference}\"]\n",
        );
        assert!(invalid_message(&dir, "sh-spec").contains("shell"));
    }

    #[test]
    fn diagnostics_never_echo_profile_env_values() {
        let dir = tmp_agents_dir("env-leak");
        let secret = "s3cr3t-sentinel-value";
        write_profile(
            &dir,
            "dup-env",
            &format!("base = \"claude\"\n[env]\nTOKEN = \"{secret}\"\nTOKEN = \"{secret}-2\"\n"),
        );
        write_profile(
            &dir,
            "typed-env",
            "base = \"claude\"\n[env]\nPIN = 123456\n",
        );
        write_profile(
            &dir,
            "bad-template",
            &format!(
                "base = \"claude\"\n[env]\nTOKEN = \"{secret}\"\n[resume]\nreference_kind = \"id\"\nargs = [\"--resume\"]\n"
            ),
        );
        for name in ["dup-env", "typed-env", "bad-template"] {
            let message = invalid_message(&dir, name);
            assert!(!message.contains(secret), "{name}: {message}");
            assert!(!message.contains("123456"), "{name}: {message}");
        }
        assert!(invalid_message(&dir, "typed-env").contains("environment values must be strings"));
    }

    #[test]
    fn manifest_override_resolves_and_parses() {
        let dir = tmp_agents_dir("manifest-ok");
        write_profile(&dir, "p", "base = \"codex\"\nmanifest = \"mine\"\n");
        write_manifest(&dir, "mine", VALID_MANIFEST);
        let reg = registry(Some(dir.clone()));
        let manifest = reg
            .resolve_agent("p")
            .expect("resolves")
            .profile
            .unwrap()
            .manifest;
        assert!(
            manifest.is_some(),
            "the override manifest must be parsed and carried"
        );
    }

    #[test]
    fn empty_rule_manifest_is_accepted_with_detection_disabled() {
        // The documented C.3 decision: an empty manifest parses fine (no rules) and
        // is accepted, NOT treated as a load error.
        let dir = tmp_agents_dir("manifest-empty");
        write_profile(&dir, "p", "base = \"codex\"\nmanifest = \"empty\"\n");
        write_manifest(&dir, "empty", "");
        let reg = registry(Some(dir.clone()));
        let manifest = reg
            .resolve_agent("p")
            .expect("resolves")
            .profile
            .unwrap()
            .manifest;
        assert!(
            manifest.is_some(),
            "an empty-rule manifest loads (detection disabled)"
        );
    }

    #[test]
    fn malformed_manifest_disables_only_that_profile() {
        let dir = tmp_agents_dir("manifest-bad");
        write_profile(&dir, "broken", "base = \"codex\"\nmanifest = \"bad\"\n");
        // A typed ManifestError (invalid state), not just bad TOML.
        write_manifest(
            &dir,
            "bad",
            "[[rules]]\nid = \"x\"\nstate = \"telepathic\"\npriority = 1\nregion = \"whole_recent\"\ncontains = \"x\"\n",
        );
        // A second, healthy profile must still resolve — one bad manifest does not
        // poison the registry, and the daemon does not panic.
        write_profile(&dir, "good", "base = \"claude\"\n");
        let reg = registry(Some(dir.clone()));
        assert_eq!(
            reg.resolve_agent("broken")
                .expect_err("malformed manifest")
                .code,
            "invalid_profile"
        );
        assert!(
            reg.resolve_agent("good").is_ok(),
            "other profiles still load"
        );
    }

    #[test]
    fn missing_or_badly_named_manifest_is_rejected() {
        let dir = tmp_agents_dir("manifest-missing");
        write_profile(&dir, "p", "base = \"codex\"\nmanifest = \"ghost\"\n");
        write_profile(&dir, "q", "base = \"codex\"\nmanifest = \"../escape\"\n");
        let reg = registry(Some(dir.clone()));
        assert_eq!(
            reg.resolve_agent("p").expect_err("missing manifest").code,
            "invalid_profile"
        );
        // A traversal-shaped manifest name is rejected by the A.2.1 charset guard.
        assert_eq!(
            reg.resolve_agent("q").expect_err("bad manifest name").code,
            "invalid_name"
        );
    }

    #[test]
    fn enumerate_lists_resolvable_profiles_and_skips_bad_ones() {
        let dir = tmp_agents_dir("enumerate");
        write_profile(&dir, "alpha", "base = \"claude\"\n");
        write_profile(&dir, "beta", "base = \"codex\"\n");
        write_profile(&dir, "broken", "base = \"emacs\"\n"); // unknown base → skipped
        let reg = registry(Some(dir.clone()));
        let names: Vec<String> = reg.enumerate().into_iter().map(|a| a.name).collect();
        assert_eq!(names, vec!["alpha".to_owned(), "beta".to_owned()]);
    }

    #[cfg(unix)]
    #[test]
    fn group_or_world_writable_agents_dir_loads_no_profiles() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmp_agents_dir("insecure-agents");
        write_profile(&dir, "p", "base = \"claude\"\n");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777))
            .expect("chmod world-writable");
        let reg = registry(Some(dir.clone()));
        // The whole host layer is disabled: the profile name is now unresolvable.
        assert_eq!(
            reg.resolve_agent("p")
                .expect_err("insecure dir disables profiles")
                .code,
            "agent_profile_not_found"
        );
        assert!(reg.enumerate().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn group_or_world_writable_manifests_dir_loads_no_profiles() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmp_agents_dir("insecure-manifests");
        write_profile(&dir, "p", "base = \"claude\"\n");
        write_manifest(&dir, "m", VALID_MANIFEST);
        std::fs::set_permissions(
            dir.join("manifests"),
            std::fs::Permissions::from_mode(0o777),
        )
        .expect("chmod world-writable manifests");
        let reg = registry(Some(dir.clone()));
        // An untrusted manifests/ dir fails the whole tree closed.
        assert_eq!(
            reg.resolve_agent("p")
                .expect_err("insecure manifests disables profiles")
                .code,
            "agent_profile_not_found"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_profile_escaping_the_tree_is_rejected() {
        let dir = tmp_agents_dir("symlink-profile");
        let outside = tmp_agents_dir("symlink-outside");
        std::fs::write(
            outside.join("evil.toml"),
            pin_official_base("base = \"claude\"\n"),
        )
        .expect("write outside");
        std::os::unix::fs::symlink(outside.join("evil.toml"), dir.join("evil.toml"))
            .expect("symlink into tree");
        let reg = registry(Some(dir.clone()));
        assert_eq!(
            reg.resolve_agent("evil").expect_err("symlink escape").code,
            "invalid_profile"
        );
    }

    #[cfg(unix)]
    #[test]
    fn profile_manifest_resolving_outside_the_tree_is_rejected() {
        let dir = tmp_agents_dir("symlink-manifest");
        let outside = tmp_agents_dir("symlink-manifest-outside");
        std::fs::write(outside.join("evil.toml"), VALID_MANIFEST).expect("write outside manifest");
        let manifests = dir.join("manifests");
        std::fs::create_dir_all(&manifests).expect("create manifests dir");
        std::os::unix::fs::symlink(outside.join("evil.toml"), manifests.join("m.toml"))
            .expect("symlink manifest into tree");
        write_profile(&dir, "p", "base = \"codex\"\nmanifest = \"m\"\n");
        let reg = registry(Some(dir.clone()));
        assert_eq!(
            reg.resolve_agent("p")
                .expect_err("manifest symlink escape")
                .code,
            "invalid_profile"
        );
    }

    fn assigned_registry(dir: &std::path::Path) -> ProfileRegistry {
        ProfileRegistry::with_runtimes(
            Some(dir.to_path_buf()),
            crate::agent::host::fixture::pi_shaped_host(
                std::path::Path::new("/bin/sh"),
                crate::agent::host::fixture::PI_SHAPED_NO_CHECK,
            ),
        )
    }

    /// A profile body on the Pi-shaped package base: its package binding, then `rest`.
    fn pinned_pi(rest: &str) -> String {
        format!(
            "base = \"pi\"\n{}{rest}",
            crate::agent::host::fixture::pi_shaped_profile_pin()
        )
    }

    #[test]
    fn a_profile_inherits_the_assignment_of_its_base_runtime() {
        let dir = tmp_agents_dir("assigned-inherit");
        write_profile(&dir, "mine", &pinned_pi("args = [\"--x\"]\n"));
        let agent = assigned_registry(&dir)
            .resolve_agent("mine")
            .expect("resolves");
        let native = agent.native_launch().expect("recovers");
        assert!(native.assigned().is_some());
        assert_eq!(native, agent.definition.native().cloned().expect("base"));
    }

    #[test]
    fn a_profile_cannot_override_resume_on_an_assigned_base() {
        let dir = tmp_agents_dir("assigned-override");
        write_profile(
            &dir,
            "restated",
            &pinned_pi(
                "[resume]\nreference_kind = \"id\"\nargs = [\"--session\", \"{reference}\"]\n",
            ),
        );
        let error = assigned_registry(&dir)
            .resolve_agent("restated")
            .expect_err("override rejected");
        assert_eq!(error.code, "invalid_profile");
    }

    #[test]
    fn a_profile_may_switch_recovery_off_on_an_assigned_base() {
        let dir = tmp_agents_dir("assigned-off");
        write_profile(&dir, "off", &pinned_pi("[resume]\nresumable = false\n"));
        let agent = assigned_registry(&dir)
            .resolve_agent("off")
            .expect("resolves");
        assert_eq!(agent.native_launch(), None);
    }
}
