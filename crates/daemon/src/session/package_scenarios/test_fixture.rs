//! Fixtures of the package lifecycle tests: real archives, a real plugin root
//! and a session registry over a host that serves it.

// Rust guideline compliant 2026-10-05

use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use package::{build_archive, read_archive, ArchiveEntry, Limits, PackageDigest};
use protocol::{PackageInstallParams, PackageTrust, RuntimeId};

use crate::agent::host::fixture::{pi_shaped_document, PI_SHAPED_NO_CHECK};
use crate::agent::host::{BuiltinSource, PackageSource, PackageStore, RuntimeHost};
use crate::catalog_anchor::CatalogTrust;
use crate::packages::HostTrustAnchor;
use crate::session::tests::{hermetic_shell, temp_dir};
use crate::session::{SessionRegistry, SessionRegistryConfig};

/// Detection manifest every fixture package ships.
const DETECT_MANIFEST: &str = r#"[[rules]]
id = "idle_prompt"
state = "idle"
priority = 100
region = "whole_recent"
any = [{ contains = "ready" }]
"#;

/// Package id of the default fixture package.
pub(crate) const PACKAGE: &str = "acme.runtime.pi";

/// Runtime id of the default fixture package.
pub(crate) const RUNTIME: &str = "pi";

/// Program of a fixture package that is never launched.
pub(crate) const INERT_PROGRAM: &str = "/bin/sh";

/// A real package archive.
#[derive(Clone)]
pub(crate) struct Package {
    pub(crate) bytes: Vec<u8>,
    pub(crate) digest: PackageDigest,
}

impl Package {
    /// Builds the archive of a package `package` at `version` serving
    /// `runtime`, launching `program`.
    pub(super) fn build(package: &str, version: &str, runtime: &str, program: &str) -> Self {
        Self::build_with(package, version, runtime, program, None)
    }

    /// Like [`Self::build`], declaring `integration` as the handler id and the
    /// hook schema id of the descriptor's `[integration]` table.
    pub(super) fn build_with(
        package: &str,
        version: &str,
        runtime: &str,
        program: &str,
        integration: Option<(&str, &str)>,
    ) -> Self {
        let mut document = pi_shaped_document(Path::new(program), PI_SHAPED_NO_CHECK)
            .replace("id = \"acme.runtime.pi\"", &format!("id = \"{package}\""))
            .replace("version = \"1.0.0\"", &format!("version = \"{version}\""))
            .replace("id = \"pi\"", &format!("id = \"{runtime}\""))
            .replace(
                "detect_manifest = \"any\"",
                "detect_manifest = \"detect.toml\"",
            );
        if let Some((handler, schema)) = integration {
            let _ = write!(
                document,
                "\n[integration]\nhandler = \"{handler}\"\nhook_schema = \"{schema}\"\n{}",
                crate::agent::host::fixture::config_home_table(handler),
            );
        }
        Self::from_entries(&files(document))
    }

    /// A Pi-shaped package that names the launch hook and requires its
    /// feature, so a 1.4.0-style version without an integration can be compared
    /// with it in selection scenarios.
    pub(super) fn pi_launch_hook(version: &str) -> Self {
        let mut document = pi_shaped_document(Path::new(INERT_PROGRAM), PI_SHAPED_NO_CHECK)
            .replace("version = \"1.0.0\"", &format!("version = \"{version}\""))
            .replace(
                "runtime_api = 1",
                "runtime_api = 1\nrequires = [\"integration-pi-launch-hook-v1\"]",
            )
            .replace(
                "detect_manifest = \"any\"",
                "detect_manifest = \"detect.toml\"",
            );
        let _ = write!(
            document,
            "\n[integration]\nhandler = \"pi-launch-hook-v1\"\nhook_schema = \"identity-prompt-v1\"\n"
        );
        Self::with_descriptor(&document)
    }

    /// Like [`Self::build`], shipping `manifest` as its detection manifest.
    pub(super) fn build_with_detect(
        package: &str,
        version: &str,
        runtime: &str,
        program: &str,
        manifest: &str,
    ) -> Self {
        let base = Self::build(package, version, runtime, program);
        let mut entries = read_archive(&base.bytes, &Limits::DEFAULT)
            .expect("the fixture archive reads")
            .entries()
            .to_vec();
        for entry in &mut entries {
            if entry.path == "detect.toml" {
                entry.contents = manifest.as_bytes().to_vec();
            }
        }
        Self::from_entries(&entries)
    }

    /// The default package at 1.0.0.
    pub(crate) fn pi() -> Self {
        Self::build(PACKAGE, "1.0.0", RUNTIME, INERT_PROGRAM)
    }

    /// Builds the archive of arbitrary entries.
    pub(super) fn from_entries(entries: &[ArchiveEntry]) -> Self {
        let bytes = build_archive(entries, &Limits::DEFAULT).expect("the fixture archive builds");
        let digest = read_archive(&bytes, &Limits::DEFAULT)
            .expect("the fixture archive reads")
            .digest()
            .clone();
        Self { bytes, digest }
    }

    /// An archive whose descriptor is `document`.
    pub(super) fn with_descriptor(document: &str) -> Self {
        Self::from_entries(&files(document.to_owned()))
    }

    /// An archive without a runtime descriptor.
    pub(super) fn without_descriptor() -> Self {
        Self::from_entries(&[ArchiveEntry {
            path: "detect.toml".to_owned(),
            contents: DETECT_MANIFEST.as_bytes().to_vec(),
            executable: false,
        }])
    }
}

/// Package id of the command-only fixture package.
pub(super) const COMMANDS_PACKAGE: &str = "means.fleet-state";

/// One peer-exposed command whose program is [`COMMAND_PROGRAM`].
pub(super) const HOST_STATE_COMMAND: &str = r#"
[commands.host-state]
program = "bin/fleet-state"
args = ["--json"]
expose = "peers"
"#;

/// Package-relative path of the executable the fixture commands run.
pub(super) const COMMAND_PROGRAM: &str = "bin/fleet-state";

/// Package-relative path of a fixture file that is not executable.
pub(super) const PLAIN_FILE: &str = "bin/plain";

impl Package {
    /// A package that exports commands only: `commands` after the descriptor
    /// header, with [`COMMAND_PROGRAM`] executable and [`PLAIN_FILE`] not.
    pub(super) fn commands_only(package: &str, version: &str, commands: &str) -> Self {
        Self::with_descriptor_and_command_files(&commands_document(
            package, version, true, commands,
        ))
    }

    /// An archive whose descriptor is `document`, next to the command fixture
    /// files.
    pub(super) fn with_descriptor_and_command_files(document: &str) -> Self {
        let mut entries = vec![ArchiveEntry {
            path: "runtime.toml".to_owned(),
            contents: document.as_bytes().to_vec(),
            executable: false,
        }];
        entries.extend(command_files());
        Self::from_entries(&entries)
    }

    /// Like [`Self::build`], also exporting `commands`.
    pub(super) fn build_with_commands(
        package: &str,
        version: &str,
        runtime: &str,
        program: &str,
        commands: &str,
    ) -> Self {
        let base = Self::build(package, version, runtime, program);
        let mut entries = read_archive(&base.bytes, &Limits::DEFAULT)
            .expect("the fixture archive reads")
            .entries()
            .to_vec();
        for entry in &mut entries {
            if entry.path == "runtime.toml" {
                let text = String::from_utf8(entry.contents.clone()).expect("utf-8 descriptor");
                let text = text.replacen(
                    "runtime_api = 1\n",
                    "runtime_api = 1\nrequires = [\"package-commands-v1\"]\n",
                    1,
                );
                entry.contents = format!("{text}{commands}").into_bytes();
            }
        }
        entries.extend(command_files());
        Self::from_entries(&entries)
    }
}

impl Package {
    /// Like [`Self::build`], with `requires` added after `runtime_api` and
    /// `tables` appended to the descriptor, next to the command fixture files.
    pub(super) fn build_with_export(
        package: &str,
        version: &str,
        runtime: &str,
        requires: &str,
        tables: &str,
    ) -> Self {
        let base = Self::build(package, version, runtime, INERT_PROGRAM);
        let mut entries = read_archive(&base.bytes, &Limits::DEFAULT)
            .expect("the fixture archive reads")
            .entries()
            .to_vec();
        for entry in &mut entries {
            if entry.path == "runtime.toml" {
                let text = String::from_utf8(entry.contents.clone()).expect("utf-8 descriptor");
                let text = text.replacen(
                    "runtime_api = 1\n",
                    &format!("runtime_api = 1\nrequires = [{requires}]\n"),
                    1,
                );
                entry.contents = format!("{text}{tables}").into_bytes();
            }
        }
        entries.extend(command_files());
        Self::from_entries(&entries)
    }
}

/// A command-only descriptor: the header, `requires` when `gated`, then
/// `commands`.
pub(super) fn commands_document(
    package: &str,
    version: &str,
    gated: bool,
    commands: &str,
) -> String {
    let requires = if gated {
        "requires = [\"package-commands-v1\"]\n"
    } else {
        ""
    };
    format!(
        "schema = 1\nid = \"{package}\"\nversion = \"{version}\"\nruntime_api = 1\n{requires}{commands}"
    )
}

/// The programs the fixture commands name: one executable, one not.
pub(super) fn command_files() -> Vec<ArchiveEntry> {
    vec![
        ArchiveEntry {
            path: COMMAND_PROGRAM.to_owned(),
            contents: b"#!/bin/sh\necho ok\n".to_vec(),
            executable: true,
        },
        ArchiveEntry {
            path: PLAIN_FILE.to_owned(),
            contents: b"not a program\n".to_vec(),
            executable: false,
        },
    ]
}

/// The two files of a fixture package.
pub(super) fn files(document: String) -> Vec<ArchiveEntry> {
    vec![
        ArchiveEntry {
            path: "runtime.toml".to_owned(),
            contents: document.into_bytes(),
            executable: false,
        },
        ArchiveEntry {
            path: "detect.toml".to_owned(),
            contents: DETECT_MANIFEST.as_bytes().to_vec(),
            executable: false,
        },
    ]
}

/// Parameters of an explicit-digest install of `package` from `path`.
pub(crate) fn explicit(
    path: &str,
    package: &Package,
    enable: bool,
    select: bool,
) -> PackageInstallParams {
    PackageInstallParams {
        archive_path: path.to_owned(),
        trust: PackageTrust::ExplicitDigest {
            digest: package.digest.clone(),
        },
        enable,
        select,
        dry_run: false,
        accept_commands: false,
    }
}

/// A plugin root, a host serving it and a session registry over the host.
pub(crate) struct Fixture {
    pub(super) dir: PathBuf,
    pub(super) plugins: PathBuf,
    /// The agents directory the registry loads host profiles from.
    pub(super) agents: PathBuf,
    pub(super) host: RuntimeHost,
    pub(crate) registry: SessionRegistry,
    store_path: Option<PathBuf>,
}

impl Fixture {
    /// A fixture without a trust anchor and without a session store.
    pub(super) fn new(tag: &str) -> Self {
        Self::build(tag, CatalogTrust::Absent, None)
    }

    /// A fixture with a catalog trust anchor.
    pub(super) fn with_anchor(tag: &str, anchor: HostTrustAnchor) -> Self {
        Self::build(tag, CatalogTrust::Loaded(anchor), None)
    }

    /// A fixture whose catalog trust is `trust`.
    pub(super) fn with_trust(tag: &str, trust: CatalogTrust) -> Self {
        Self::build(tag, trust, None)
    }

    /// A fixture with a catalog trust anchor whose registry persists sessions
    /// to `store_path`.
    pub(super) fn with_anchor_and_store(
        tag: &str,
        anchor: HostTrustAnchor,
        store_path: PathBuf,
    ) -> Self {
        Self::build(tag, CatalogTrust::Loaded(anchor), Some(store_path))
    }

    /// A fixture whose registry persists sessions to `store_path`.
    pub(crate) fn with_store(tag: &str, store_path: PathBuf) -> Self {
        Self::build(tag, CatalogTrust::Absent, Some(store_path))
    }

    /// A fixture whose registry persists sessions to `store_path`. The
    /// retention policy is injected from `policy`, the way the operator's
    /// private file would load it.
    pub(crate) fn with_store_and_policy(
        tag: &str,
        store_path: PathBuf,
        policy: protocol::SessionRetentionPolicy,
    ) -> Self {
        let dir = crate::session::tests::temp_dir(tag);
        let fixture = Self::at(dir, CatalogTrust::Absent, Some(store_path), None);
        *fixture
            .registry
            .retention_policy_mut()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = policy;
        fixture
    }

    /// A second daemon over the plugin root, agents directory and session
    /// store of this fixture, as after a restart.
    pub(super) fn reopen(&self) -> Self {
        Self::at(
            self.dir.clone(),
            CatalogTrust::Absent,
            self.store_path.clone(),
            None,
        )
    }

    /// Like [`Self::reopen`], over the worker runtime and state roots of this
    /// fixture, so the second daemon finds the workers the first one started
    /// and can adopt them once this daemon has handed them over.
    ///
    /// Shutdown cancels reconnect watchers before this daemon releases worker
    /// controller leases for another instance to adopt.
    pub(super) async fn reopen_with_workers(&self) -> Self {
        self.reopen_with_workers_of(&self.registry).await
    }

    /// Like [`Self::reopen_with_workers`], adopting the workers `previous`
    /// started instead: `previous` stands for an earlier daemon over this
    /// fixture's directories and session store, such as one that compiles
    /// other runtimes in.
    pub(super) async fn reopen_with_workers_of(&self, previous: &SessionRegistry) -> Self {
        previous.begin_daemon_shutdown();
        let workers: Vec<_> = previous
            .inner
            .sessions
            .write()
            .await
            .values()
            .filter_map(|entry| match &entry.runtime {
                crate::session::RuntimeHandle::Worker(worker) => Some(worker.clone()),
                crate::session::RuntimeHandle::Unavailable(_) => None,
            })
            .collect();
        for worker in workers {
            worker
                .release_controller()
                .await
                .expect("hand the worker over");
        }
        let config = &previous.inner.config;
        let roots = config
            .worker_runtime_root
            .clone()
            .zip(config.worker_state_root.clone());
        // The restarted daemon trusts the catalogs this fixture's daemon trusts,
        // so a package installed through it is authorized the same way.
        Self::at(
            self.dir.clone(),
            self.registry.inner.config.catalog_trust.clone(),
            self.store_path.clone(),
            roots,
        )
    }

    fn build(tag: &str, trust: CatalogTrust, store_path: Option<PathBuf>) -> Self {
        Self::at(temp_dir(tag), trust, store_path, None)
    }

    fn at(
        dir: PathBuf,
        trust: CatalogTrust,
        store_path: Option<PathBuf>,
        worker_roots: Option<(PathBuf, PathBuf)>,
    ) -> Self {
        let (worker_runtime_root, worker_state_root) = worker_roots.unzip();
        let plugins = dir.join("plugins");
        let agents = dir.join("agents");
        let state = dir.join("state");
        for private in [&agents, &state] {
            fs::create_dir_all(private).expect("create a private fixture directory");
            fs::set_permissions(private, fs::Permissions::from_mode(0o700))
                .expect("secure a fixture directory");
        }
        let host = RuntimeHost::with_packages(
            BuiltinSource::new("/bin/sh"),
            PackageSource::new(PackageStore::open(&plugins).expect("the store opens")),
        )
        .expect("the host builds");
        let registry = SessionRegistry::new_with_runtimes(
            SessionRegistryConfig {
                shell_command: hermetic_shell(),
                stop_grace: std::time::Duration::from_millis(50),
                store_path: store_path.clone(),
                catalog_trust: trust,
                agents_dir: Some(agents.clone()),
                host_state_dir: Some(state),
                worker_runtime_root,
                worker_state_root,
                ..SessionRegistryConfig::default()
            },
            host.clone(),
        );
        Self {
            dir,
            plugins,
            agents,
            host,
            registry,
            store_path,
        }
    }

    /// Writes `bytes` as a file in the fixture directory and returns its
    /// absolute path.
    pub(super) fn write(&self, name: &str, bytes: &[u8]) -> String {
        let path = self.dir.join(name);
        fs::write(&path, bytes).expect("write the fixture file");
        path.to_str().expect("utf-8 path").to_owned()
    }

    /// Writes the host profile `name` with `text`, owner-private.
    pub(crate) fn write_profile(&self, name: &str, text: &str) -> PathBuf {
        let path = self.agents.join(format!("{name}.toml"));
        fs::write(&path, text).expect("write the profile");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("secure the profile");
        path
    }

    /// Writes the archive of `package` and returns its path.
    pub(crate) fn write_archive(&self, package: &Package) -> String {
        self.write(
            &format!("{}.tar.zst", package.digest.as_str().replace(':', "-")),
            &package.bytes,
        )
    }

    /// The registry record and the entries below `packages/`, to compare
    /// before and after a refused call.
    pub(super) fn snapshot(&self) -> (Option<Vec<u8>>, Vec<String>) {
        let record = fs::read(self.plugins.join("registry.json")).ok();
        let mut roots: Vec<String> = fs::read_dir(self.plugins.join("packages"))
            .expect("the packages directory")
            .map(|entry| {
                entry
                    .expect("directory entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        roots.sort();
        (record, roots)
    }

    /// The installed root directory of `digest`.
    pub(super) fn root(&self, digest: &PackageDigest) -> PathBuf {
        self.plugins.join("packages").join(
            digest
                .as_str()
                .strip_prefix("sha256:")
                .expect("digest prefix"),
        )
    }

    /// Appends a line to the installed descriptor of `digest`.
    pub(super) fn tamper(&self, digest: &PackageDigest) {
        let descriptor = self.root(digest).join("files").join("runtime.toml");
        let mut bytes = fs::read(&descriptor).expect("read descriptor");
        bytes.extend_from_slice(b"\n# tampered\n");
        fs::write(&descriptor, bytes).expect("write descriptor");
    }

    /// The digest and package a bare request for `runtime` resolves to now.
    pub(super) fn serving(&self, runtime: &str) -> Option<PackageDigest> {
        let id = RuntimeId::parse(runtime).expect("runtime id");
        let definition = self.host.resolve_id(&id).ok()?;
        match &definition.binding().provenance {
            protocol::BindingProvenance::Package { package_digest, .. } => {
                Some(package_digest.clone())
            }
            protocol::BindingProvenance::Builtin { .. } => None,
        }
    }
}
