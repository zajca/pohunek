//! The `[sandbox]` section of the service file, as the host takes it.
//!
//! The section names what a sandboxed session may read, how large its machine
//! is, and which destinations it reaches. A section that names an invalid key
//! leaves the host without a sandbox: the reason is kept in the
//! configuration and named in every report of the host.

// Rust guideline compliant 2026-12-25

use std::path::{Path, PathBuf};

use pohunek_sandbox::egress::Policy;
use pohunek_sandbox::{MAX_CPUS, MAX_MEMORY_MIB, MIN_MEMORY_MIB};
use pohunek_service_config::{SandboxNetwork, SandboxSettings, ServiceConfig};

use super::{MachineSize, SandboxHostConfig};

/// Prefix that marks a read path as relative to the owner's home.
const HOME_PREFIX: &str = "~/";

impl SandboxHostConfig {
    /// The configuration of a host, as the `[sandbox]` section of the service
    /// file says.
    ///
    /// The paths, the size of the machine, and the destinations of the egress
    /// policy come from the section. A section that names an invalid key, or a
    /// value outside what a machine may be given, leaves the host without a
    /// sandbox: [`Self::config_error`] then holds the reason, naming the key.
    #[must_use]
    pub fn from_service(base: SandboxHostConfig, service: &ServiceConfig) -> Self {
        let mut config = base;
        let settings = match service.sandbox() {
            Ok(settings) => settings,
            Err(error) => {
                config.config_error = Some(error.to_string());
                return config;
            }
        };
        let machine = match machine_of(settings) {
            Ok(machine) => machine,
            Err(reason) => {
                config.config_error = Some(reason);
                return config;
            }
        };
        let read = match read_paths(&config.home, &settings.read) {
            Ok(read) => read,
            Err(reason) => {
                config.config_error = Some(reason);
                return config;
            }
        };
        config.machine = machine;
        config.read = read;
        config.network = network_policy(settings);
        config.config_error = None;
        config
    }
}

/// The machine of the settings, or the reason its bounds are broken.
fn machine_of(settings: &SandboxSettings) -> Result<MachineSize, String> {
    let cpus = u8::try_from(settings.cpus)
        .ok()
        .filter(|cpus| *cpus <= MAX_CPUS)
        .ok_or_else(|| format!("sandbox.cpus: must be between 1 and {MAX_CPUS}"))?;
    if !(MIN_MEMORY_MIB..=MAX_MEMORY_MIB).contains(&settings.memory_mib) {
        return Err(format!(
            "sandbox.memory_mib: must be between {MIN_MEMORY_MIB} and {MAX_MEMORY_MIB}"
        ));
    }
    Ok(MachineSize {
        cpus,
        memory_mib: settings.memory_mib,
        disk_mib: settings.disk_mib,
    })
}

/// The read paths of the settings, with the home of the owner resolved.
fn read_paths(home: &Path, paths: &[String]) -> Result<Vec<PathBuf>, String> {
    paths.iter().map(|path| expand(home, path)).collect()
}

/// The path of the owner, or the reason it is not one.
fn expand(home: &Path, path: &str) -> Result<PathBuf, String> {
    if let Some(rest) = path.strip_prefix(HOME_PREFIX) {
        return Ok(home.join(rest));
    }
    let candidate = Path::new(path);
    if candidate.is_absolute() {
        return Ok(candidate.to_path_buf());
    }
    Err(format!(
        "sandbox.read: {path} must start with `/` or `{HOME_PREFIX}`"
    ))
}

/// What a session may reach, as the network of the settings says.
///
/// A public network reaches any name on the listed ports. A listed network
/// reaches the named hosts only; names that are not listed are refused.
fn network_policy(settings: &SandboxSettings) -> Policy {
    match settings.network {
        SandboxNetwork::Public => Policy {
            ports: settings.ports.clone(),
            names: None,
        },
        SandboxNetwork::List => Policy {
            ports: settings.ports.clone(),
            names: Some(settings.names.clone()),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use pohunek_sandbox::egress::Policy;
    use pohunek_sandbox::Checkout;
    use pohunek_service_config::ServiceConfig;
    use protocol::SandboxSetupState;

    use crate::sandbox_host::{MachineSize, SandboxHost, SandboxHostConfig, Work};

    /// A complete service file without `[sandbox]`.
    const BASE: &str = "schema_version = 8\nprefix = \"/home/u/.local\"\nactive_version = \"0.31.6\"\n\n[namespace]\nuid = 1000\nstate_root = \"/home/u/.local/state/pohunek\"\nruntime_root = \"/run/user/1000/pohunek\"\nsession_tmp_root = \"/home/u/.cache/pohunek/session-tmp\"\n\n[deadlines]\nworker_connect_ms = 10000\nworker_initialize_ms = 45000\nlaunchctl_command_ms = 10000\nworker_exit_timeout_ms = 30000\ndaemon_exit_timeout_ms = 30000\ndaemon_restart_throttle_ms = 5000\n\n[environment]\nsearch_path = [\"/usr/bin\"]\nallowlist = [\"PATH\"]\n\n[sweep]\ngrace_ms = 5000\n\n[input]\ninitial_startup_grace_ms = 5000\nsubmit_delay_ms = 150\nwrite_stall_timeout_ms = 3000\n\n[waits]\nturn_default_ms = 300000\nturn_max_ms = 1800000\n\n[hooks]\nstderr_tail_bytes = 4096\n\n[events]\nmax_file_bytes = 33554432\nmax_files = 8\nmax_age_days = 14\n\n[limits]\nopen_files = 8192\n";

    /// The base configuration of a host, without what the service file says.
    fn base() -> SandboxHostConfig {
        SandboxHostConfig {
            directory: PathBuf::from("/var/lib/pohunek/sandbox"),
            supervisor: PathBuf::from("/usr/lib/pohunek/pohunek-sandbox"),
            guest: PathBuf::from("/usr/lib/pohunek/pohunek-sandbox-guest"),
            machine: MachineSize {
                cpus: 1,
                memory_mib: 512,
                disk_mib: 1024,
            },
            idle_export_interval: std::time::Duration::from_secs(300),
            home: PathBuf::from("/home/u"),
            read: Vec::new(),
            create_budget: std::time::Duration::from_secs(60),
            part_deadline: std::time::Duration::from_secs(20),
            tool_spare_bytes: 0,
            host_root: PathBuf::from("/"),
            network: Policy::default(),
            config_error: None,
        }
    }

    /// The service file with `[sandbox]` inserted before `[limits]`.
    fn service_file(sandbox: &str) -> String {
        BASE.replacen("[limits]", &format!("[sandbox]\n{sandbox}\n\n[limits]"), 1)
    }

    /// The service configuration of the `[sandbox]` section, read from a file
    /// of its own so that the section is read as the daemon reads it.
    fn service(sandbox: &str) -> ServiceConfig {
        let directory = pohunek_test_support::tempdir().expect("a fixture directory");
        let path = directory.path().join("service.toml");
        std::fs::write(&path, service_file(sandbox)).expect("the service file is written");
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o600);
        std::fs::set_permissions(&path, mode).expect("the service file is owner-only");
        ServiceConfig::load(&path).expect("the service file loads despite its [sandbox] section")
    }

    /// The work of a session, which a host that refuses never reads.
    fn work() -> Work {
        Work {
            git: PathBuf::from("/usr/bin/git"),
            repository: PathBuf::from("/home/u/repo"),
            checkout: Checkout {
                path: "/repo".to_owned(),
                commit: "0000000000000000000000000000000000000000".to_owned(),
                branch: "main".to_owned(),
                author_name: "owner".to_owned(),
                author_email: "owner@example.com".to_owned(),
                started: 0,
                extra_ref: None,
            },
        }
    }

    #[test]
    fn t12_the_section_gives_the_paths_the_machine_and_the_policy() {
        let config = SandboxHostConfig::from_service(
            base(),
            &service(
                "read = [\"~/work/shared\", \"/opt/data\"]\ncpus = 4\nmemory_mib = 8192\ndisk_mib = 40960\nnetwork = \"list\"\nnames = [\"api.example.com\"]\nports = [443]",
            ),
        );
        assert_eq!(config.config_error, None);
        assert_eq!(
            config.read,
            vec![
                PathBuf::from("/home/u/work/shared"),
                PathBuf::from("/opt/data"),
            ]
        );
        assert_eq!(
            config.machine,
            MachineSize {
                cpus: 4,
                memory_mib: 8192,
                disk_mib: 40960,
            }
        );
        assert_eq!(
            config.network,
            Policy {
                ports: vec![443],
                names: Some(vec!["api.example.com".to_owned()]),
            }
        );
    }

    #[tokio::test]
    async fn t13_an_invalid_section_leaves_the_host_without_a_sandbox() {
        let config = SandboxHostConfig::from_service(base(), &service("netwrok = \"list\""));
        let reason = config
            .config_error
            .as_deref()
            .expect("the invalid key is kept");
        assert!(reason.contains("netwrok"), "{reason}");

        let host = SandboxHost::new(config);
        let status = host.status().await.expect("the host answers");
        assert_eq!(status.state, SandboxSetupState::Unavailable);
        let what = status.what.as_deref().expect("the reason is named");
        assert!(what.contains("netwrok"), "{what}");

        let error = host
            .prepare("session-1", &work(), None)
            .await
            .expect_err("the host refuses to prepare");
        assert!(error.msg.contains("netwrok"), "{}", error.msg);
    }

    #[test]
    fn t14_a_missing_section_gives_the_defaults() {
        let config = SandboxHostConfig::from_service(base(), &service(""));
        assert_eq!(config.config_error, None);
        assert!(config.read.is_empty());
        assert_eq!(
            config.machine,
            MachineSize {
                cpus: 2,
                memory_mib: 4096,
                disk_mib: 20480,
            }
        );
        assert_eq!(config.network, Policy::default());
    }
}
