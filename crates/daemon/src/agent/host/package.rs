//! Runtime definitions served by installed runtime packages.
//!
//! A package root holds a `runtime.toml` descriptor at its top level and the
//! detection manifest that descriptor names as a package-relative file. Every
//! byte the daemon reads from a root goes through
//! [`package::verify::VerifiedRoot`], which re-verifies the whole tree against
//! its recorded manifest first, so a definition is never built from content
//! the registry did not authenticate.
//!
//! [`PackageSource`] loads the packages fresh launches may use: the selected
//! digest of each package id, when enabled. [`PackageStore::load_pinned`]
//! loads exactly the digest a session was launched with, whatever is selected
//! or enabled now, because a pin must keep resolving to the content it froze.
//! Neither ever substitutes another package or a built-in.
//!
//! The definition of a digest is compiled once and shared as an `Arc`, so every
//! session of one package observes through the same compiled detection
//! manifest. The cache is filled only from a root that just passed
//! verification, and every load verifies the root again before it returns the
//! cached definition, so sharing never skips the verification.

// Rust guideline compliant 2026-10-13

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::Path;
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use package::registry::{IncompatibleReason, RegistryError, RetainedDigests, RetainedState};
use package::verify::{VerifiedRoot, VerifyError};
use package::{ArchiveEntry, Limits, PackageDigest};
use protocol::{
    BindingProvenance, CommandInfo, PackageId, PackageIdentity, ProtocolError, RuntimeId,
};
use thiserror::Error;

use super::claim::is_reserved;
use super::commands::{
    classify, commands_of, parse_commands_only, parse_context_only, Exports, PackageDescriptor,
};
use super::definition::{
    malformed_at, DefinitionError, DefinitionInvariant, DefinitionOrigin, HandlerId,
    RuntimeDefinition, MAX_DEFINITION_BYTES,
};
use super::features::FeatureTables;
use super::setup::setup_of;
use crate::detect::Manifest;

/// Package-relative path of the runtime descriptor inside every runtime
/// package.
pub const RUNTIME_DESCRIPTOR_PATH: &str = "runtime.toml";

/// Why an installed package cannot serve a runtime definition.
///
/// No variant carries a path or file content; definition errors name fields,
/// never values, so the type is safe to log and to show.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum PackageRejection {
    /// The registry has no record of the digest.
    #[error("the package is not installed")]
    NotRegistered,
    /// The registry record names another package identity than expected.
    #[error("the package identity does not match its record")]
    IdentityMismatch,
    /// The package is installed but disabled for fresh launches.
    #[error("the package is disabled")]
    Disabled,
    /// The package root is missing or failed verification.
    #[error("the package root cannot be used: {0}")]
    Root(VerifyError),
    /// The package has no `runtime.toml`.
    #[error("the package has no runtime descriptor")]
    DescriptorMissing,
    /// The descriptor exports commands only, so the package serves no runtime.
    #[error("the package exports no runtime")]
    RuntimeMissing,
    /// The package exports no context files.
    #[error("the package exports no context")]
    ContextMissing,
    /// The descriptor is not a valid runtime definition.
    #[error("the runtime descriptor is invalid: {0}")]
    Descriptor(DefinitionError),
    /// The package claims a reserved runtime id without official authority.
    #[error("the package claims a reserved runtime id")]
    ReservedRuntimeId,
    /// Another loaded package claims the same runtime id.
    #[error("another package claims the same runtime id")]
    RuntimeIdConflict,
    /// The registry could not be read or verified.
    #[error("the package registry failed: {0}")]
    Registry(RegistryError),
    /// A recorded catalog revoked the digest of this catalog-authorized
    /// package, so it serves no fresh launch, resume or selection.
    #[error("a recorded catalog revoked the package digest")]
    Revoked,
}

impl PackageRejection {
    /// Whether the descriptor claims the shell runtime id.
    ///
    /// The shell is a built-in that launches the host login shell, so a
    /// package descriptor that names it fails the shell invariants before any
    /// id check runs.
    #[must_use]
    pub fn claims_shell(&self) -> bool {
        matches!(
            self,
            Self::Descriptor(DefinitionError::Invariant(
                DefinitionInvariant::ShellRequiresHostShell
                    | DefinitionInvariant::ShellIsPackageless
            ))
        )
    }

    /// The stable protocol error a refused runtime answers with.
    ///
    /// A digest the registry does not know is the same condition as an
    /// uninstalled runtime and resumes again once it is installed. Every other
    /// cause means installed content that cannot be trusted, which is the
    /// read-only incompatible state; the typed cause stays in the daemon log.
    #[must_use]
    pub fn to_protocol(&self, runtime_id: &RuntimeId) -> ProtocolError {
        match self {
            Self::NotRegistered | Self::Disabled => {
                ProtocolError::runtime_not_installed(runtime_id)
            }
            Self::Revoked => ProtocolError::from(protocol::PackageErrorKind::Revoked),
            _ => ProtocolError::runtime_incompatible(runtime_id),
        }
    }
}

/// An installed package a load left out, with the reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RejectedPackage {
    /// Archive digest of the package.
    pub digest: PackageDigest,
    /// Identity the registry recorded for it.
    pub identity: PackageIdentity,
    /// Why it serves no runtime.
    pub reason: PackageRejection,
    /// Whether the package is catalog-authorized, so it may serve an official
    /// runtime id.
    pub official: bool,
}

/// The outcome of loading every package fresh launches may use.
#[derive(Debug, Clone, Default)]
pub struct PackageLoad {
    /// Definitions of the locally trusted packages that verified and parsed.
    pub definitions: Vec<RuntimeDefinition>,
    /// Definitions of the catalog-authorized packages that verified and
    /// parsed; they may serve an official runtime id.
    pub official: Vec<RuntimeDefinition>,
    /// Packages that were selected and enabled but cannot serve a runtime.
    pub rejected: Vec<RejectedPackage>,
}

/// Definitions built from verified roots, one per installed digest.
///
/// A digest names the package content, so an entry never goes stale; it only
/// stops being wanted. The map holds at most one entry per installed
/// package, so it needs no size limit: [`PackageStore::prune_definitions`]
/// drops the entries of packages the registry no longer records. A rejection
/// is never stored.
#[derive(Debug, Default)]
struct DefinitionCache {
    entries: Mutex<BTreeMap<PackageDigest, Arc<RuntimeDefinition>>>,
}

impl DefinitionCache {
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<PackageDigest, Arc<RuntimeDefinition>>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The cached definition of `digest`, built by `build` on a miss.
    ///
    /// `build` runs under the lock, so concurrent misses on one digest compile
    /// once and every caller receives the same `Arc`. The lock is never held
    /// across an await point.
    fn get_or_build(
        &self,
        digest: &PackageDigest,
        identity: &PackageIdentity,
        build: impl FnOnce() -> Result<RuntimeDefinition, PackageRejection>,
    ) -> Result<Arc<RuntimeDefinition>, PackageRejection> {
        let mut entries = self.lock();
        if let Some(definition) = entries.get(digest).filter(|d| built_for(d, identity)) {
            return Ok(Arc::clone(definition));
        }
        let definition = Arc::new(build()?);
        entries.insert(digest.clone(), Arc::clone(&definition));
        Ok(definition)
    }
}

/// The commands of each installed digest, read once from its verified root.
///
/// A digest names the package content, so an entry never goes stale. The
/// exposure gate of `command.run` reads it instead of the descriptor file on
/// every call; the root is still verified before a program is run.
#[derive(Debug, Default)]
struct CommandCache {
    entries: Mutex<CommandEntries>,
}

/// The identity each digest was read under and the commands it exports.
type CommandEntries = BTreeMap<PackageDigest, (PackageIdentity, Arc<[CommandInfo]>)>;

impl CommandCache {
    fn lock(&self) -> std::sync::MutexGuard<'_, CommandEntries> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Whether `definition` was built from a package recorded under `identity`.
fn built_for(definition: &RuntimeDefinition, identity: &PackageIdentity) -> bool {
    matches!(
        &definition.binding().provenance,
        BindingProvenance::Package { package, .. } if package == identity
    )
}

/// The daemon's handle over the runtime package registry.
#[derive(Debug, Clone)]
pub struct PackageStore {
    registry: Arc<package::registry::Registry>,
    definitions: Arc<DefinitionCache>,
    commands: Arc<CommandCache>,
    /// Package roots verified so far, which tests read to bound the work of a
    /// listing.
    #[cfg(test)]
    verifications: Arc<AtomicU64>,
    /// The threads that verified a package root, so tests can tell a root
    /// verified on an async task from one verified on the blocking pool.
    #[cfg(test)]
    verifying_threads: Arc<Mutex<Vec<std::thread::ThreadId>>>,
    /// Registry records read so far, for the same bound.
    #[cfg(test)]
    state_reads: Arc<AtomicU64>,
}

impl PackageStore {
    /// Opens or creates the owner-private plugin root at the absolute path
    /// `plugins_dir`.
    ///
    /// # Errors
    ///
    /// Returns the registry error when the directory or its `packages`
    /// subdirectory is unsafe (not exact `0700`, not owned by the daemon user,
    /// or reached through a link) or cannot be created.
    pub fn open(plugins_dir: &Path) -> Result<Self, RegistryError> {
        package::registry::Registry::open_at(plugins_dir, Limits::DEFAULT).map(Self::new)
    }

    /// Opens the plugin root at `plugins_dir` only if it exists, creating
    /// nothing; `None` is a host that never installed a package.
    ///
    /// # Errors
    ///
    /// Returns the registry error when an existing directory is unsafe.
    pub fn open_existing(plugins_dir: &Path) -> Result<Option<Self>, RegistryError> {
        package::registry::Registry::open_existing_at(plugins_dir, Limits::DEFAULT)
            .map(|registry| registry.map(Self::new))
    }

    /// Wraps an opened registry.
    #[must_use]
    pub fn new(registry: package::registry::Registry) -> Self {
        Self {
            registry: Arc::new(registry),
            definitions: Arc::default(),
            commands: Arc::default(),
            #[cfg(test)]
            verifications: Arc::default(),
            #[cfg(test)]
            verifying_threads: Arc::default(),
            #[cfg(test)]
            state_reads: Arc::default(),
        }
    }

    /// The underlying registry.
    #[must_use]
    pub fn registry(&self) -> &package::registry::Registry {
        &self.registry
    }

    /// Reads the registry record.
    ///
    /// # Errors
    ///
    /// The errors of [`package::registry::Registry::state`].
    pub fn registry_state(&self) -> Result<package::registry::RegistryState, RegistryError> {
        #[cfg(test)]
        self.state_reads.fetch_add(1, Ordering::Relaxed);
        self.registry.state()
    }

    /// Verifies the root of `digest` and returns it only when it is ready.
    fn ready_root(&self, digest: &PackageDigest) -> Result<VerifiedRoot, PackageRejection> {
        #[cfg(test)]
        self.verifications.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        self.verifying_threads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(std::thread::current().id());
        let referenced = RetainedDigests::from_iter([digest.clone()]);
        let roots = self
            .registry
            .retained_roots(&referenced)
            .map_err(PackageRejection::Registry)?;
        let Some(root) = roots.into_iter().next() else {
            return Err(PackageRejection::NotRegistered);
        };
        match root.state {
            RetainedState::Ready(root) => Ok(root),
            RetainedState::Incompatible(IncompatibleReason::NotRegistered) => {
                Err(PackageRejection::NotRegistered)
            }
            RetainedState::Incompatible(IncompatibleReason::RootMissing) => {
                Err(PackageRejection::Root(VerifyError::RootMissing))
            }
            RetainedState::Incompatible(IncompatibleReason::RootInvalid(error)) => {
                Err(PackageRejection::Root(error))
            }
            // A state this build does not know is unusable, never ready.
            _ => Err(PackageRejection::Root(VerifyError::Unreadable {
                kind: ErrorKind::Other,
            })),
        }
    }

    /// Verifies that the package of `digest` may serve a fresh launch: it is
    /// recorded under `identity`, enabled, and its root verifies.
    ///
    /// # Errors
    ///
    /// Returns the [`PackageRejection`] naming the first failed condition.
    pub fn verify_launchable(
        &self,
        digest: &PackageDigest,
        identity: &PackageIdentity,
    ) -> Result<(), PackageRejection> {
        let record = self.record(digest, identity)?;
        if !record.enabled() {
            return Err(PackageRejection::Disabled);
        }
        self.ensure_not_revoked(&record)?;
        self.ready_root(digest).map(|_root| ())
    }

    /// Refuses a catalog-authorized package whose digest a recorded catalog
    /// revoked.
    ///
    /// Packages the owner trusts by explicit digest or by link are not
    /// subject to a catalog's revocations. A revocation set that cannot be
    /// read refuses every catalog-authorized package: enforcement fails
    /// closed.
    ///
    /// # Errors
    ///
    /// Returns [`PackageRejection::Revoked`] for a revoked digest and
    /// [`PackageRejection::Registry`] when the set cannot be read.
    pub fn ensure_not_revoked(
        &self,
        record: &package::registry::PackageRecord,
    ) -> Result<(), PackageRejection> {
        if record.source() != package::registry::PackageSource::Official {
            return Ok(());
        }
        let revoked = self
            .registry
            .revoked_digests()
            .map_err(PackageRejection::Registry)?;
        if revoked.contains(record.digest()) {
            Err(PackageRejection::Revoked)
        } else {
            Ok(())
        }
    }

    /// Whether `digest` is revoked for the record installed under `identity`.
    ///
    /// # Errors
    ///
    /// The errors of [`Self::ensure_not_revoked`] other than the revocation
    /// itself, and the record errors of [`Self::verify_launchable`].
    pub fn is_revoked(
        &self,
        digest: &PackageDigest,
        identity: &PackageIdentity,
    ) -> Result<bool, PackageRejection> {
        let record = self.record(digest, identity)?;
        match self.ensure_not_revoked(&record) {
            Ok(()) => Ok(false),
            Err(PackageRejection::Revoked) => Ok(true),
            Err(other) => Err(other),
        }
    }

    /// Which of `pins` are revoked, in the order given.
    ///
    /// Reads the registry record once and the revocation set at most once,
    /// however many pins are asked about. A pin that is not registered, or is
    /// registered under another identity, is not revoked.
    ///
    /// # Errors
    ///
    /// Returns [`PackageRejection::Registry`] when the registry record or the
    /// revocation set cannot be read.
    pub fn revoked_pins(
        &self,
        pins: &[(PackageDigest, PackageIdentity)],
    ) -> Result<Vec<bool>, PackageRejection> {
        let state = self.registry_state().map_err(PackageRejection::Registry)?;
        let mut revoked: Option<package::revoked_digests::RevokedDigests> = None;
        let mut verdicts = Vec::with_capacity(pins.len());
        for (digest, identity) in pins {
            let catalog_authorized = state.package(digest).is_some_and(|record| {
                record.identity() == identity
                    && record.source() == package::registry::PackageSource::Official
            });
            if !catalog_authorized {
                verdicts.push(false);
                continue;
            }
            let set = match &revoked {
                Some(set) => set,
                None => revoked.insert(
                    self.registry
                        .revoked_digests()
                        .map_err(PackageRejection::Registry)?,
                ),
            };
            verdicts.push(set.contains(digest));
        }
        Ok(verdicts)
    }

    /// Whether the registry records `digest` under `identity`, enabled or not.
    ///
    /// Reads the registry record only; it does not verify the package root.
    #[must_use]
    pub fn is_recorded(&self, digest: &PackageDigest, identity: &PackageIdentity) -> bool {
        self.record(digest, identity).is_ok()
    }

    /// The record of `digest`, checked against the expected identity.
    fn record(
        &self,
        digest: &PackageDigest,
        identity: &PackageIdentity,
    ) -> Result<package::registry::PackageRecord, PackageRejection> {
        let state = self.registry_state().map_err(PackageRejection::Registry)?;
        let record = state
            .package(digest)
            .ok_or(PackageRejection::NotRegistered)?;
        if record.identity() == identity {
            Ok(record.clone())
        } else {
            Err(PackageRejection::IdentityMismatch)
        }
    }

    /// Loads the definition of exactly the package `digest`, recorded under
    /// `identity`, whether or not it is enabled or selected.
    ///
    /// The definition must name `runtime_id`. A session pinned to a package
    /// resolves through this method, so a newer selected version, a disabled
    /// package or a built-in with the same runtime id never stands in.
    ///
    /// # Errors
    ///
    /// Returns the [`PackageRejection`] when the package is not installed,
    /// its root fails verification, or the descriptor does not describe
    /// `runtime_id` under `identity`.
    ///
    /// The record is read and the root verified on every call; the compiled
    /// definition is shared by every caller of the same digest.
    pub fn load_pinned(
        &self,
        runtime_id: &RuntimeId,
        digest: &PackageDigest,
        identity: &PackageIdentity,
    ) -> Result<Arc<RuntimeDefinition>, PackageRejection> {
        let record = self.record(digest, identity)?;
        let definition = self.load_definition(&record)?;
        if definition.runtime_id() == runtime_id {
            Ok(definition)
        } else {
            Err(PackageRejection::IdentityMismatch)
        }
    }

    /// How many package roots this store has verified.
    #[cfg(test)]
    pub(crate) fn root_verifications(&self) -> u64 {
        self.verifications.load(Ordering::Relaxed)
    }

    /// The threads that verified a package root, in order.
    #[cfg(test)]
    pub(crate) fn verifying_threads(&self) -> Vec<std::thread::ThreadId> {
        self.verifying_threads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// How many registry records this store has read.
    #[cfg(test)]
    pub(crate) fn registry_state_reads(&self) -> u64 {
        self.state_reads.load(Ordering::Relaxed)
    }

    /// How many definitions the cache holds.
    #[cfg(test)]
    pub(crate) fn cached_definitions(&self) -> usize {
        self.definitions.lock().len()
    }

    /// Drops the cached definitions of packages the registry no longer
    /// records under the identity they were built for.
    ///
    /// Called when the runtime registry reloads. A registry record that
    /// cannot be read leaves the cache alone.
    pub fn prune_definitions(&self) {
        let Ok(state) = self.registry_state() else {
            return;
        };
        self.definitions.lock().retain(|digest, definition| {
            state
                .package(digest)
                .is_some_and(|record| built_for(definition, record.identity()))
        });
        self.commands
            .lock()
            .retain(|digest, (identity, _commands)| {
                state
                    .package(digest)
                    .is_some_and(|record| record.identity() == identity)
            });
    }

    /// The commands the package `digest`, recorded under `identity`, exports.
    ///
    /// The descriptor is read from the verified root on the first call for a
    /// digest and held afterwards, so a later call does not touch the disk.
    ///
    /// # Errors
    ///
    /// Returns the [`PackageRejection`] of [`Self::read_descriptor`] on a miss.
    pub fn commands(
        &self,
        digest: &PackageDigest,
        identity: &PackageIdentity,
    ) -> Result<Arc<[CommandInfo]>, PackageRejection> {
        if let Some((held, commands)) = self.commands.lock().get(digest) {
            if held == identity {
                return Ok(Arc::clone(commands));
            }
        }
        let commands: Arc<[CommandInfo]> =
            self.read_descriptor(digest, identity)?.commands().into();
        self.commands
            .lock()
            .insert(digest.clone(), (identity.clone(), Arc::clone(&commands)));
        Ok(commands)
    }

    /// Verifies the root of `digest` again and returns where its files are,
    /// for resolving a program a command runs.
    ///
    /// # Errors
    ///
    /// Returns the [`PackageRejection`] when the package is not installed or
    /// its root fails verification.
    pub fn verified_files_path(
        &self,
        digest: &PackageDigest,
    ) -> Result<std::path::PathBuf, PackageRejection> {
        self.ready_root(digest)
            .map(|root| root.files_path().to_path_buf())
    }

    /// Loads the definition of exactly the package `digest` for a host
    /// profile that binds it by package id and digest.
    ///
    /// The record found by `digest` must belong to the package `package`;
    /// the version is whatever the record holds, because a profile pins the
    /// archive digest and not a version label. The rest is
    /// [`Self::load_pinned`]: enablement and selection are not consulted.
    ///
    /// # Errors
    ///
    /// Returns [`PackageRejection::NotRegistered`] for an unknown digest,
    /// [`PackageRejection::IdentityMismatch`] when the digest belongs to
    /// another package or runtime, and the other rejections of
    /// [`Self::load_pinned`].
    pub fn load_bound(
        &self,
        runtime_id: &RuntimeId,
        digest: &PackageDigest,
        package: &PackageId,
    ) -> Result<Arc<RuntimeDefinition>, PackageRejection> {
        let state = self.registry_state().map_err(PackageRejection::Registry)?;
        let record = state
            .package(digest)
            .ok_or(PackageRejection::NotRegistered)?;
        if record.identity().id != *package {
            return Err(PackageRejection::IdentityMismatch);
        }
        let identity = record.identity().clone();
        self.load_pinned(runtime_id, digest, &identity)
    }

    /// Verifies the root of `digest` and builds its definition, whatever
    /// runtime id it claims.
    ///
    /// # Errors
    ///
    /// Returns the [`PackageRejection`] when the package is not installed, its
    /// root fails verification, the descriptor is missing or invalid, or it
    /// names another package identity than `identity`.
    pub fn read_definition(
        &self,
        digest: &PackageDigest,
        identity: &PackageIdentity,
    ) -> Result<RuntimeDefinition, PackageRejection> {
        let root = self.ready_root(digest)?;
        definition_of_root(&root, digest, identity)
    }

    /// Verifies the root of `digest` and reads everything its descriptor
    /// exports: the runtime, the commands, or both.
    ///
    /// # Errors
    ///
    /// Returns the [`PackageRejection`] when the package is not installed, its
    /// root fails verification, the descriptor is missing or invalid, or it
    /// names another package identity than `identity`.
    pub fn read_descriptor(
        &self,
        digest: &PackageDigest,
        identity: &PackageIdentity,
    ) -> Result<PackageDescriptor, PackageRejection> {
        let root = self.ready_root(digest)?;
        let descriptor = descriptor_from_files(&RootFiles(&root), digest)?;
        if descriptor.identity() == identity {
            Ok(descriptor)
        } else {
            Err(PackageRejection::IdentityMismatch)
        }
    }

    /// The verified directory of the files a context package exports.
    ///
    /// The root is verified against its archive digest on this call, and the
    /// descriptor must declare `identity` and a `[context]` export.
    ///
    /// # Errors
    ///
    /// Returns the [`PackageRejection`] when the package is not installed, its
    /// root fails verification, the descriptor is invalid or names another
    /// identity, or the package exports no context
    /// ([`PackageRejection::ContextMissing`]).
    pub fn context_dir(
        &self,
        digest: &PackageDigest,
        identity: &PackageIdentity,
    ) -> Result<std::path::PathBuf, PackageRejection> {
        let root = self.ready_root(digest)?;
        let descriptor = descriptor_from_files(&RootFiles(&root), digest)?;
        if descriptor.identity() != identity {
            return Err(PackageRejection::IdentityMismatch);
        }
        let dir = descriptor
            .context_dir()
            .ok_or(PackageRejection::ContextMissing)?;
        Ok(root.files_path().join(dir))
    }

    /// The integration handler a recorded package's descriptor names, read
    /// from a verified root without requiring the current descriptor shape.
    ///
    /// A descriptor written before `[integration] hook_schema` existed names
    /// only the handler and no longer parses as a definition, yet a worker
    /// launched under it can still be live. Only the package identity and the
    /// handler id are read; nothing else of the descriptor is trusted.
    ///
    /// # Errors
    ///
    /// Returns the [`PackageRejection`] when the package is not installed
    /// under `identity`, its root fails verification, or the descriptor is
    /// missing, oversized, malformed, or names another package identity.
    pub fn read_legacy_integration_handler(
        &self,
        digest: &PackageDigest,
        identity: &PackageIdentity,
    ) -> Result<Option<HandlerId>, PackageRejection> {
        self.record(digest, identity)?;
        let root = self.ready_root(digest)?;
        let files = RootFiles(&root);
        let size = files
            .size(RUNTIME_DESCRIPTOR_PATH)
            .ok_or(PackageRejection::DescriptorMissing)?;
        if size > u64::try_from(MAX_DEFINITION_BYTES).unwrap_or(u64::MAX) {
            return Err(PackageRejection::Descriptor(DefinitionError::TooLarge));
        }
        let bytes = files
            .read(RUNTIME_DESCRIPTOR_PATH)
            .map_err(PackageRejection::Root)?;
        let malformed = || PackageRejection::Descriptor(DefinitionError::Malformed { line: None });
        let text = std::str::from_utf8(&bytes).map_err(|_error| malformed())?;
        let raw: LegacyDescriptor = toml::from_str(text).map_err(|_error| malformed())?;
        let declared = PackageIdentity {
            id: PackageId::parse(&raw.id).map_err(|_error| malformed())?,
            version: protocol::PackageVersion::parse(&raw.version).map_err(|_error| malformed())?,
        };
        if declared != *identity {
            return Err(PackageRejection::IdentityMismatch);
        }
        raw.integration
            .map(|integration| HandlerId::parse(&integration.handler, "integration.handler"))
            .transpose()
            .map_err(PackageRejection::Descriptor)
    }

    /// [`Self::read_definition`] for a package a fresh launch may use, shared
    /// by every caller of the same digest.
    ///
    /// The root is verified on every call and the definition is compiled from
    /// it only when the cache holds none. A reserved runtime id is served only
    /// by a package the signed official catalog authorized when it was
    /// installed; the current `record` decides that on every call, cached or
    /// not, and every other package that claims one is refused outright.
    fn load_definition(
        &self,
        record: &package::registry::PackageRecord,
    ) -> Result<Arc<RuntimeDefinition>, PackageRejection> {
        let root = self.ready_root(record.digest())?;
        let definition =
            self.definitions
                .get_or_build(record.digest(), record.identity(), || {
                    definition_of_root(&root, record.digest(), record.identity())
                })?;
        if is_reserved(definition.runtime_id()) && !may_serve_reserved(record, &definition) {
            return Err(PackageRejection::ReservedRuntimeId);
        }
        Ok(definition)
    }
}

/// Whether the package of `record` may serve the reserved runtime id of
/// `definition`: only a catalog-authorized package, and never the shell.
#[must_use]
pub(crate) fn may_serve_reserved(
    record: &package::registry::PackageRecord,
    definition: &RuntimeDefinition,
) -> bool {
    matches!(record.source(), package::registry::PackageSource::Official)
        && definition.runtime_id().as_str() != protocol::RuntimeId::SHELL
}

/// Builds the definition of a verified `root`, checking that it declares
/// `identity`.
fn definition_of_root(
    root: &VerifiedRoot,
    digest: &PackageDigest,
    identity: &PackageIdentity,
) -> Result<RuntimeDefinition, PackageRejection> {
    let definition = definition_from_files(&RootFiles(root), digest)?;
    if built_for(&definition, identity) {
        Ok(definition)
    } else {
        Err(PackageRejection::IdentityMismatch)
    }
}

/// Builds everything a package archive's descriptor exports, from the archive
/// entries alone.
///
/// Installation validates a package with this before anything is extracted or
/// recorded, so the daemon never records a package whose descriptor it would
/// reject. It runs the parser [`PackageStore::read_descriptor`] runs.
///
/// # Errors
///
/// Returns [`PackageRejection::DescriptorMissing`] without a `runtime.toml`
/// and [`PackageRejection::Descriptor`] for every invalid descriptor. A
/// reserved runtime id is refused where the package is served, not here.
pub fn descriptor_from_archive(
    entries: &[ArchiveEntry],
    digest: &PackageDigest,
) -> Result<PackageDescriptor, PackageRejection> {
    descriptor_from_files(&ArchiveFiles(entries), digest)
}

/// Builds the definition a package archive declares, from the archive entries
/// alone.
///
/// Installation validates a package with this before anything is extracted or
/// recorded, so the daemon never records a package whose descriptor it would
/// reject. It runs the same parser as [`PackageStore::read_definition`]. The
/// returned definition's binding carries the package identity the descriptor
/// declares.
///
/// # Errors
///
/// Returns [`PackageRejection::RuntimeMissing`] for a descriptor that exports
/// commands only, and the errors of [`descriptor_from_archive`] otherwise.
pub fn definition_from_archive(
    entries: &[ArchiveEntry],
    digest: &PackageDigest,
) -> Result<RuntimeDefinition, PackageRejection> {
    definition_from_files(&ArchiveFiles(entries), digest)
}

/// Read access to the files of a package, either a verified root on disk or
/// the entries of a verified archive in memory.
trait PackageFiles {
    /// Size of the file at `path`, `None` when the package has no such file.
    fn size(&self, path: &str) -> Option<u64>;

    /// Whether the manifest marks the file at `path` executable, `None` when
    /// the package has no such file.
    fn executable(&self, path: &str) -> Option<bool>;

    /// Contents of the file at `path`.
    fn read(&self, path: &str) -> Result<Vec<u8>, VerifyError>;

    /// Whether the package lists a file below the directory `dir`.
    fn lists_under(&self, dir: &str) -> bool;
}

/// The files of a verified root; every read re-verifies the tree.
struct RootFiles<'a>(&'a VerifiedRoot);

impl PackageFiles for RootFiles<'_> {
    fn size(&self, path: &str) -> Option<u64> {
        self.0
            .files()
            .iter()
            .find(|file| file.path == path)
            .map(|file| file.size)
    }

    fn executable(&self, path: &str) -> Option<bool> {
        self.0
            .files()
            .iter()
            .find(|file| file.path == path)
            .map(|file| file.executable)
    }

    fn read(&self, path: &str) -> Result<Vec<u8>, VerifyError> {
        self.0.read_file(path)
    }

    fn lists_under(&self, dir: &str) -> bool {
        self.0.files().iter().any(|file| {
            file.path
                .strip_prefix(dir)
                .is_some_and(|rest| rest.starts_with('/'))
        })
    }
}

/// The entries of an archive the package crate already verified.
struct ArchiveFiles<'a>(&'a [ArchiveEntry]);

impl PackageFiles for ArchiveFiles<'_> {
    fn size(&self, path: &str) -> Option<u64> {
        self.0
            .iter()
            .find(|entry| entry.path == path)
            .and_then(|entry| u64::try_from(entry.contents.len()).ok())
    }

    fn executable(&self, path: &str) -> Option<bool> {
        self.0
            .iter()
            .find(|entry| entry.path == path)
            .map(|entry| entry.executable)
    }

    fn read(&self, path: &str) -> Result<Vec<u8>, VerifyError> {
        self.0
            .iter()
            .find(|entry| entry.path == path)
            .map(|entry| entry.contents.clone())
            .ok_or(VerifyError::UnknownPath)
    }

    fn lists_under(&self, dir: &str) -> bool {
        self.0.iter().any(|entry| {
            entry
                .path
                .strip_prefix(dir)
                .is_some_and(|rest| rest.starts_with('/'))
        })
    }
}

/// The fields of a runtime descriptor the legacy handler lookup reads; every
/// other key is ignored.
#[derive(serde::Deserialize)]
struct LegacyDescriptor {
    id: String,
    version: String,
    integration: Option<LegacyIntegration>,
}

#[derive(serde::Deserialize)]
struct LegacyIntegration {
    handler: String,
}

/// Parses the runtime a package descriptor exports.
///
/// A descriptor that exports commands only has no runtime:
/// [`PackageRejection::RuntimeMissing`].
fn definition_from_files(
    files: &impl PackageFiles,
    digest: &PackageDigest,
) -> Result<RuntimeDefinition, PackageRejection> {
    descriptor_from_files(files, digest)?
        .into_runtime()
        .ok_or(PackageRejection::RuntimeMissing)
}

/// Parses the descriptor of a package: its runtime, its commands, or both.
fn descriptor_from_files(
    files: &impl PackageFiles,
    digest: &PackageDigest,
) -> Result<PackageDescriptor, PackageRejection> {
    let size = files
        .size(RUNTIME_DESCRIPTOR_PATH)
        .ok_or(PackageRejection::DescriptorMissing)?;
    if size > u64::try_from(MAX_DEFINITION_BYTES).unwrap_or(u64::MAX) {
        return Err(PackageRejection::Descriptor(DefinitionError::TooLarge));
    }
    let bytes = files
        .read(RUNTIME_DESCRIPTOR_PATH)
        .map_err(PackageRejection::Root)?;
    let text = std::str::from_utf8(&bytes).map_err(|_error| {
        PackageRejection::Descriptor(DefinitionError::Malformed { line: None })
    })?;
    parse_descriptor(text, digest, files).map_err(PackageRejection::Descriptor)
}

fn parse_descriptor(
    text: &str,
    digest: &PackageDigest,
    files: &impl PackageFiles,
) -> Result<PackageDescriptor, DefinitionError> {
    let document: toml::Table = toml::from_str(text).map_err(|error| malformed_at(text, &error))?;
    let executable = |path: &str| files.executable(path);
    match classify(&document, &FeatureTables::PRODUCTION)? {
        Exports::CommandsOnly => {
            parse_commands_only(text, &document, &FeatureTables::PRODUCTION, executable)
        }
        Exports::Context => {
            parse_context_only(text, &document, &FeatureTables::PRODUCTION, |dir| {
                files.lists_under(dir)
            })
        }
        Exports::Runtime => {
            let definition = RuntimeDefinition::from_toml(
                text,
                |package| DefinitionOrigin::Package {
                    package,
                    digest: digest.clone(),
                },
                |name| detection_manifest(files, name),
            )?;
            let definition = attach_sandbox_files(definition, files)?;
            let commands = commands_of(&document, executable)?;
            let setup = setup_of(&document, executable)?;
            let BindingProvenance::Package { package, .. } = &definition.binding().provenance
            else {
                return Err(DefinitionError::Malformed { line: None });
            };
            let identity = package.clone();
            Ok(PackageDescriptor::with_exports(
                identity, definition, commands, setup,
            ))
        }
    }
}

/// Reads every `[[sandbox.file]]` source from the verified package and
/// attaches its bytes to the definition's sandbox recipe.
fn attach_sandbox_files(
    definition: RuntimeDefinition,
    files: &impl PackageFiles,
) -> Result<RuntimeDefinition, DefinitionError> {
    let Some(recipe) = definition.sandbox() else {
        return Ok(definition);
    };
    if recipe.files().is_empty() {
        return Ok(definition);
    }
    let mut contents = BTreeMap::new();
    for entry in recipe.files() {
        if contents.contains_key(entry.source()) {
            continue;
        }
        let size = files.size(entry.source()).ok_or(DefinitionError::Field {
            field: "sandbox.file.source",
            reason: "does not name a file in the package",
        })?;
        if size > u64::try_from(super::sandbox::MAX_SANDBOX_FILE_BYTES).unwrap_or(u64::MAX) {
            return Err(DefinitionError::Field {
                field: "sandbox.file.source",
                reason: "exceeds 64 KiB",
            });
        }
        let bytes = files
            .read(entry.source())
            .map_err(|_error| DefinitionError::Field {
                field: "sandbox.file.source",
                reason: "could not be read from the verified package",
            })?;
        let text = std::str::from_utf8(&bytes).map_err(|_error| DefinitionError::Field {
            field: "sandbox.file.source",
            reason: "must be valid UTF-8",
        })?;
        super::sandbox::validate_file_placeholders(text, "sandbox.file.source")?;
        contents.insert(entry.source().to_owned(), bytes);
    }
    Ok(definition.with_sandbox_files(contents))
}

/// Resolves the `detect_manifest` a package descriptor names: a package file,
/// parsed as a detection manifest.
fn detection_manifest(
    files: &impl PackageFiles,
    name: &str,
) -> Result<Arc<Manifest>, DefinitionError> {
    let bytes = files.read(name).map_err(|error| match error {
        VerifyError::UnknownPath => DefinitionError::UnknownManifest,
        _ => DefinitionError::Field {
            field: "detect_manifest",
            reason: "could not be read from the verified package",
        },
    })?;
    let invalid = |detail: &str| DefinitionError::InvalidManifest {
        field: "detect_manifest",
        detail: crate::detect::bounded_diagnostic(detail),
    };
    let text =
        std::str::from_utf8(&bytes).map_err(|_error| invalid("the file is not UTF-8 text"))?;
    Manifest::parse_str(text)
        .map(Arc::new)
        .map_err(|error| invalid(&error.diagnostic(text)))
}

/// A selected, enabled package whose definition loaded.
struct Loaded {
    digest: PackageDigest,
    identity: PackageIdentity,
    /// Whether the signed official catalog authorized the package.
    official: bool,
    definition: RuntimeDefinition,
}

/// The verified files of a context package.
#[derive(Debug, Clone)]
pub struct ContextDir {
    /// Absolute directory of the exported files.
    pub dir: std::path::PathBuf,
    /// Identity of the package.
    pub identity: PackageIdentity,
    /// Archive digest of the package.
    pub digest: PackageDigest,
}

/// Why a context package cannot be used.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum ContextError {
    /// No package of the id is installed and selected.
    #[error("the context package is not installed")]
    NotInstalled,
    /// A package of the id is installed but none is selected.
    #[error("the context package is installed but not selected")]
    NotSelected,
    /// The selected package is disabled.
    #[error("the context package is disabled")]
    Disabled,
    /// The lookup task failed before it answered.
    #[error("the context package lookup failed")]
    LookupFailed,
    /// The package root or descriptor cannot be used.
    #[error("the context package cannot be used: {0}")]
    Rejected(PackageRejection),
}

/// Supplies the runtimes of installed, enabled and selected packages.
#[derive(Debug, Clone)]
pub struct PackageSource {
    store: PackageStore,
}

impl PackageSource {
    /// Creates a source over `store`.
    #[must_use]
    pub fn new(store: PackageStore) -> Self {
        Self { store }
    }

    /// The store the source reads.
    #[must_use]
    pub fn store(&self) -> &PackageStore {
        &self.store
    }

    /// The verified directory of the context package `id`: the selected,
    /// enabled package of that id.
    ///
    /// # Errors
    ///
    /// [`ContextError::NotInstalled`] without a selected package of that id,
    /// [`ContextError::Disabled`] when it is disabled, and
    /// [`ContextError::Rejected`] when its digest is revoked or its root,
    /// descriptor or context export is unusable.
    pub fn context_dir(&self, id: &protocol::PackageId) -> Result<ContextDir, ContextError> {
        let state = self
            .store
            .registry_state()
            .map_err(|error| ContextError::Rejected(PackageRejection::Registry(error)))?;
        let record = state
            .packages()
            .iter()
            .find(|record| {
                &record.identity().id == id && state.selected(id) == Some(record.digest())
            })
            .ok_or_else(|| {
                if state
                    .packages()
                    .iter()
                    .any(|record| &record.identity().id == id)
                {
                    ContextError::NotSelected
                } else {
                    ContextError::NotInstalled
                }
            })?;
        if !record.enabled() {
            return Err(ContextError::Disabled);
        }
        self.store
            .ensure_not_revoked(record)
            .map_err(ContextError::Rejected)?;
        let dir = self
            .store
            .context_dir(record.digest(), record.identity())
            .map_err(ContextError::Rejected)?;
        Ok(ContextDir {
            dir,
            identity: record.identity().clone(),
            digest: record.digest().clone(),
        })
    }

    /// The verified directory of the files of the context package `id` at
    /// `digest`: an installed, enabled package of that id, selected or not.
    ///
    /// # Errors
    ///
    /// [`ContextError::NotInstalled`] without a package of that id at `digest`,
    /// [`ContextError::Disabled`] when it is disabled, and
    /// [`ContextError::Rejected`] when its digest is revoked or its root,
    /// descriptor or context export is unusable.
    pub fn context_dir_at(
        &self,
        id: &protocol::PackageId,
        digest: &PackageDigest,
    ) -> Result<ContextDir, ContextError> {
        let state = self
            .store
            .registry_state()
            .map_err(|error| ContextError::Rejected(PackageRejection::Registry(error)))?;
        let record = state
            .package(digest)
            .filter(|record| &record.identity().id == id)
            .ok_or(ContextError::NotInstalled)?;
        if !record.enabled() {
            return Err(ContextError::Disabled);
        }
        self.store
            .ensure_not_revoked(record)
            .map_err(ContextError::Rejected)?;
        let dir = self
            .store
            .context_dir(record.digest(), record.identity())
            .map_err(ContextError::Rejected)?;
        Ok(ContextDir {
            dir,
            identity: record.identity().clone(),
            digest: record.digest().clone(),
        })
    }

    /// Loads the definition of every selected, enabled package.
    ///
    /// Each package root is re-verified before its descriptor is read. A
    /// package that fails is reported in [`PackageLoad::rejected`] and left
    /// out; it never fails the load of another package. A runtime id two
    /// packages claim is refused for both, so the outcome does not depend on
    /// install order, and a reserved id is refused unless the package is
    /// catalog-authorized.
    ///
    /// # Errors
    ///
    /// Returns the registry error when the registry record itself cannot be
    /// read; no package is loaded then.
    pub fn load_report(&self) -> Result<PackageLoad, RegistryError> {
        let state = self.store.registry_state()?;
        let mut loaded: Vec<Loaded> = Vec::new();
        let mut rejected = Vec::new();
        for record in state.packages() {
            let selected = state.selected(&record.identity().id) == Some(record.digest());
            if !record.enabled() || !selected {
                continue;
            }
            let official = matches!(record.source(), package::registry::PackageSource::Official);
            match self.store.load_definition(record) {
                Ok(definition) => {
                    loaded.push(Loaded {
                        digest: record.digest().clone(),
                        identity: record.identity().clone(),
                        official,
                        // A clone shares the compiled manifest with the pin cache.
                        definition: RuntimeDefinition::clone(&definition),
                    });
                }
                // A package that exports commands only serves no runtime and
                // has nothing to reject.
                Err(PackageRejection::RuntimeMissing) => {}
                Err(reason) => rejected.push(RejectedPackage {
                    digest: record.digest().clone(),
                    identity: record.identity().clone(),
                    reason,
                    official,
                }),
            }
        }
        let mut claims: BTreeMap<RuntimeId, usize> = BTreeMap::new();
        for entry in &loaded {
            *claims
                .entry(entry.definition.runtime_id().clone())
                .or_default() += 1;
        }
        let mut definitions = Vec::with_capacity(loaded.len());
        let mut official = Vec::new();
        for entry in loaded {
            if claims
                .get(entry.definition.runtime_id())
                .copied()
                .unwrap_or(0)
                > 1
            {
                rejected.push(RejectedPackage {
                    digest: entry.digest,
                    identity: entry.identity,
                    reason: PackageRejection::RuntimeIdConflict,
                    official: entry.official,
                });
            } else if entry.official {
                official.push(entry.definition);
            } else {
                definitions.push(entry.definition);
            }
        }
        Ok(PackageLoad {
            definitions,
            official,
            rejected,
        })
    }
}
