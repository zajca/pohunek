//! The machine of one sandbox instance, as the daemon writes it down.
//!
//! The plan has no field for a network card, a shared folder, a memory snapshot
//! or a host device, so a provider cannot be asked for one. Unknown fields are
//! refused when a plan is read.

use crate::control::GuestUser;
use crate::login::{Protocol, Source};
use crate::tools::{ToolDisk, MAX_TOOL_DISKS};
use std::fmt;
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::checkout::Checkout;
use crate::egress::Policy;
use crate::SandboxError;

/// Most virtual processors a machine is given.
pub const MAX_CPUS: u8 = 32;
/// Least memory in MiB with which the guest boots and runs a shell.
pub const MIN_MEMORY_MIB: u32 = 256;
/// Most memory in MiB a machine is given.
pub const MAX_MEMORY_MIB: u32 = 64 * 1024;
/// Most read-only disks a machine is given: the root image and the seed of a
/// checkout.
const MAX_READ_ONLY_DISKS: usize = 2;
/// Longest instance id, well inside a file name.
const MAX_INSTANCE_ID_BYTES: usize = 64;
/// Length of a SHA-256 digest written in hexadecimal.
const DIGEST_HEX_BYTES: usize = 64;

/// Identifies one sandbox instance; it names the instance's directory.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct InstanceId(String);

impl InstanceId {
    /// Checks and wraps an instance id.
    ///
    /// # Errors
    ///
    /// Returns [`PlanError::InstanceId`] unless `value` is 1 to 64 ASCII
    /// letters, digits and hyphens that do not start with a hyphen.
    pub fn new(value: impl Into<String>) -> Result<Self, PlanError> {
        let value = value.into();
        let fits = !value.is_empty()
            && value.len() <= MAX_INSTANCE_ID_BYTES
            && !value.starts_with('-')
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
        if fits {
            Ok(Self(value))
        } else {
            Err(PlanError::InstanceId)
        }
    }

    /// The id as text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for InstanceId {
    type Error = PlanError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<InstanceId> for String {
    fn from(value: InstanceId) -> Self {
        value.0
    }
}

impl fmt::Display for InstanceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The SHA-256 of a file, in lowercase hexadecimal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Digest(String);

impl Digest {
    /// Checks and wraps a digest.
    ///
    /// # Errors
    ///
    /// Returns [`PlanError::Digest`] unless `value` is 64 lowercase
    /// hexadecimal characters.
    pub fn new(value: impl Into<String>) -> Result<Self, PlanError> {
        let value = value.into();
        let fits = value.len() == DIGEST_HEX_BYTES
            && value
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
        if fits {
            Ok(Self(value))
        } else {
            Err(PlanError::Digest)
        }
    }

    /// The digest as text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Digest {
    type Error = PlanError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<Digest> for String {
    fn from(value: Digest) -> Self {
        value.0
    }
}

/// A host file that is used only while it has this content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    /// Absolute path of the file.
    pub path: PathBuf,
    /// Digest it must have.
    pub sha256: Digest,
}

/// A host socket the guest reaches over vsock.
///
/// A port without a listener on the host is reset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VsockPort {
    /// Lifecycle of the guest program, and the launch gate.
    Control,
    /// Terminal bytes.
    Terminal,
    /// Hook reports.
    Hooks,
    /// Outgoing connections.
    Net,
    /// Model requests that carry a login.
    Login,
    /// Commits leaving the guest.
    Git,
}

impl VsockPort {
    /// The guest port number.
    #[must_use]
    pub const fn number(self) -> u32 {
        // Above 1023, so no port is one the guest kernel treats as privileged.
        match self {
            Self::Control => 1024,
            Self::Terminal => 1025,
            Self::Hooks => 1026,
            Self::Net => 1027,
            Self::Login => 1028,
            Self::Git => 1029,
        }
    }
}

/// The host program and environment a Claude subscription handover runs with.
///
/// The supervisor's own environment belongs to the guest program, so the
/// daemon passes these host values through the plan instead. They never enter
/// the guest's environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaudeHandover {
    /// Absolute path of the owner's `claude` program.
    pub program: PathBuf,
    /// Absolute path of the owner's home.
    pub home: PathBuf,
    /// Absolute path of the configured Claude directory, when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_dir: Option<PathBuf>,
    /// The PATH the handover child searches for helpers.
    pub path: String,
}

/// Where the guest reaches the host's login service, and what names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoginUse {
    /// Path of the login file on the host.
    pub path: PathBuf,
    /// Name of the login service.
    pub id: String,
    /// Where the credential comes from.
    pub source: Source,
    /// The protocol the login speaks.
    pub protocol: Protocol,
    /// The upstream origin the login reaches.
    pub origin: String,
    /// The path prefix below the origin.
    pub base_path: String,
    /// The addresses the login may reach.
    pub addresses: Vec<IpAddr>,
    /// The host handover of a Claude subscription login.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handover: Option<ClaudeHandover>,
}

impl LoginUse {
    /// Whether the two logins reach the same upstream in the same way.
    ///
    /// The identity of a login is its source, its protocol, its origin, its
    /// base path and, for a gateway, the addresses it may reach: a session
    /// that runs with one of them may not run with the other. An API key or
    /// subscription login resolves its origin name on every connection, so its
    /// pinned addresses are not part of its identity.
    #[must_use]
    pub fn same_grant(&self, other: &LoginUse) -> bool {
        self.source == other.source
            && self.protocol == other.protocol
            && self.origin == other.origin
            && self.base_path == other.base_path
            && (self.source != Source::Gateway || self.addresses == other.addresses)
    }

    /// The addresses the login may reach, as one text.
    #[must_use]
    pub fn address_list(&self) -> String {
        self.addresses
            .iter()
            .map(IpAddr::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The login an instance runs with after a resume.
    ///
    /// The stored login says what the session was created with; the current
    /// login says what the store holds now. The instance runs with the current
    /// one, because the credential of the stored one may be gone, but only when
    /// the current one reaches the same upstream in the same way.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxError::LoginRefused`] when the two logins do not reach
    /// the same upstream, naming the addresses of both.
    pub fn resumed(stored: &LoginUse, current: &LoginUse) -> Result<LoginUse, SandboxError> {
        if !stored.same_grant(current) {
            return Err(SandboxError::LoginRefused {
                message: format!(
                    "the session was created with a login that reaches {}, but the login of the \
                     store reaches {}",
                    stored.address_list(),
                    current.address_list()
                ),
            });
        }
        Ok(current.clone())
    }
}

/// The machine of one instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    /// The instance this machine belongs to.
    pub instance: InstanceId,
    /// Guest kernel.
    pub kernel: Artifact,
    /// Guest helper, loaded as the initial ramdisk.
    pub initrd: Artifact,
    /// Raw disks the guest reads: the root image first, then the seed of the
    /// checkout when there is one.
    pub read_only_disks: Vec<Artifact>,
    /// The one raw disk the guest writes. The host never mounts it.
    pub session_disk: PathBuf,
    /// Size in MiB with which the session disk is created.
    pub session_disk_mib: u32,
    /// The repository the guest works in; without it there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout: Option<Checkout>,
    /// Folders of the host the guest sees, after the read-only disks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_disks: Vec<ToolDisk>,
    /// Who the program runs as; without it, the guest's root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<GuestUser>,
    /// What the guest reaches on the network; without it there is none.
    pub network: Option<Policy>,
    /// The host's login service the guest reaches; without it there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<LoginUse>,
    /// Ports the guest reaches.
    pub vsock: Vec<VsockPort>,
    /// Virtual processors.
    pub cpus: u8,
    /// Memory in MiB.
    pub memory_mib: u32,
}

impl Plan {
    /// Checks everything that does not need the host's files.
    ///
    /// # Errors
    ///
    /// Returns the [`PlanError`] of the first rule the plan breaks.
    pub fn validate(&self) -> Result<(), PlanError> {
        if self.cpus == 0 || self.cpus > MAX_CPUS {
            return Err(PlanError::Cpus(self.cpus));
        }
        if !(MIN_MEMORY_MIB..=MAX_MEMORY_MIB).contains(&self.memory_mib) {
            return Err(PlanError::Memory(self.memory_mib));
        }
        if self.session_disk_mib == 0 {
            return Err(PlanError::DiskSize);
        }
        if self.read_only_disks.is_empty() || self.read_only_disks.len() > MAX_READ_ONLY_DISKS {
            return Err(PlanError::DiskCount(self.read_only_disks.len()));
        }
        // The guest takes the second read-only disk for the seed.
        let seeded = self.read_only_disks.len() > 1;
        if self.checkout.is_some() != seeded
            || self
                .checkout
                .as_ref()
                .is_some_and(|it| !it.is_well_formed())
        {
            return Err(PlanError::Checkout);
        }
        let artifacts = [&self.kernel, &self.initrd]
            .into_iter()
            .chain(&self.read_only_disks);
        for artifact in artifacts {
            check_path(&artifact.path)?;
            if artifact.path == self.session_disk {
                return Err(PlanError::SharedDisk);
            }
        }
        check_path(&self.session_disk)?;
        if self.tool_disks.len() > MAX_TOOL_DISKS {
            return Err(PlanError::DiskCount(self.tool_disks.len()));
        }
        for disk in &self.tool_disks {
            check_path(&disk.path)?;
            if disk.path == self.session_disk {
                return Err(PlanError::SharedDisk);
            }
            if !disk.mounts.is_well_formed() {
                return Err(PlanError::Path(disk.path.clone()));
            }
        }
        if !self.vsock.contains(&VsockPort::Control) {
            return Err(PlanError::NoControlPort);
        }
        if !self.vsock.contains(&VsockPort::Terminal) {
            return Err(PlanError::NoTerminalPort);
        }
        if self.network.is_some() != self.vsock.contains(&VsockPort::Net) {
            return Err(PlanError::NetworkPort);
        }
        if self.login.is_some() != self.vsock.contains(&VsockPort::Login) {
            return Err(PlanError::LoginPort);
        }
        if let Some(login) = &self.login {
            check_path(&login.path)?;
            if login.id.is_empty() {
                return Err(PlanError::LoginId);
            }
            if let Some(handover) = &login.handover {
                check_path(&handover.program)?;
                check_path(&handover.home)?;
                if let Some(config_dir) = &handover.config_dir {
                    check_path(config_dir)?;
                }
            }
        }
        for (index, port) in self.vsock.iter().enumerate() {
            if self.vsock[..index].contains(port) {
                return Err(PlanError::RepeatedPort(*port));
            }
        }
        Ok(())
    }
}

/// Requires an absolute path that means what it says.
fn check_path(path: &Path) -> Result<(), PlanError> {
    let direct = path.is_absolute()
        && path
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)));
    if direct {
        Ok(())
    } else {
        Err(PlanError::Path(path.to_path_buf()))
    }
}

/// Why a plan or one of its values is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlanError {
    /// The instance id cannot name a directory.
    #[error("instance id must be 1 to 64 ASCII letters, digits and inner hyphens")]
    InstanceId,
    /// The digest is not a SHA-256.
    #[error("digest must be 64 lowercase hexadecimal characters")]
    Digest,
    /// A path is relative or walks upwards.
    #[error("path {} is not a direct absolute path", .0.display())]
    Path(PathBuf),
    /// The processor count is out of range.
    #[error("{0} processors are outside 1 to {MAX_CPUS}")]
    Cpus(u8),
    /// The memory size is out of range.
    #[error("{0} MiB of memory are outside {MIN_MEMORY_MIB} to {MAX_MEMORY_MIB}")]
    Memory(u32),
    /// The checkout is malformed or lacks its seed, or a seed lacks it.
    #[error("the plan needs a well-formed checkout and its seed disk, or neither")]
    Checkout,
    /// The session disk would hold nothing.
    #[error("the session disk has no size")]
    DiskSize,
    /// No disk, or too many.
    #[error("{0} read-only disks are outside 1 to {MAX_READ_ONLY_DISKS}")]
    DiskCount(usize),
    /// A file the guest only reads is also the disk it writes.
    #[error("the session disk is also given read-only")]
    SharedDisk,
    /// Nothing to run.
    #[error("the plan names no program")]
    NoProgram,
    /// The program could not be sent to the guest.
    #[error("the program and its environment encode to more than {0} bytes")]
    ProgramSize(usize),
    /// The guest files break size, count, path or mode rules.
    #[error("guest files are invalid: {0}")]
    GuestFiles(String),
    /// The guest could not report or be stopped.
    #[error("the plan has no control port")]
    NoControlPort,
    /// The program would have no terminal.
    #[error("the plan has no terminal port")]
    NoTerminalPort,
    /// A network policy without its port, or the other way round.
    #[error("the plan needs both a network policy and the net port, or neither")]
    NetworkPort,
    /// A login use without its port, or the other way round.
    #[error("the plan needs both a login use and the login port, or neither")]
    LoginPort,
    /// The login use names no service.
    #[error("the login use has no id")]
    LoginId,
    /// A port is listed twice.
    #[error("port {0:?} is listed twice")]
    RepeatedPort(VsockPort),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest() -> Digest {
        Digest::new("a".repeat(DIGEST_HEX_BYTES)).expect("digest")
    }

    fn artifact(path: &str) -> Artifact {
        Artifact {
            path: PathBuf::from(path),
            sha256: digest(),
        }
    }

    fn plan() -> Plan {
        Plan {
            instance: InstanceId::new("instance").expect("instance id"),
            kernel: artifact("/images/kernel"),
            initrd: artifact("/images/initrd"),
            read_only_disks: vec![artifact("/images/root.img")],
            session_disk: PathBuf::from("/state/session.ext4"),
            session_disk_mib: 256,
            checkout: None,
            tool_disks: Vec::new(),
            user: None,
            network: None,
            login: None,
            vsock: vec![VsockPort::Control, VsockPort::Terminal],
            cpus: 1,
            memory_mib: 512,
        }
    }

    fn login(path: &str, id: &str) -> LoginUse {
        LoginUse {
            path: PathBuf::from(path),
            id: id.to_owned(),
            source: Source::ApiKey,
            protocol: Protocol::Responses,
            origin: "https://api.example.com:443".to_owned(),
            base_path: String::new(),
            addresses: vec![IpAddr::V4(std::net::Ipv4Addr::new(93, 184, 216, 34))],
            handover: None,
        }
    }

    #[test]
    fn a_login_use_needs_its_port() {
        let mut with_login = plan();
        with_login.login = Some(login("/state/login.sock", "service"));
        assert_eq!(with_login.validate(), Err(PlanError::LoginPort));

        let mut with_port = plan();
        with_port.vsock.push(VsockPort::Login);
        assert_eq!(with_port.validate(), Err(PlanError::LoginPort));
    }

    #[test]
    fn a_login_use_with_its_port_validates() {
        let mut plan = plan();
        plan.login = Some(login("/state/login.sock", "service"));
        plan.vsock.push(VsockPort::Login);
        assert_eq!(plan.validate(), Ok(()));
    }

    #[test]
    fn a_login_use_needs_an_id() {
        let mut plan = plan();
        plan.login = Some(login("/state/login.sock", ""));
        plan.vsock.push(VsockPort::Login);
        assert_eq!(plan.validate(), Err(PlanError::LoginId));
    }

    #[test]
    fn a_login_use_needs_a_direct_absolute_path() {
        let mut plan = plan();
        plan.login = Some(login("state/login.sock", "service"));
        plan.vsock.push(VsockPort::Login);
        assert_eq!(
            plan.validate(),
            Err(PlanError::Path(PathBuf::from("state/login.sock")))
        );
    }

    #[test]
    fn a_login_use_is_optional_in_a_plan() {
        let json = serde_json::to_value(plan()).expect("serialize");
        assert!(json.get("login").is_none());
        let read: Plan = serde_json::from_value(json).expect("deserialize");
        assert_eq!(read, plan());
    }

    #[test]
    fn two_logins_match_only_when_they_reach_the_same_upstream() {
        let one = login("/state/logins/work.json", "one");
        let mut same = one.clone();
        same.id = "two".to_owned();
        assert!(one.same_grant(&same));
        assert_eq!(one.address_list(), "93.184.216.34");

        let mut moved = one.clone();
        moved.addresses = vec![IpAddr::V4(std::net::Ipv4Addr::new(93, 184, 216, 35))];
        // An API key login resolves its origin name on every connection, so a
        // changed pinned address does not move the grant.
        assert!(one.same_grant(&moved));
        assert_eq!(moved.address_list(), "93.184.216.35");

        let mut gateway = one.clone();
        gateway.source = Source::Gateway;
        let mut moved_gateway = LoginUse {
            source: Source::Gateway,
            addresses: moved.addresses,
            ..one.clone()
        };
        // A gateway connects only to its confirmed addresses, so a changed
        // address is a different grant.
        assert!(!gateway.same_grant(&moved_gateway));
        moved_gateway.addresses.clone_from(&gateway.addresses);
        moved_gateway.id = "two".to_owned();
        assert!(gateway.same_grant(&moved_gateway));

        let mut other_origin = one.clone();
        other_origin.origin = "https://api.other.example:443".to_owned();
        assert!(!one.same_grant(&other_origin));

        let mut other_protocol = one.clone();
        other_protocol.protocol = Protocol::Anthropic;
        assert!(!one.same_grant(&other_protocol));

        let mut other_source = one.clone();
        other_source.source = Source::Gateway;
        assert!(!one.same_grant(&other_source));

        let mut other_base = one.clone();
        other_base.base_path = "/v1".to_owned();
        assert!(!one.same_grant(&other_base));
    }
}
