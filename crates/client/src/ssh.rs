//! SSH hosts: the `hosts.toml` file, the strict `ssh` command line, and the
//! process stream the daemon protocol runs over.
//!
//! An SSH host reaches the remote daemon through `pohunek bridge` on the other
//! machine. The remote bridge connects to the daemon's owner-only Unix socket,
//! so that daemon sees a local owner connection: no wire verb, no listener and
//! no authentication mode are added. An SSH host is explicit owner
//! configuration, never an overlay peer, so discovery does not list it and no
//! TCP listener is opened for it.
//!
//! # Host key policy
//!
//! The transport always passes `BatchMode=yes` and
//! `StrictHostKeyChecking=yes` first. OpenSSH keeps the first value it is given
//! for an option, so the fixed prefix wins over any later `-o` value and over
//! `~/.ssh/config`. There is no opt-in that relaxes this: a host entry cannot
//! switch either key off at any setting.
//!
//! That pinning covers those two keys and nothing else. The `ssh` client still
//! reads the caller's own `~/.ssh/config` for the destination, and a trust key
//! set there — `KnownHostsCommand`, `UserKnownHostsFile`,
//! `GlobalKnownHostsFile`, `HostKeyAlias`, `RevokedHostKeys`,
//! `HostKeyAlgorithms`, `ProxyCommand`, `ProxyJump` — is honoured and can change
//! which key `StrictHostKeyChecking=yes` accepts or where it is looked up. This
//! transport does not read, police or override that file, and it does not claim
//! to: someone who sets such a key there has decided what that `ssh` trusts, and
//! the pinning does not reach it.
//!
//! An entry may still name `-o` options, but only from
//! [`ADMITTED_OPTION_KEYS`]: an allowlist of keys that cannot influence which
//! host key the `ssh` client trusts. A key that selects, replaces, discards or
//! pre-accepts a host key is refused at load time with
//! [`ClientError::SshOptionNotAllowed`], which names the key, never a value from
//! the file, and points at the documented list. A denylist cannot hold this
//! line: every OpenSSH release may add a key that changes trust, and a list of
//! forbidden names would admit it by default.
//!
//! A key the transport derives itself, such as `ConnectTimeout`, is refused the
//! same way, because the derived value is always sent first and an entry's value
//! would load and then be silently ignored.
//!
//! # File rules
//!
//! Absent file: no configured host, and nothing in the config directory is
//! inspected. When anything exists at the path, the same owner-private rules as
//! `overlays.toml` apply: a real directory path without symlinks, a regular
//! file owned by the caller with mode `0600`, UTF-8, at most 64 KiB, no unknown
//! key.

// Rust guideline compliant 2026-10-26

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use pohunek_platform::filesystem::{FsError, TrustedDir};
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::process::{Child, ChildStdin, ChildStdout};

use crate::ClientError;

/// File name of the explicit host configuration in pohunek's config directory.
pub const HOST_CONFIG_FILE: &str = "hosts.toml";

/// Name of the `ssh` client the transport runs; resolved through `PATH`.
pub const SSH_PROGRAM: &str = "ssh";

/// The remote command of every SSH connection. Fixed, so no configured value
/// can name a different program on the remote machine.
const BRIDGE_COMMAND: [&str; 2] = ["pohunek", "bridge"];

/// Value of `BatchMode` the transport always sends first.
const BATCH_MODE: &str = "BatchMode=yes";

/// Value of `StrictHostKeyChecking` the transport always sends first.
const STRICT_HOST_KEY_CHECKING: &str = "StrictHostKeyChecking=yes";

/// Bound of the configuration file, matching `overlays.toml`: far above any
/// real host list and small enough to parse without a streaming reader.
const MAX_FILE_BYTES: usize = 64 * 1024;

/// Required file mode: owner read and write only, because the file names the
/// hosts this account trusts.
const FILE_MODE: u32 = 0o600;

/// Directory mode bits that would let another account replace the file.
const FORBIDDEN_DIRECTORY_BITS: u32 = 0o022;

/// Upper bound of configured hosts. Each entry costs one spawned `ssh` per
/// connection, so a runaway file is refused instead of dialed.
const MAX_HOSTS: usize = 64;

/// Bound of a configured host name: it is typed on every command line.
const MAX_NAME_BYTES: usize = 64;

/// Bound of an SSH destination: a DNS name or address, never a command.
const MAX_DESTINATION_BYTES: usize = 255;

/// Bound of an SSH user name, as a POSIX login name.
const MAX_USER_BYTES: usize = 64;

/// Bound of one owner `-o` option, generous for a `ProxyCommand`.
const MAX_OPTION_BYTES: usize = 1024;

/// Floor of the `ConnectTimeout` derived from the client connect budget, in
/// seconds: OpenSSH counts whole seconds, and `0` would mean "no timeout".
const MIN_CONNECT_TIMEOUT_SECS: u64 = 1;

/// The `-o` keys an entry may set: exactly the keys that cannot influence which
/// host key the `ssh` client trusts.
///
/// Admission criterion, applied per key and re-checked whenever this list
/// changes: the key may change only how this client talks (timeouts, keepalives,
/// retries) or which credential the client offers. It may never change where
/// host keys come from, which key is expected for the destination, or whether an
/// unexpected key is accepted.
///
/// Refused by omission are at least `BatchMode` and `StrictHostKeyChecking`,
/// which the transport fixes, `ConnectTimeout`, which the transport derives from
/// the caller's connect budget and sends first so an entry's value could only be
/// shadowed, and `UserKnownHostsFile`, `GlobalKnownHostsFile`,
/// `KnownHostsCommand`, `HostKeyAlias`, `RevokedHostKeys`, `VerifyHostKeyDNS`,
/// `CheckHostIP`, `UpdateHostKeys`, `HostKeyAlgorithms`, `ProxyCommand` and
/// `ProxyJump`, each of which can decide what the client trusts. The second
/// entry of each pair is why the key is safe.
///
/// Admission therefore needs both halves: a key is admitted only when it cannot
/// influence which host key is trusted *and* the transport does not emit it
/// itself. `ConnectionAttempts` is admitted and retries inside the caller's
/// deadline, which is bound by the same connect budget `ConnectTimeout` derives
/// from.
pub const ADMITTED_OPTION_KEYS: &[(&str, &str)] = &[
    (
        "connectionattempts",
        "how often a connect is retried; it does not decide what is trusted",
    ),
    (
        "serveraliveinterval",
        "how often the client probes a silent server; liveness only",
    ),
    (
        "serveralivecountmax",
        "how many silent probes are tolerated; liveness only",
    ),
    (
        "tcpkeepalive",
        "whether the socket keeps itself alive; liveness only",
    ),
    (
        "identityfile",
        "which private key the client offers; it never names the host's key",
    ),
    (
        "identitiesonly",
        "whether only the named identities are offered; it never names the host's key",
    ),
    (
        "certificatefile",
        "which certificate the client presents; it never names the host's key",
    ),
];

/// Which transport a configured host uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum HostTransport {
    /// Resolve the name on the configured overlay, as an unconfigured host does.
    Overlay,
    /// Run every connection through `ssh <host> pohunek bridge`.
    Ssh,
}

/// The explicit owner configuration of one host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostEntry {
    name: String,
    transport: HostTransport,
    ssh: Option<SshHost>,
}

impl HostEntry {
    /// The name the owner types after `--host`.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The transport this entry names.
    #[must_use]
    pub fn transport(&self) -> HostTransport {
        self.transport
    }

    /// The SSH route of an SSH entry.
    #[must_use]
    pub fn ssh(&self) -> Option<&SshHost> {
        self.ssh.as_ref()
    }
}

/// Every host the owner configured explicitly in `hosts.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostConfig {
    hosts: BTreeMap<String, HostEntry>,
}

impl HostConfig {
    /// An empty configuration: every host resolves on the overlay.
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// Load `hosts.toml` from this account's config directory.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::HostConfiguration`] when the file exists but
    /// cannot be read or parsed, and [`ClientError::SshOptionNotAllowed`] when an
    /// entry sets an SSH option outside [`ADMITTED_OPTION_KEYS`].
    pub fn load() -> Result<Self, ClientError> {
        let config_dir = pohunek_platform::paths::config_home()
            .map(|home| home.join(pohunek_platform::paths::APP_DIR))
            .map_err(|error| ClientError::HostConfiguration {
                path: PathBuf::from(HOST_CONFIG_FILE),
                reason: format!("the config directory cannot be resolved: {error}"),
            })?;
        Self::load_from(&config_dir)
    }

    /// Load `hosts.toml` from `config_dir`; an absent file is an empty
    /// configuration.
    ///
    /// # Errors
    ///
    /// Same as [`Self::load`].
    pub fn load_from(config_dir: &Path) -> Result<Self, ClientError> {
        match read_file(config_dir)? {
            None => Ok(Self::empty()),
            Some(text) => parse(&text).map_err(|error| name_file(error, config_dir)),
        }
    }

    /// The entry named `name`, when the owner configured one.
    #[must_use]
    pub fn entry(&self, name: &str) -> Option<&HostEntry> {
        self.hosts.get(name)
    }

    /// The SSH route of the host named `name`, when it is an SSH entry.
    #[must_use]
    pub fn ssh(&self, name: &str) -> Option<&SshHost> {
        self.entry(name).and_then(HostEntry::ssh)
    }

    /// Whether `name` is configured at all.
    #[must_use]
    pub fn is_configured(&self, name: &str) -> bool {
        self.hosts.contains_key(name)
    }

    /// Every configured entry, ordered by name.
    pub fn entries(&self) -> impl Iterator<Item = &HostEntry> {
        self.hosts.values()
    }

    /// Whether any entry names an SSH host: how a caller decides whether it
    /// has to read the file at all.
    #[must_use]
    pub fn has_ssh_hosts(&self) -> bool {
        self.hosts
            .values()
            .any(|entry| entry.transport == HostTransport::Ssh)
    }
}

/// One SSH route: the destination, the owner options and the process that
/// carries the daemon protocol.
///
/// Construction validates the name, the destination, the user and every option,
/// so a value that reached this type is safe to place on the command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshHost {
    name: String,
    destination: String,
    port: Option<u16>,
    options: Vec<String>,
}

impl SshHost {
    /// An SSH route named `name` to `destination`.
    ///
    /// `name` is the configured host name the owner types after `--host`;
    /// `destination` is the `ssh` destination with no user part.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::HostConfiguration`] for a name or destination
    /// that cannot be placed on a command line safely.
    pub fn new(
        name: impl Into<String>,
        destination: impl Into<String>,
    ) -> Result<Self, ClientError> {
        let name = name.into();
        let destination = destination.into();
        check_name(&name)?;
        check_destination(&destination)?;
        Ok(Self {
            name,
            destination,
            port: None,
            options: Vec::new(),
        })
    }

    /// Set the SSH user, which becomes `user@destination`.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::HostConfiguration`] for a user name that cannot
    /// be placed on a command line safely.
    pub fn with_user(mut self, user: impl Into<String>) -> Result<Self, ClientError> {
        let user = user.into();
        check_user(&user)?;
        self.destination = format!("{user}@{}", self.destination);
        Ok(self)
    }

    /// Set the SSH port.
    #[must_use]
    pub fn with_port(mut self, port: u16) -> Self {
        self.port = Some(port);
        self
    }

    /// Set the owner's extra `-o` options.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::HostConfiguration`] for an option that is not one
    /// `Key=Value` pair, and [`ClientError::SshOptionNotAllowed`] for a key
    /// outside [`ADMITTED_OPTION_KEYS`].
    pub fn with_options(mut self, options: &[String]) -> Result<Self, ClientError> {
        self.options = validate_options(&self.name, options)?;
        Ok(self)
    }

    /// The configured host name the owner types after `--host`.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The `ssh` destination, with the user part when one is configured.
    #[must_use]
    pub fn destination(&self) -> &str {
        &self.destination
    }

    /// The owner options, in configured order.
    #[must_use]
    pub fn options(&self) -> &[String] {
        &self.options
    }

    /// The complete `ssh` argument line, without the program, that carries the
    /// daemon protocol for one connection.
    ///
    /// `connect_timeout` becomes `-o ConnectTimeout=<seconds>`; OpenSSH counts
    /// whole seconds, so it is rounded up to at least one.
    #[must_use]
    pub fn args(&self, connect_timeout: Duration) -> Vec<OsString> {
        let mut args: Vec<OsString> = vec![
            // No remote terminal: the protocol is binary and must not be
            // translated by a pseudo-terminal.
            OsStr::new("-T").to_owned(),
            OsStr::new("-o").to_owned(),
            OsStr::new(BATCH_MODE).to_owned(),
            OsStr::new("-o").to_owned(),
            OsStr::new(STRICT_HOST_KEY_CHECKING).to_owned(),
            OsStr::new("-o").to_owned(),
            OsString::from(format!(
                "ConnectTimeout={}",
                connect_timeout.as_secs().max(MIN_CONNECT_TIMEOUT_SECS)
            )),
        ];
        if let Some(port) = self.port {
            args.push(OsStr::new("-p").to_owned());
            args.push(OsString::from(port.to_string()));
        }
        for option in &self.options {
            args.push(OsStr::new("-o").to_owned());
            args.push(OsString::from(option));
        }
        args.push(OsString::from(&self.destination));
        args.extend(BRIDGE_COMMAND.iter().map(OsString::from));
        args
    }
}

/// Spawn the `ssh` process that carries one connection.
pub(crate) fn spawn(host: &SshHost, connect_timeout: Duration) -> Result<SshStream, ClientError> {
    let mut command = tokio::process::Command::new(SSH_PROGRAM);
    command
        .args(host.args(connect_timeout))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // ssh's own diagnostics, such as a refused key, belong on this
        // process's stderr: the daemon protocol is on stdout alone.
        .stderr(Stdio::inherit())
        // A dropped client must not leave an ssh process behind holding the
        // remote connection.
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|source| ClientError::SshUnavailable {
            host: host.name().to_owned(),
            provider: SSH_PROGRAM.to_owned(),
            source,
        })?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| ClientError::SshUnavailable {
            host: host.name().to_owned(),
            provider: SSH_PROGRAM.to_owned(),
            source: std::io::Error::other("the ssh stdin pipe is unavailable"),
        })?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ClientError::SshUnavailable {
            host: host.name().to_owned(),
            provider: SSH_PROGRAM.to_owned(),
            source: std::io::Error::other("the ssh stdout pipe is unavailable"),
        })?;
    Ok(SshStream {
        _child: child,
        stdin,
        stdout,
    })
}

/// One running `ssh` process, read and written as one byte stream.
///
/// Dropping it kills the process: the remote bridge then sees its peer go away,
/// exactly as a dropped SSH link does.
#[derive(Debug)]
pub struct SshStream {
    _child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
}

impl AsyncRead for SshStream {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().stdout).poll_read(cx, buf)
    }
}

impl AsyncWrite for SshStream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.get_mut().stdin).poll_write(cx, buf)
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().stdin).poll_flush(cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().stdin).poll_shutdown(cx)
    }
}

/// Read the file through a trusted directory; `None` when it or its directory
/// is absent.
fn read_file(config_dir: &Path) -> Result<Option<String>, ClientError> {
    let path = config_dir.join(HOST_CONFIG_FILE);
    let invalid = |reason: String| ClientError::HostConfiguration {
        path: path.clone(),
        reason,
    };
    match std::fs::symlink_metadata(&path) {
        Ok(_) => {}
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None)
        }
        Err(error) => {
            return Err(invalid(format!(
                "the file cannot be inspected: {}",
                error.kind()
            )))
        }
    }
    let bytes = match TrustedDir::open_absolute_owner_safe(config_dir, FORBIDDEN_DIRECTORY_BITS)
        .and_then(|dir| dir.read_file(HOST_CONFIG_FILE, FILE_MODE, MAX_FILE_BYTES))
    {
        Ok(bytes) => bytes,
        Err(error) if error.io_kind() == Some(ErrorKind::NotFound) => return Ok(None),
        Err(error) => return Err(invalid(unsafe_reason(&error))),
    };
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_not_utf8| invalid("the file is not UTF-8".to_owned()))
}

/// Why a trusted read was refused, by cause only.
fn unsafe_reason(error: &FsError) -> String {
    if error.io_kind() == Some(ErrorKind::PermissionDenied) {
        return format!(
            "the directory path must hold no symlink and be owned by you and not writable by \
             other accounts, and the file must be a regular file owned by you with mode \
             {FILE_MODE:o}"
        );
    }
    format!("the file cannot be read: {:?}", error.io_kind())
}

/// Name the configuration file by its full path in a parse error.
fn name_file(error: ClientError, config_dir: &Path) -> ClientError {
    match error {
        ClientError::HostConfiguration { reason, .. } => ClientError::HostConfiguration {
            path: config_dir.join(HOST_CONFIG_FILE),
            reason,
        },
        other => other,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    #[serde(default)]
    host: Vec<RawHost>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHost {
    name: String,
    transport: String,
    #[serde(default)]
    ssh_host: Option<String>,
    #[serde(default)]
    ssh_user: Option<String>,
    #[serde(default)]
    ssh_port: Option<i64>,
    #[serde(default)]
    options: Vec<String>,
}

/// Parse and validate the file text.
fn parse(text: &str) -> Result<HostConfig, ClientError> {
    let raw: RawConfig = toml_edit::de::from_str(text).map_err(|error| {
        let line = error
            .span()
            .and_then(|span| text.get(..span.start))
            .map(|prefix| prefix.matches('\n').count() + 1);
        ClientError::HostConfiguration {
            path: PathBuf::from(HOST_CONFIG_FILE),
            reason: format!(
                "the file does not match the hosts schema (syntax, unknown key or wrong type){}",
                line.map(|line| format!(" at line {line}"))
                    .unwrap_or_default()
            ),
        }
    })?;
    if raw.host.len() > MAX_HOSTS {
        return Err(configuration(format!(
            "hosts.toml configures more than {MAX_HOSTS} hosts"
        )));
    }
    let mut hosts = BTreeMap::new();
    for entry in raw.host {
        let name = entry.name.clone();
        check_name(&name)?;
        if name == "local" {
            return Err(configuration(format!("host name '{name}' is reserved")));
        }
        if hosts.contains_key(&name) {
            return Err(configuration(format!(
                "host name '{name}' is configured twice"
            )));
        }
        let host = parse_entry(entry)?;
        hosts.insert(name, host);
    }
    Ok(HostConfig { hosts })
}

fn configuration(reason: String) -> ClientError {
    ClientError::HostConfiguration {
        path: PathBuf::from(HOST_CONFIG_FILE),
        reason,
    }
}

fn parse_entry(raw: RawHost) -> Result<HostEntry, ClientError> {
    let transport = match raw.transport.as_str() {
        "overlay" => HostTransport::Overlay,
        "ssh" => HostTransport::Ssh,
        _other => {
            return Err(configuration(format!(
                "host '{}' names an unknown transport; known transports are overlay and ssh",
                raw.name
            )))
        }
    };
    let name = raw.name;
    let ssh_keys_present = raw.ssh_host.is_some()
        || raw.ssh_user.is_some()
        || raw.ssh_port.is_some()
        || !raw.options.is_empty();
    if transport == HostTransport::Overlay {
        if ssh_keys_present {
            return Err(configuration(format!(
                "host '{name}' uses the overlay transport, which takes no ssh keys"
            )));
        }
        return Ok(HostEntry {
            name,
            transport,
            ssh: None,
        });
    }
    let destination = raw.ssh_host.ok_or_else(|| {
        configuration(format!(
            "host '{name}' uses the ssh transport without ssh_host"
        ))
    })?;
    let mut ssh = SshHost::new(name.clone(), destination)?;
    if let Some(user) = raw.ssh_user {
        ssh = ssh.with_user(user)?;
    }
    if let Some(port) = raw.ssh_port {
        ssh = ssh.with_port(
            u16::try_from(port)
                .ok()
                .filter(|port| *port != 0)
                .ok_or_else(|| {
                    configuration(format!("host '{name}' sets ssh_port outside 1..=65535"))
                })?,
        );
    }
    ssh = ssh.with_options(&raw.options)?;
    Ok(HostEntry {
        name,
        transport,
        ssh: Some(ssh),
    })
}

/// Validate a configured host name: what the owner types after `--host`, so it
/// must stay one command-line token that cannot be read as a route or a flag.
fn check_name(name: &str) -> Result<(), ClientError> {
    let valid = !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if valid {
        Ok(())
    } else {
        Err(configuration(format!(
            "a host name must be 1..={MAX_NAME_BYTES} bytes of ASCII letters, digits, '-', '_' \
             or '.', and cannot start with '-'"
        )))
    }
}

/// Validate an SSH destination: no user part (that is `ssh_user`), no
/// whitespace, and never a token `ssh` would read as an option.
fn check_destination(destination: &str) -> Result<(), ClientError> {
    let valid = !destination.is_empty()
        && destination.len() <= MAX_DESTINATION_BYTES
        && !destination.starts_with('-')
        && !destination.contains('@')
        && !destination
            .chars()
            .any(|c| c.is_whitespace() || c.is_control());
    if valid {
        Ok(())
    } else {
        Err(configuration(format!(
            "ssh_host must be 1..={MAX_DESTINATION_BYTES} bytes without '@', whitespace or a \
             leading '-'"
        )))
    }
}

/// Validate an SSH user name: a login name, never a token `ssh` would read as
/// an option.
fn check_user(user: &str) -> Result<(), ClientError> {
    let valid = !user.is_empty()
        && user.len() <= MAX_USER_BYTES
        && !user.starts_with('-')
        && user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if valid {
        Ok(())
    } else {
        Err(configuration(format!(
            "ssh_user must be 1..={MAX_USER_BYTES} bytes of ASCII letters, digits, '-', '_' or \
             '.', and cannot start with '-'"
        )))
    }
}

/// Validate the owner's `-o` options against [`ADMITTED_OPTION_KEYS`].
///
/// Every option must be one `Key=Value` pair, so a value can never become a
/// separate argument, and its key must be on the allowlist. A key outside the
/// list is [`ClientError::SshOptionNotAllowed`], which names the key and never a
/// value from the file.
fn validate_options(host: &str, options: &[String]) -> Result<Vec<String>, ClientError> {
    for option in options {
        let Some((key, value)) = option.split_once('=') else {
            return Err(configuration(format!(
                "host '{host}' sets an ssh option that is not one Key=Value pair"
            )));
        };
        if !valid_option_key(key) || value.is_empty() || option.len() > MAX_OPTION_BYTES {
            return Err(configuration(format!(
                "host '{host}' sets an ssh option that is not one Key=Value pair of at most \
                 {MAX_OPTION_BYTES} bytes"
            )));
        }
        if !admitted_option_key(key) {
            return Err(ClientError::SshOptionNotAllowed {
                host: host.to_owned(),
                option: key.to_owned(),
            });
        }
    }
    Ok(options.to_vec())
}

/// Whether `key` is on the admitted list, compared case-insensitively because
/// OpenSSH reads option keys that way.
fn admitted_option_key(key: &str) -> bool {
    ADMITTED_OPTION_KEYS
        .iter()
        .any(|(admitted, _why)| key.eq_ignore_ascii_case(admitted))
}

fn valid_option_key(key: &str) -> bool {
    let mut chars = key.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric())
}
