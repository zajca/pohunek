//! Integration test: the `package.*` lifecycle methods over the real control
//! servers.
//!
//! A Unix `ControlServer` and a loopback-TCP `RemoteServer` (the stand-in for
//! the overlay connection) serve one shared registry over a real plugin root.
//! The Unix socket serves the whole lifecycle; every package method is refused
//! on the remote connection before it reads a parameter or touches the disk.
//! The same servers, over a registry that owns a metadata store, serve the
//! package gates that depend on rejected store lines.

// Rust guideline compliant 2026-10-12

mod support;

#[path = "package_methods/checkout_trust.rs"]
mod checkout_trust;
#[path = "package_methods/descriptor_features.rs"]
mod descriptor_features;
#[path = "package_methods/launch_env.rs"]
mod launch_env;
#[path = "package_methods/naming_and_index.rs"]
mod naming_and_index;
#[path = "package_methods/placement.rs"]
mod placement;
#[path = "package_methods/version_probe.rs"]
mod version_probe;

pub(crate) use checkout_trust::{checkout, host_trusting, install_trusting_runtime, DaemonLog};
use descriptor_features::descriptor_requiring;
use launch_env::{launch_env_table, LAUNCH_ENV_FEATURE};
use naming_and_index::{
    argv_program, log_records, logged_records, printed_argv, strings, without_reference,
};
use version_probe::{REVISION_FEATURE, REVISION_PARSER};

use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::{SinkExt, StreamExt};
use package::{build_archive, read_archive, ArchiveEntry, Limits, PackageDigest};
use protocol::{
    method, HostCapabilities, PackageChangeResult, PackageDoctorResult, PackageInspectResult,
    PackageInstallResult, PackageInstallStatus, PackageListResult, PackageUninstallResult,
    Request as ProtocolRequest, Response, MAX_CONTROL_LINE_BYTES,
};
use serde_json::{json, Value};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::sync::oneshot;
use tokio_util::codec::{Framed, LinesCodec};

use pohunek_daemon::api::{ControlServer, DaemonState, HealthInfo, RemoteServer};
use pohunek_daemon::catalog_anchor::{CatalogTrust, IndexTrust};
use pohunek_daemon::governance::HostGovernanceService;
use pohunek_daemon::runtime::{SubprocessWorkerEnvironment, SubprocessWorkerLauncher};
use pohunek_daemon::session::{HostTrustAnchor, SessionRegistry, SessionRegistryConfig};
use pohunek_daemon::{CheckoutReadStep, CHECKOUT_TRUST_DEADLINE};
use pohunek_test_support::catalog::{root_of, test_key, WINDOW_END, WINDOW_START};
use pohunek_test_support::time::{AutoAdvanceInhibitor, TIMER_TICK};
use pohunek_test_support::worker_binary;

/// Runtime id of the fixture package.
pub(crate) const RUNTIME: &str = "pi";

/// Wire code of a package method refused on a remote connection.
const LOCAL_ONLY: &str = "local_only_method";

/// Every package method with parameters that would be valid on the local
/// socket.
fn package_methods(digest: &PackageDigest) -> Vec<(&'static str, Value)> {
    vec![
        (method::PACKAGE_LIST, Value::Null),
        (method::PACKAGE_INSPECT, json!({ "digest": digest })),
        (method::PACKAGE_DOCTOR, json!({})),
        (
            method::PACKAGE_INSTALL,
            json!({
                "archive_path": "/nonexistent/archive.tar.zst",
                "trust": { "kind": "explicit_digest", "digest": digest },
                "enable": true,
                "select": true,
                "dry_run": false
            }),
        ),
        (
            method::PACKAGE_LINK,
            json!({ "directory": "/nonexistent/dir", "dry_run": false }),
        ),
        (
            method::PACKAGE_SET_ENABLED,
            json!({ "digest": digest, "enabled": true }),
        ),
        (method::PACKAGE_SELECT, json!({ "digest": digest })),
        (
            method::PACKAGE_UNINSTALL,
            json!({ "digest": digest, "remove_modified": false }),
        ),
        (
            method::PACKAGE_BIND_PROFILE,
            json!({ "profile": "work", "digest": digest, "dry_run": true }),
        ),
        (
            method::PACKAGE_CREATE_PROFILE,
            json!({ "profile": "work", "base": "shell", "dry_run": true }),
        ),
        (
            method::PACKAGE_CREATE_PRESET,
            json!({ "profile": "review", "parent": "work", "dry_run": true }),
        ),
        (
            method::PACKAGE_REMOVE_PROFILE,
            json!({ "profile": "work", "digest": format!("sha256:{}", "0".repeat(64)) }),
        ),
    ]
}

pub(crate) struct Servers {
    pub(crate) addr: SocketAddr,
    pub(crate) socket: PathBuf,
    /// The metadata store, when the registry owns one.
    pub(crate) store: Option<PathBuf>,
    pub(crate) plugins: PathBuf,
    /// Directory the daemon reads host profiles from.
    pub(crate) agents: PathBuf,
    shutdown: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
    /// The path of the repository the checkout-trust predicate fetches the
    /// remote `HEAD` from; `None` is a failed lookup.
    remote_source: Arc<std::sync::Mutex<Option<String>>>,
    /// The registry the servers answer from, for a scenario that restarts the
    /// daemon over its store or observes a lifecycle step.
    pub(crate) registry: SessionRegistry,
    _dirs: (tempfile::TempDir, tempfile::TempDir),
}

impl Servers {
    pub(crate) async fn stop(self) {
        let _ = self.shutdown.send(());
        self.task.await.expect("servers stop");
    }
}

async fn spawn_servers(tag: &str) -> Servers {
    spawn_servers_over(tag, None).await
}

/// [`spawn_servers`] over a registry that owns a metadata store holding
/// `store_content`.
/// Writes `<root>/data/metadata.jsonl` owner-private and returns its path.
fn write_data_store(root: &Path, content: &str) -> PathBuf {
    let directory = root.join("data");
    std::fs::create_dir(&directory).expect("create the data directory");
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))
        .expect("make the data directory owner-private");
    let path = directory.join("metadata.jsonl");
    std::fs::write(&path, content).expect("write the metadata store");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .expect("make the metadata store owner-private");
    path
}

pub(crate) async fn spawn_servers_over(tag: &str, store_content: Option<&str>) -> Servers {
    spawn_servers_trusting(tag, store_content, CatalogTrust::Absent).await
}

/// [`spawn_servers_over`] over a registry whose catalog trust is `trust`.
async fn spawn_servers_trusting(
    tag: &str,
    store_content: Option<&str>,
    trust: CatalogTrust,
) -> Servers {
    spawn_servers_configured(tag, store_content, |config| config.catalog_trust = trust).await
}

/// [`spawn_servers_trusting`] over a host whose `checkout_trust` lists
/// `trusted_repositories`.
pub(crate) async fn spawn_servers_trusting_repositories(
    tag: &str,
    store_content: Option<&str>,
    trust: CatalogTrust,
    trusted_repositories: Vec<String>,
) -> Servers {
    spawn_servers_configured(tag, store_content, |config| {
        config.catalog_trust = trust;
        config.trusted_repositories = trusted_repositories;
    })
    .await
}

/// [`spawn_servers_over`] with `configure` applied to the registry config.
pub(crate) async fn spawn_servers_configured(
    tag: &str,
    store_content: Option<&str>,
    configure: impl FnOnce(&mut SessionRegistryConfig),
) -> Servers {
    let socket_dir = pohunek_test_support::tempdir_with_prefix(&format!("ph-{tag}-"))
        .expect("create the socket directory");
    let socket = socket_dir.path().join("daemon.sock");
    let plugins = socket_dir.path().join("plugins");
    let agents = socket_dir.path().join("agents");
    std::fs::create_dir(&agents).expect("create the agents directory");
    std::fs::set_permissions(&agents, std::fs::Permissions::from_mode(0o700))
        .expect("make the agents directory owner-private");
    let host_state = socket_dir.path().join("host-state");
    std::fs::create_dir(&host_state).expect("create the host-state directory");
    std::fs::set_permissions(&host_state, std::fs::Permissions::from_mode(0o700))
        .expect("make the host-state directory owner-private");
    let worker_home_dir =
        pohunek_test_support::tempdir_with_prefix("pw-p-").expect("create the worker home");
    let worker_home = worker_home_dir.path().to_path_buf();
    let environment = SubprocessWorkerEnvironment {
        runtime_home: worker_home.join("runtime"),
        state_home: worker_home.join("state"),
        data_home: worker_home.join("data"),
        config_home: worker_home.join("config"),
        cache_home: worker_home.join("cache"),
        home: worker_home.clone(),
        daemon_socket: socket.clone(),
    };
    let store = store_content.map(|content| write_data_store(socket_dir.path(), content));
    let mut config = SessionRegistryConfig {
        socket_path: Some(socket.clone()),
        store_path: store.clone(),
        plugins_dir: Some(plugins.clone()),
        agents_dir: Some(agents.clone()),
        host_state_dir: Some(host_state),
        worker_runtime_root: Some(environment.runtime_home.join("pohunek/workers")),
        worker_state_root: Some(environment.state_home.join("pohunek/workers")),
        supervision: Some(
            environment
                .supervision(worker_binary())
                .with_environment_source(support::hermetic_environment_source()),
        ),
        ..support::hermetic_registry_config()
    };
    configure(&mut config);
    let registry =
        SessionRegistry::new_production(config, Arc::new(SubprocessWorkerLauncher::new()))
            .expect("the production registry opens the plugin root");
    let remote_source: Arc<std::sync::Mutex<Option<String>>> = Arc::default();
    let announced = Arc::clone(&remote_source);
    registry.set_checkout_remote_source(move |_repository| {
        announced.lock().expect("remote source").clone()
    });
    let governance = Arc::new(
        HostGovernanceService::open(socket_dir.path().join("state"))
            .await
            .expect("open the host-governance service"),
    );
    let state = DaemonState::new(
        HealthInfo::new("0.0.0-test"),
        registry.clone(),
        governance,
        support::overlay_registry(),
        pohunek_daemon::api::OverlaySource::Default,
    );
    let unix = ControlServer::bind_with_state(&socket, state.clone())
        .await
        .expect("unix server binds");
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("loopback tcp bind");
    let remote = RemoteServer::from_listener(listener, state);
    let addr = remote.local_addr();

    let (shutdown, rx) = oneshot::channel::<()>();
    let (unix_tx, unix_rx) = oneshot::channel::<()>();
    let (remote_tx, remote_rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = rx.await;
        let _ = unix_tx.send(());
        let _ = remote_tx.send(());
    });
    let task = tokio::spawn(async move {
        let unix_serve = unix.serve(untracked("control_connections"), async move {
            let _ = unix_rx.await;
        });
        let remote_serve = remote.serve(untracked("remote_connections"), async move {
            let _ = remote_rx.await;
        });
        tokio::join!(unix_serve, remote_serve);
    });
    Servers {
        addr,
        socket,
        store,
        plugins,
        agents,
        shutdown,
        task,
        remote_source,
        registry,
        _dirs: (socket_dir, worker_home_dir),
    }
}

pub(crate) async fn connect_tcp(addr: SocketAddr) -> Framed<TcpStream, LinesCodec> {
    // The listener is bound before the server task starts, so the kernel queues
    // the connection until the accept loop runs.
    let stream = TcpStream::connect(addr)
        .await
        .expect("connect to the bound test tcp listener");
    Framed::new(stream, LinesCodec::new())
}

pub(crate) async fn connect_unix(socket: &Path) -> Framed<UnixStream, LinesCodec> {
    // The socket is bound before the server task starts, so the kernel queues
    // the connection until the accept loop runs.
    let stream = UnixStream::connect(socket)
        .await
        .expect("connect to the bound test socket");
    Framed::new(stream, LinesCodec::new())
}

async fn exchange<S>(framed: &mut Framed<S, LinesCodec>, method: &str, params: Value) -> Response
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let request = ProtocolRequest::new("package-test", method, params).expect("valid request");
    let line = serde_json::to_string(&request).expect("serialize request");
    framed.send(line).await.expect("send");
    let reply = framed
        .next()
        .await
        .expect("a response line")
        .expect("response framing ok");
    serde_json::from_str(&reply).expect("parse response")
}

/// The decoded result of a successful call.
pub(crate) async fn call<S, T>(framed: &mut Framed<S, LinesCodec>, method: &str, params: Value) -> T
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    T: serde::de::DeserializeOwned,
{
    let value = exchange(framed, method, params)
        .await
        .into_result()
        .unwrap_or_else(|error| panic!("{method} failed: {error}"));
    serde_json::from_value(value).unwrap_or_else(|error| panic!("{method} result: {error}"))
}

/// The wire error code of a refused call.
async fn refusal<S>(framed: &mut Framed<S, LinesCodec>, method: &str, params: Value) -> String
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    refused(framed, method, params).await.code
}

/// The error of a refused call.
pub(crate) async fn refused<S>(
    framed: &mut Framed<S, LinesCodec>,
    method: &str,
    params: Value,
) -> protocol::ProtocolError
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    exchange(framed, method, params)
        .await
        .into_result()
        .expect_err("the call is refused")
}

fn descriptor(program: &str) -> String {
    format!(
        r#"schema = 1
id = "acme.runtime.pi"
version = "1.0.0"
runtime_api = 1

[runtime]
id = "{RUNTIME}"
name = "Pi"
program = "{program}"
args = ["--model", "fast"]
detect_manifest = "detect.toml"
prompt_arg = true

[input]
bracketed_paste = false
submit_delay_ms = 0
text_policy = "unrestricted"

[resume]
supported = true
reference_kind = "id"
args = ["--session", "{{reference}}"]

[fork]
supported = true
args = ["--fork", "{{reference}}"]

[native_reference]
strategy = "assigned"
launch_args = ["--session-id", "{{reference}}"]

[native_reference.existence]
check = "none"
"#
    )
}

const DETECT_MANIFEST: &str = r#"[[rules]]
id = "idle_prompt"
state = "idle"
priority = 100
region = "whole_recent"
any = [{ contains = "ready" }]
"#;

fn entries(program: &str) -> Vec<ArchiveEntry> {
    entries_of(&descriptor(program))
}

fn entries_of(descriptor: &str) -> Vec<ArchiveEntry> {
    entries_with_manifest(descriptor, DETECT_MANIFEST)
}

fn entries_with_manifest(descriptor: &str, manifest: &str) -> Vec<ArchiveEntry> {
    vec![
        ArchiveEntry {
            path: "runtime.toml".to_owned(),
            contents: descriptor.as_bytes().to_vec(),
            executable: false,
        },
        ArchiveEntry {
            path: "detect.toml".to_owned(),
            contents: manifest.as_bytes().to_vec(),
            executable: false,
        },
    ]
}

fn archive(program: &str) -> (Vec<u8>, PackageDigest) {
    archive_of(&entries(program))
}

fn archive_of(entries: &[ArchiveEntry]) -> (Vec<u8>, PackageDigest) {
    let bytes = build_archive(entries, &Limits::DEFAULT).expect("archive builds");
    let digest = read_archive(&bytes, &Limits::DEFAULT)
        .expect("archive reads")
        .digest()
        .clone();
    (bytes, digest)
}

async fn supported_agents<S>(framed: &mut Framed<S, LinesCodec>) -> Vec<String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let capabilities: HostCapabilities = call(framed, method::HOST_INSPECT, Value::Null).await;
    capabilities.supported_agents
}

#[tokio::test]
async fn every_package_method_is_refused_on_a_remote_connection() {
    let servers = spawn_servers("pkg-remote").await;
    let (_bytes, digest) = archive("/bin/sh");
    let mut remote = connect_tcp(servers.addr).await;
    let mut local = connect_unix(&servers.socket).await;

    for (name, params) in package_methods(&digest) {
        assert_eq!(
            refusal(&mut remote, name, params).await,
            LOCAL_ONLY,
            "{name}"
        );
    }
    // The refusal precedes parameter parsing, so even a malformed request is
    // answered with the transport error and not an echo of its parameters.
    assert_eq!(
        refusal(
            &mut remote,
            method::PACKAGE_INSTALL,
            json!({ "argv": ["sh"] })
        )
        .await,
        LOCAL_ONLY
    );

    let listed: PackageListResult = call(&mut local, method::PACKAGE_LIST, Value::Null).await;
    assert!(
        listed.packages.is_empty(),
        "the remote calls changed nothing"
    );
    assert_eq!(listed.generation, 0);
    assert!(
        supported_agents(&mut remote)
            .await
            .contains(&"shell".to_owned()),
        "non-package methods stay available remotely"
    );

    drop(remote);
    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn the_lifecycle_runs_end_to_end_on_the_local_socket() {
    let servers = spawn_servers("pkg-lifecycle").await;
    let mut local = connect_unix(&servers.socket).await;
    let mut remote = connect_tcp(servers.addr).await;
    let (bytes, digest) = archive("/bin/sh");
    let archive_path = servers.plugins.with_file_name("pi.tar.zst");
    std::fs::write(&archive_path, &bytes).expect("write the archive");
    let install = |dry_run: bool| {
        json!({
            "archive_path": archive_path,
            "trust": { "kind": "explicit_digest", "digest": digest },
            "enable": false,
            "select": false,
            "dry_run": dry_run
        })
    };

    let preview: PackageInstallResult =
        call(&mut local, method::PACKAGE_INSTALL, install(true)).await;
    assert_eq!(preview.status, PackageInstallStatus::Preview);
    let installed: PackageInstallResult =
        call(&mut local, method::PACKAGE_INSTALL, install(false)).await;
    assert_eq!(installed.status, PackageInstallStatus::Installed);
    assert!(installed.reloaded);
    assert!(!supported_agents(&mut remote)
        .await
        .contains(&RUNTIME.to_owned()));

    let enabled: PackageChangeResult = call(
        &mut local,
        method::PACKAGE_SET_ENABLED,
        json!({ "digest": digest, "enabled": true }),
    )
    .await;
    assert!(enabled.package.enabled);
    let selected: PackageChangeResult = call(
        &mut local,
        method::PACKAGE_SELECT,
        json!({ "digest": digest }),
    )
    .await;
    assert!(selected.package.selected);
    assert!(
        supported_agents(&mut remote)
            .await
            .contains(&RUNTIME.to_owned()),
        "host.inspect reflects the reloaded registry"
    );

    let listed: PackageListResult = call(&mut local, method::PACKAGE_LIST, Value::Null).await;
    assert_eq!(listed.packages.len(), 1);
    let inspected: PackageInspectResult = call(
        &mut local,
        method::PACKAGE_INSPECT,
        json!({ "digest": digest }),
    )
    .await;
    assert_eq!(inspected.runtime.expect("descriptor").program, "/bin/sh");
    let doctor: PackageDoctorResult = call(&mut local, method::PACKAGE_DOCTOR, Value::Null).await;
    assert!(doctor.findings.is_empty());

    // The host has no agents directory, so there is no profile to bind.
    assert_eq!(
        refusal(
            &mut local,
            method::PACKAGE_BIND_PROFILE,
            json!({ "profile": "work", "dry_run": true })
        )
        .await,
        "package_profile_not_found"
    );
    assert_eq!(
        refusal(
            &mut local,
            method::PACKAGE_UNINSTALL,
            json!({ "digest": format!("sha256:{}", "0".repeat(64)), "remove_modified": false })
        )
        .await,
        "package_not_installed"
    );
    let removed: PackageUninstallResult = call(
        &mut local,
        method::PACKAGE_UNINSTALL,
        json!({ "digest": digest, "remove_modified": false }),
    )
    .await;
    assert!(removed.reloaded);
    assert!(!supported_agents(&mut remote)
        .await
        .contains(&RUNTIME.to_owned()));

    drop(remote);
    drop(local);
    servers.stop().await;
}

/// A credential literal a `package.create_profile` request carries reaches no
/// captured daemon log line, while the refusal still logs its own warning.
#[tokio::test]
async fn a_credential_literal_of_a_new_profile_reaches_no_daemon_log_line() {
    let log = DaemonLog::start();
    let servers = spawn_servers("pkg-profile-credential").await;
    let mut local = connect_unix(&servers.socket).await;
    // The base declares a config home, so a `home` request reaches the
    // credential check instead of refusing the home as unsupported.
    install_with_tables(
        &mut local,
        &servers.plugins,
        "profile-credential",
        CONFIG_HOME_TABLE,
    )
    .await
    .expect("the base package installs");

    let token = "sk-ant-0123456789abcdef0123456789";
    let cases = [
        (
            "the home path of a new profile looks like a credential",
            json!({
                "profile": "leaky",
                "base": RUNTIME,
                "home": format!("/{}/sk-ant-api03-{}", "srv", "x".repeat(40)),
                "dry_run": true
            }),
        ),
        (
            "an argument of a new profile looks like a credential",
            json!({
                "profile": "leaky",
                "base": RUNTIME,
                "home": "/srv/leaky",
                "args": [format!("--api-key={token}")],
                "dry_run": true
            }),
        ),
        (
            "a secret_env slot of a new profile looks like a credential",
            json!({
                "profile": "leaky",
                "base": RUNTIME,
                "home": "/srv/leaky",
                "secret_env": [format!("API_KEY={token}")],
                "dry_run": true
            }),
        ),
    ];
    for (warning, params) in cases {
        assert_eq!(
            refusal(&mut local, method::PACKAGE_CREATE_PROFILE, params).await,
            "package_profile_credential_literal",
            "{warning}"
        );
        // The refusal is captured with a warning of its own, so the absence
        // asserted below is a redaction and not a capture that dropped it.
        assert_eq!(logged_records(&log.path(), warning).len(), 1, "{warning}");
    }

    // The captured files are read as raw text: a serialized parameter field
    // would hide from a structural check.
    let mut files = 0;
    for entry in std::fs::read_dir(log.path()).expect("the capture directory") {
        let text =
            std::fs::read_to_string(entry.expect("a log file").path()).expect("read a log file");
        assert!(
            !text.contains("sk-ant-"),
            "a credential literal reached the daemon log"
        );
        assert!(
            !text.contains("0123456789abcdef"),
            "a credential literal reached the daemon log"
        );
        files += 1;
    }
    assert!(files > 0, "the scenario read the captured log");

    drop(local);
    servers.stop().await;
}

/// `[config_home]` table the transcript scenarios declare next to
/// `[transcripts]`.
const CONFIG_HOME_TABLE: &str = "\n[config_home]\nenv = \"ACME_HOME\"\ndefault = \".acme\"\n";

/// A `[transcripts]` table naming `parser` and `dir`.
fn transcripts_table(parser: &str, dir: &str) -> String {
    format!("\n[transcripts]\nparser = \"{parser}\"\ndir = \"{dir}\"\n")
}

/// Installs the fixture descriptor followed by `tables` through
/// `package.install` and returns the wire result.
async fn install_with_tables<S>(
    framed: &mut Framed<S, LinesCodec>,
    plugins: &Path,
    name: &str,
    tables: &str,
) -> Result<Value, protocol::ProtocolError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    install_descriptor(
        framed,
        plugins,
        name,
        &format!("{}{tables}", descriptor("/bin/sh")),
        false,
    )
    .await
    .1
}

/// Installs a package whose descriptor is `document` through
/// `package.install`, only validating it when `dry_run`, and returns its
/// archive digest with the wire result.
async fn install_descriptor<S>(
    framed: &mut Framed<S, LinesCodec>,
    plugins: &Path,
    name: &str,
    document: &str,
    dry_run: bool,
) -> (PackageDigest, Result<Value, protocol::ProtocolError>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    install_with_manifest(framed, plugins, name, document, DETECT_MANIFEST, dry_run).await
}

async fn install_with_manifest<S>(
    framed: &mut Framed<S, LinesCodec>,
    plugins: &Path,
    name: &str,
    document: &str,
    manifest: &str,
    dry_run: bool,
) -> (PackageDigest, Result<Value, protocol::ProtocolError>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (bytes, digest) = archive_of(&entries_with_manifest(document, manifest));
    let archive_path = plugins.with_file_name(format!("{name}.tar.zst"));
    std::fs::write(&archive_path, &bytes).expect("write the archive");
    let result = exchange(
        framed,
        method::PACKAGE_INSTALL,
        json!({
            "archive_path": archive_path,
            "trust": { "kind": "explicit_digest", "digest": digest },
            "enable": true,
            "select": true,
            "dry_run": dry_run
        }),
    )
    .await
    .into_result();
    (digest, result)
}

/// `project.candidates` serves the pohunek source on a remote connection and
/// refuses the history source there before it reads any history.
#[tokio::test]
async fn project_candidates_history_is_served_on_the_local_socket_only() {
    let servers = spawn_servers_over("pkg-candidates", Some("")).await;
    let mut local = connect_unix(&servers.socket).await;
    let mut remote = connect_tcp(servers.addr).await;

    let refused = refused(
        &mut remote,
        method::PROJECT_CANDIDATES,
        json!({ "sources": ["history"] }),
    )
    .await;
    assert_eq!(refused.code, LOCAL_ONLY);
    for sources in [json!(["history"]), json!(["pohunek", "history"])] {
        let result: protocol::ProjectCandidatesResult = call(
            &mut local,
            method::PROJECT_CANDIDATES,
            json!({ "sources": sources }),
        )
        .await;
        assert!(result.candidates.is_empty());
    }
    for params in [Value::Null, json!({ "sources": ["pohunek"] })] {
        let result: protocol::ProjectCandidatesResult =
            call(&mut remote, method::PROJECT_CANDIDATES, params).await;
        assert!(result.candidates.is_empty());
        assert_eq!(result.dropped, 0);
    }

    drop(remote);
    drop(local);
    servers.stop().await;
}

/// Writes the executable shell `script` next to the plugin root and returns
/// its path.
fn write_program(plugins: &Path, name: &str, script: &str) -> PathBuf {
    let path = plugins.with_file_name(name);
    std::fs::write(&path, script).expect("write the program");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
        .expect("make the program executable");
    path
}

/// A probe program that prints `output` for any arguments.
fn probe_program(plugins: &Path, name: &str, output: &str) -> PathBuf {
    write_program(
        plugins,
        name,
        &format!("#!/bin/sh\nprintf '%s\\n' '{output}'\n"),
    )
}

/// The Pi-shaped descriptor at `version`, launching `program` and probing it
/// with `parser` over `fixture {version}` lines for the range `[min, below)`.
/// `requires` is a TOML array body.
fn probed_descriptor(
    program: &Path,
    version: &str,
    parser: &str,
    range: (&str, &str),
    requires: &str,
) -> String {
    let (min, below) = range;
    let probe = format!(
        "version_probe = {{ parser = \"{parser}\", args = [\"--version\"], min = \"{min}\", below = \"{below}\", line = \"fixture {{version}}\" }}\n"
    );
    descriptor(&program.display().to_string())
        .replace("version = \"1.0.0\"", &format!("version = \"{version}\""))
        .replace(
            "prompt_arg = true\n",
            &format!("prompt_arg = true\n{probe}"),
        )
        .replace(
            "runtime_api = 1\n",
            &format!("runtime_api = 1\nrequires = [{requires}]\n"),
        )
}

/// The inventory entry `host.inspect` reports for the fixture runtime.
async fn inspected_runtime<S>(framed: &mut Framed<S, LinesCodec>) -> protocol::AgentRuntime
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let capabilities: HostCapabilities = call(framed, method::HOST_INSPECT, Value::Null).await;
    capabilities
        .runtimes
        .into_iter()
        .find(|runtime| runtime.agent == RUNTIME)
        .expect("the fixture runtime is inventoried")
}

/// The refusal of a `session.new` of the fixture runtime.
async fn refused_launch<S>(
    framed: &mut Framed<S, LinesCodec>,
    cwd: &Path,
) -> protocol::ProtocolError
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let params = protocol::SessionNewParams {
        client_request_id: None,
        name: None,
        agent: RUNTIME.to_owned(),
        cwd: Some(cwd.to_path_buf()),
        cols: 80,
        rows: 24,
        project: None,
        repo: None,
        branch: None,
        base_branch: None,
        input: None,
        extended_input_ready_wait: None,
        branch_source: None,
        on_diverged: None,
        input_ack_timeout_ms: None,
        metadata: std::collections::BTreeMap::new(),
        secret_env: protocol::SessionSecretEnv::default(),
        context_package_digest: None,
        fetch_ref: None,
        agent_options: std::collections::BTreeMap::new(),
        skip_repo_hooks: false,
        sandbox: false,
    };
    exchange(
        framed,
        method::SESSION_NEW,
        serde_json::to_value(params).expect("session.new params"),
    )
    .await
    .into_result()
    .expect_err("the launch gate refuses the runtime")
}

/// The text the session's PTY has printed so far.
async fn terminal_text<S>(framed: &mut Framed<S, LinesCodec>, id: &protocol::SessionId) -> String
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use base64::Engine as _;

    let params = protocol::SessionOutputParams::new(id.clone(), None, None, 4096, None)
        .expect("valid output params");
    let output: protocol::SessionOutputResult = call(
        framed,
        method::SESSION_OUTPUT,
        serde_json::to_value(params).expect("output params"),
    )
    .await;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(output.data_base64())
        .expect("base64 output");
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Starts a session of `agent` and returns its id.
async fn start_session<S>(
    framed: &mut Framed<S, LinesCodec>,
    agent: &str,
    cwd: &Path,
) -> protocol::SessionId
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    start_named_session(framed, agent, cwd, None).await
}

/// Starts a session of `agent` named `name` and returns its id.
pub(crate) async fn start_named_session<S>(
    framed: &mut Framed<S, LinesCodec>,
    agent: &str,
    cwd: &Path,
    name: Option<&str>,
) -> protocol::SessionId
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    start_session_in(framed, agent, cwd, name, None).await
}

/// [`start_named_session`] by project reference `project`, which names the
/// project the session belongs to while `cwd` is where it starts.
async fn start_session_in<S>(
    framed: &mut Framed<S, LinesCodec>,
    agent: &str,
    cwd: &Path,
    name: Option<&str>,
    project: Option<&str>,
) -> protocol::SessionId
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let params = protocol::SessionNewParams {
        client_request_id: None,
        name: name.map(str::to_owned),
        agent: agent.to_owned(),
        cwd: Some(cwd.to_path_buf()),
        cols: 80,
        rows: 24,
        project: project.map(str::to_owned),
        repo: None,
        branch: None,
        base_branch: None,
        input: None,
        extended_input_ready_wait: None,
        branch_source: None,
        on_diverged: None,
        input_ack_timeout_ms: None,
        metadata: std::collections::BTreeMap::new(),
        secret_env: protocol::SessionSecretEnv::default(),
        context_package_digest: None,
        fetch_ref: None,
        agent_options: std::collections::BTreeMap::new(),
        skip_repo_hooks: false,
        sandbox: false,
    };
    let created: protocol::SessionNewResult = call(
        framed,
        method::SESSION_NEW,
        serde_json::to_value(params).expect("session.new params"),
    )
    .await;
    created.session.id
}

/// Waits until the session prints `marker`.
async fn wait_for_text<S>(
    framed: &mut Framed<S, LinesCodec>,
    id: &protocol::SessionId,
    marker: &str,
) -> String
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let shared = tokio::sync::Mutex::new(framed);
    let shared = &shared;
    pohunek_test_support::wait::wait_until(
        &format!("the session to print {marker}"),
        || async move {
            let mut framed = shared.lock().await;
            let text = terminal_text(&mut **framed, id).await;
            text.contains(marker).then_some(text)
        },
    )
    .await
}

fn store_text(servers: &Servers) -> String {
    std::fs::read_to_string(servers.store.as_ref().expect("the registry owns a store"))
        .expect("read the metadata store")
}

/// Connection tasks whose shutdown token nothing cancels.
pub(crate) fn untracked(name: &'static str) -> pohunek_daemon::api::ConnectionTasks {
    pohunek_daemon::api::ConnectionTasks::new(name, &tokio_util::sync::CancellationToken::new())
}

/// Filter word that marks a launch of this binary as the listening image.
#[cfg(target_os = "linux")]
const LISTENER_IMAGE: &str = "placement_listener_image";

#[cfg(target_os = "linux")]
fn listener_filter() -> [String; 2] {
    pohunek_test_support::exact_test_filter(module_path!(), LISTENER_IMAGE)
}

/// The daemon-shaped fixture image: listens on a unix socket and lives while
/// its barrier directory exists. Started by the escape scenario, whose libtest
/// filter ends with this test's name, with the socket and barrier paths last.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "fixture process image of the placement escape scenario"]
fn placement_listener_image() {
    let args: Vec<String> = std::env::args().collect();
    let [.., socket, barrier] = args.as_slice() else {
        return;
    };
    if !args.iter().any(|a| a.ends_with(LISTENER_IMAGE)) {
        return;
    }
    let _listener =
        std::os::unix::net::UnixListener::bind(socket).expect("listen on the fixture socket");
    let started = std::time::Instant::now();
    while Path::new(barrier).is_dir() && started.elapsed() < std::time::Duration::from_secs(300) {
        // timing-allowed: #1947 the image's own liveness poll; no scenario waits on this sleep, the barrier ends it
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[tokio::test]
async fn a_registry_at_the_package_cap_lists_in_one_control_line() {
    let servers = spawn_servers("pkg-cap").await;
    let mut local = connect_unix(&servers.socket).await;
    // Install one real package so the registry file holds a real record shape.
    let (bytes, digest) = archive("/bin/sh");
    let archive_path = servers.plugins.with_file_name("pi.tar.zst");
    std::fs::write(&archive_path, &bytes).expect("write the archive");
    let installed: PackageInstallResult = call(
        &mut local,
        method::PACKAGE_INSTALL,
        json!({
            "archive_path": archive_path,
            "trust": { "kind": "explicit_digest", "digest": digest },
            "enable": false,
            "select": false,
            "dry_run": false
        }),
    )
    .await;
    assert_eq!(installed.status, PackageInstallStatus::Installed);

    // Fill the registry to the cap with filler records cloned from the installed
    // one, the fixture shape of `crates/package/tests/registry.rs`. The write
    // keeps the file's 0600 mode, which the registry refuses to read otherwise.
    let registry_path = servers.plugins.join("registry.json");
    let mut value: Value =
        serde_json::from_slice(&std::fs::read(&registry_path).expect("read the registry"))
            .expect("the registry is JSON");
    let template = value["packages"][0].clone();
    let packages = value["packages"].as_array_mut().expect("the package list");
    packages.clear();
    for index in 0..package::registry::MAX_PACKAGES {
        let mut record = template.clone();
        record["digest"] = format!("sha256:{index:064x}").into();
        record["identity"]["id"] = format!("filler.p{index}").into();
        packages.push(record);
    }
    std::fs::write(
        &registry_path,
        serde_json::to_vec(&value).expect("serialize the registry"),
    )
    .expect("write the registry");

    // The reply is measured on the wire: the daemon frames every response with
    // the control-line cap, so receiving it at all proves it fitted, and the
    // re-serialized line is checked against the cap explicitly.
    let response = exchange(&mut local, method::PACKAGE_LIST, Value::Null).await;
    let line = serde_json::to_string(&response).expect("serialize the response");
    assert!(
        line.len() < MAX_CONTROL_LINE_BYTES,
        "the full-registry reply plus its newline is one control line: {} bytes",
        line.len() + 1
    );
    let result = response
        .into_result()
        .expect("a registry at the cap lists in one line");
    let listed = result["packages"].as_array().expect("the package records");
    assert_eq!(listed.len(), package::registry::MAX_PACKAGES);

    servers.stop().await;
}
