// Rust guideline compliant 2026-10-14

use std::fmt;

use toml::{Table, Value};

pub(crate) fn known_keys_sample() -> Table {
    let mut table = Table::new();
    table.insert(
        "read".to_string(),
        Value::Array(vec![Value::String(String::new())]),
    );
    table.insert(
        "cpus".to_string(),
        Value::Integer(i64::from(DEFAULT_SANDBOX_CPUS) + 1),
    );
    table.insert(
        "memory_mib".to_string(),
        Value::Integer(i64::from(DEFAULT_SANDBOX_MEMORY_MIB) + 1),
    );
    table.insert(
        "disk_mib".to_string(),
        Value::Integer(i64::from(DEFAULT_SANDBOX_DISK_MIB) + 1),
    );
    table.insert(
        "network".to_string(),
        Value::String(SandboxNetwork::List.as_str().to_string()),
    );
    table.insert(
        "names".to_string(),
        Value::Array(vec![Value::String(String::new())]),
    );
    table.insert(
        "ports".to_string(),
        Value::Array(vec![Value::Integer(i64::from(DEFAULT_SANDBOX_PORTS[0]))]),
    );
    table
}

/// Default number of CPUs given to a sandbox.
pub const DEFAULT_SANDBOX_CPUS: u32 = 2;
/// Default memory limit in MiB given to a sandbox.
pub const DEFAULT_SANDBOX_MEMORY_MIB: u32 = 4096;
/// Default disk limit in MiB given to a sandbox.
pub const DEFAULT_SANDBOX_DISK_MIB: u32 = 20480;
/// Default outbound destination ports reachable from a sandbox.
pub const DEFAULT_SANDBOX_PORTS: [u16; 2] = [80, 443];
/// Prefix that marks a sandbox read path as relative to the user's home.
const HOME_PREFIX: &str = "~/";

/// Network policy of the sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SandboxNetwork {
    /// Access to any host on the configured outbound ports.
    #[default]
    Public,
    /// Access limited to the listed hosts and ports.
    List,
}

impl SandboxNetwork {
    /// Returns the configuration spelling of the policy.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::List => "list",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "public" => Some(Self::Public),
            "list" => Some(Self::List),
            _ => None,
        }
    }
}

/// Validated settings of the optional `[sandbox]` section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxSettings {
    /// Extra paths mounted read-only into the sandbox.
    pub read: Vec<String>,
    /// Number of CPUs available to the sandbox.
    pub cpus: u32,
    /// Memory limit in MiB.
    pub memory_mib: u32,
    /// Disk limit in MiB.
    pub disk_mib: u32,
    /// Network policy.
    pub network: SandboxNetwork,
    /// Hostnames reachable under [`SandboxNetwork::List`].
    pub names: Vec<String>,
    /// Outbound destination ports reachable under any [`SandboxNetwork`] policy.
    pub ports: Vec<u16>,
}

impl Default for SandboxSettings {
    fn default() -> Self {
        Self {
            read: Vec::new(),
            cpus: DEFAULT_SANDBOX_CPUS,
            memory_mib: DEFAULT_SANDBOX_MEMORY_MIB,
            disk_mib: DEFAULT_SANDBOX_DISK_MIB,
            network: SandboxNetwork::default(),
            names: Vec::new(),
            ports: DEFAULT_SANDBOX_PORTS.to_vec(),
        }
    }
}

/// A rejected `[sandbox]` setting, naming the offending key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxConfigError {
    /// Offending key inside `[sandbox]`.
    pub key: String,
    /// Why the value was rejected.
    pub reason: String,
}

impl SandboxConfigError {
    fn new(key: &str, reason: impl Into<String>) -> Self {
        Self {
            key: key.to_string(),
            reason: reason.into(),
        }
    }

    /// Returns the offending key inside `[sandbox]`.
    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Returns why the value was rejected.
    #[must_use]
    pub fn reason(&self) -> &str {
        &self.reason
    }
}

impl fmt::Display for SandboxConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "sandbox.{}: {}", self.key, self.reason)
    }
}

impl std::error::Error for SandboxConfigError {}

/// The optional `[sandbox]` section of a service file, as it was read.
///
/// A section that names an invalid key, or a value outside what a sandbox may
/// be given, is rejected as a whole: [`Self::settings`] then holds the reason
/// and [`Self::raw`] keeps the table the file carried, so that writing the
/// configuration back neither drops the section nor reopens the network the
/// owner closed. The section is invalid until the owner fixes it, so the
/// daemon runs without a sandbox rather than with a different one.
///
/// The rejected table is kept as the text it was read as: that is what is
/// written back unchanged. Equality compares only the validated settings for a
/// valid section, and both the error and the kept text for a rejected one.
#[derive(Debug, Clone)]
pub(crate) struct SandboxSection {
    settings: Result<SandboxSettings, SandboxConfigError>,
    raw: String,
}

impl PartialEq for SandboxSection {
    fn eq(&self, other: &Self) -> bool {
        match (&self.settings, &other.settings) {
            (Ok(left), Ok(right)) => left == right,
            (Err(left), Err(right)) => left == right && self.raw == other.raw,
            _ => false,
        }
    }
}

impl Eq for SandboxSection {}

impl SandboxSection {
    /// The section of a file, from the table it carried.
    pub(crate) fn parse(table: Option<&Table>) -> Self {
        let raw = table.unwrap_or(&Table::new()).to_string();
        let settings = parse_sandbox_table(table);
        Self { settings, raw }
    }

    /// The defaults of a configuration built without a file.
    pub(crate) fn defaults() -> Self {
        Self {
            settings: Ok(SandboxSettings::default()),
            raw: String::new(),
        }
    }

    /// The validated settings, or the key that was rejected.
    ///
    /// # Errors
    ///
    /// Returns the [`SandboxConfigError`] naming the rejected key.
    pub(crate) fn settings(&self) -> Result<&SandboxSettings, &SandboxConfigError> {
        self.settings.as_ref()
    }

    /// The table the section is written back as: the one the file carried when
    /// the section was rejected, and the settings alone otherwise.
    pub(crate) fn to_raw_table(&self) -> Option<Table> {
        match &self.settings {
            Ok(settings) => to_raw_table(settings),
            Err(_rejected) => toml::from_str(&self.raw).ok(),
        }
    }
}

/// Refuses a top-level `[sandbox]` entry in a previous-schema file.
///
/// Schemas 2 to 6 reject it through `deny_unknown_fields`; schema 7 tolerates
/// other unknown keys, so its upgrade arm checks explicitly instead of
/// dropping the section silently.
pub(crate) fn refuse_in_previous_schema(
    path: &std::path::Path,
    text: &str,
    table: &Table,
    schema: u32,
) -> Result<(), crate::ConfigError> {
    if !table.contains_key("sandbox") {
        return Ok(());
    }
    let line = top_level_key_line(text, "sandbox").unwrap_or(1);
    Err(crate::ConfigError::Parse {
        path: path.to_path_buf(),
        message: format!(
            "unknown field `sandbox` (line {line}); a schema {schema} file does not accept `[sandbox]`"
        ),
    })
}

fn top_level_key_line(text: &str, name: &str) -> Option<usize> {
    let document = toml_edit::ImDocument::parse(text).ok()?;
    let (key, item) = document.as_table().get_key_value(name)?;
    let span = key.span().or_else(|| item.span())?;
    Some(crate::position(text, span.start).0)
}

/// Parses the optional `[sandbox]` table without failing the daemon start.
///
/// Unknown keys and invalid values are reported as a [`SandboxConfigError`]
/// naming the offending key. A missing table yields the defaults.
pub(crate) fn parse_sandbox_table(
    table: Option<&Table>,
) -> Result<SandboxSettings, SandboxConfigError> {
    let Some(table) = table else {
        return Ok(SandboxSettings::default());
    };
    let mut settings = SandboxSettings::default();
    for (key, value) in table {
        match key.as_str() {
            "read" => settings.read = parse_read_paths(value)?,
            "cpus" => settings.cpus = parse_positive_u32(key, value)?,
            "memory_mib" => settings.memory_mib = parse_positive_u32(key, value)?,
            "disk_mib" => settings.disk_mib = parse_positive_u32(key, value)?,
            "network" => settings.network = parse_network(value)?,
            "names" => settings.names = parse_names(value)?,
            "ports" => settings.ports = parse_ports(value)?,
            other => {
                return Err(SandboxConfigError::new(
                    &crate::key_names::display_key(other),
                    "unknown sandbox key",
                ));
            }
        }
    }
    refuse_unlisted_names(&settings)?;
    Ok(settings)
}

/// Refuses names that a public network would ignore.
///
/// A list of names is a narrowing of the network: without `network = "list"`
/// it would be read and dropped, leaving the whole internet reachable.
fn refuse_unlisted_names(settings: &SandboxSettings) -> Result<(), SandboxConfigError> {
    if settings.names.is_empty() || settings.network == SandboxNetwork::List {
        return Ok(());
    }
    Err(SandboxConfigError::new(
        "names",
        "must be empty unless `network = \"list\"` names what may be reached",
    ))
}

/// Serializes validated sandbox settings back to the raw table.
///
/// Default settings are omitted.
pub(crate) fn to_raw_table(settings: &SandboxSettings) -> Option<Table> {
    if *settings == SandboxSettings::default() {
        return None;
    }
    let defaults = SandboxSettings::default();
    let mut table = Table::new();
    if settings.read != defaults.read {
        table.insert(
            "read".to_string(),
            Value::Array(settings.read.iter().cloned().map(Value::String).collect()),
        );
    }
    if settings.cpus != defaults.cpus {
        table.insert("cpus".to_string(), Value::Integer(i64::from(settings.cpus)));
    }
    if settings.memory_mib != defaults.memory_mib {
        table.insert(
            "memory_mib".to_string(),
            Value::Integer(i64::from(settings.memory_mib)),
        );
    }
    if settings.disk_mib != defaults.disk_mib {
        table.insert(
            "disk_mib".to_string(),
            Value::Integer(i64::from(settings.disk_mib)),
        );
    }
    if settings.network != defaults.network {
        table.insert(
            "network".to_string(),
            Value::String(settings.network.as_str().to_string()),
        );
    }
    if settings.names != defaults.names {
        table.insert(
            "names".to_string(),
            Value::Array(settings.names.iter().cloned().map(Value::String).collect()),
        );
    }
    if settings.ports != defaults.ports {
        table.insert(
            "ports".to_string(),
            Value::Array(
                settings
                    .ports
                    .iter()
                    .map(|port| Value::Integer(i64::from(*port)))
                    .collect(),
            ),
        );
    }
    Some(table)
}

fn parse_positive_u32(key: &str, value: &Value) -> Result<u32, SandboxConfigError> {
    let number = value
        .as_integer()
        .ok_or_else(|| SandboxConfigError::new(key, "must be an integer"))?;
    let positive = u32::try_from(number)
        .ok()
        .filter(|parsed| *parsed >= 1)
        .ok_or_else(|| SandboxConfigError::new(key, "must be at least 1"))?;
    Ok(positive)
}

fn parse_network(value: &Value) -> Result<SandboxNetwork, SandboxConfigError> {
    let raw = value
        .as_str()
        .ok_or_else(|| SandboxConfigError::new("network", "must be a string"))?;
    SandboxNetwork::parse(raw)
        .ok_or_else(|| SandboxConfigError::new("network", "must be `public` or `list`"))
}

fn parse_read_paths(value: &Value) -> Result<Vec<String>, SandboxConfigError> {
    let mut paths = Vec::new();
    for entry in parse_string_array("read", value)? {
        if entry.is_empty() || !(entry.starts_with('/') || entry.starts_with(HOME_PREFIX)) {
            return Err(SandboxConfigError::new(
                "read",
                "each path must be non-empty and start with `/` or `~/`",
            ));
        }
        paths.push(entry);
    }
    Ok(paths)
}

fn parse_names(value: &Value) -> Result<Vec<String>, SandboxConfigError> {
    let mut names = Vec::new();
    for entry in parse_string_array("names", value)? {
        if entry.is_empty()
            || entry
                .chars()
                .any(|character| character.is_control() || character.is_whitespace())
        {
            return Err(SandboxConfigError::new(
                "names",
                "each name must be a non-empty hostname without whitespace",
            ));
        }
        names.push(entry);
    }
    Ok(names)
}

fn parse_ports(value: &Value) -> Result<Vec<u16>, SandboxConfigError> {
    let array = value
        .as_array()
        .ok_or_else(|| SandboxConfigError::new("ports", "must be an array of integers"))?;
    let mut ports = Vec::with_capacity(array.len());
    for entry in array {
        let number = entry
            .as_integer()
            .ok_or_else(|| SandboxConfigError::new("ports", "must be an array of integers"))?;
        let port = u16::try_from(number)
            .ok()
            .filter(|parsed| *parsed >= 1)
            .ok_or_else(|| {
                SandboxConfigError::new("ports", "each port must be between 1 and 65535")
            })?;
        ports.push(port);
    }
    Ok(ports)
}

fn parse_string_array(key: &str, value: &Value) -> Result<Vec<String>, SandboxConfigError> {
    let array = value
        .as_array()
        .ok_or_else(|| SandboxConfigError::new(key, "must be an array of strings"))?;
    let mut strings = Vec::with_capacity(array.len());
    for entry in array {
        let string = entry
            .as_str()
            .ok_or_else(|| SandboxConfigError::new(key, "must be an array of strings"))?;
        strings.push(string.to_string());
    }
    Ok(strings)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{
        parse_sandbox_table, to_raw_table, SandboxNetwork, SandboxSettings, DEFAULT_SANDBOX_CPUS,
        DEFAULT_SANDBOX_DISK_MIB, DEFAULT_SANDBOX_MEMORY_MIB, DEFAULT_SANDBOX_PORTS,
    };

    /// A complete service file without `[sandbox]`.
    const BASE: &str = "schema_version = 8\nprefix = \"/home/u/.local\"\nactive_version = \"0.31.6\"\n\n[namespace]\nuid = 1000\nstate_root = \"/home/u/.local/state/pohunek\"\nruntime_root = \"/run/user/1000/pohunek\"\nsession_tmp_root = \"/home/u/.cache/pohunek/session-tmp\"\n\n[deadlines]\nworker_connect_ms = 10000\nworker_initialize_ms = 45000\nlaunchctl_command_ms = 10000\nworker_exit_timeout_ms = 30000\ndaemon_exit_timeout_ms = 30000\ndaemon_restart_throttle_ms = 5000\n\n[environment]\nsearch_path = [\"/usr/bin\"]\nallowlist = [\"PATH\"]\n\n[sweep]\ngrace_ms = 5000\n\n[input]\ninitial_startup_grace_ms = 5000\nsubmit_delay_ms = 150\nwrite_stall_timeout_ms = 3000\n\n[waits]\nturn_default_ms = 300000\nturn_max_ms = 1800000\n\n[hooks]\nstderr_tail_bytes = 4096\n\n[events]\nmax_file_bytes = 33554432\nmax_files = 8\nmax_age_days = 14\n\n[limits]\nopen_files = 8192\n";

    fn parse(text: &str) -> Result<SandboxSettings, super::SandboxConfigError> {
        let table: toml::Table = toml::from_str(text).expect("valid TOML");
        parse_sandbox_table(Some(&table))
    }

    /// The service file with `[sandbox]` inserted before `[limits]`.
    fn service_file(sandbox: &str) -> String {
        BASE.replacen("[limits]", &format!("[sandbox]\n{sandbox}\n\n[limits]"), 1)
    }

    fn load(sandbox: &str) -> crate::ServiceConfig {
        crate::parse(
            Path::new("/home/u/.local/service.toml"),
            &service_file(sandbox),
        )
        .expect("the file loads despite its [sandbox] section")
    }

    #[test]
    fn t12_valid_sandbox_section_parses_and_round_trips() {
        let config = load(
            "read = [\"~/work/shared\", \"/opt/data\"]\ncpus = 4\nmemory_mib = 8192\ndisk_mib = 40960\nnetwork = \"list\"\nnames = [\"api.example.com\"]\nports = [443]",
        );
        let settings = config.sandbox().expect("valid sandbox settings");
        assert_eq!(settings.read, vec!["~/work/shared", "/opt/data"]);
        assert_eq!(settings.cpus, 4);
        assert_eq!(settings.memory_mib, 8192);
        assert_eq!(settings.disk_mib, 40960);
        assert_eq!(settings.network, SandboxNetwork::List);
        assert_eq!(settings.names, vec!["api.example.com"]);
        assert_eq!(settings.ports, vec![443]);

        let rendered = config.to_toml();
        assert!(rendered.contains("[sandbox]"), "{rendered}");
        let reloaded = crate::parse(Path::new("/home/u/.local/service.toml"), &rendered)
            .expect("the rendering loads");
        assert_eq!(reloaded, config);
    }

    #[test]
    fn t13_invalid_sandbox_values_load_and_name_the_offending_key() {
        for (sandbox, key) in [
            ("netwrok = \"list\"", "netwrok"),
            ("network = \"open\"", "network"),
            ("read = [\"work/shared\"]", "read"),
            ("read = [\"~user/foo\"]", "read"),
            ("cpus = 0", "cpus"),
            ("cpus = \"two\"", "cpus"),
            ("ports = [0]", "ports"),
            // A list of names narrows the network, so it needs one to narrow.
            ("names = [\"api.example.com\"]", "names"),
            (
                "network = \"public\"\nnames = [\"api.example.com\"]",
                "names",
            ),
        ] {
            let config = load(sandbox);
            let error = config
                .sandbox()
                .expect_err("an invalid [sandbox] reports its key");
            assert_eq!(error.key, key);
            assert!(config.unknown_keys().is_empty(), "{key}: no double report");
        }

        // An empty list narrows nothing and is accepted either way.
        let empty = load("names = []");
        assert!(empty.sandbox().is_ok(), "an empty `names` is no list");

        // The table parser names the same key when it is called directly.
        let unknown = parse("netwrok = \"list\"").expect_err("unknown key rejected");
        assert_eq!(unknown.key, "netwrok");
        assert!(unknown.to_string().contains("netwrok"));
    }

    /// T15: a rejected `[sandbox]` section survives a rewrite, so that the
    /// network the owner closed does not reopen on the next load.
    #[test]
    fn t15_a_rejected_sandbox_section_survives_a_rewrite() {
        for (sandbox, key) in [
            ("network = \"open\"", "network"),
            ("netwrok = \"list\"", "netwrok"),
            ("names = [\"api.example.com\"]", "names"),
            ("read = [\"work/shared\"]", "read"),
        ] {
            let config = load(sandbox);
            assert_eq!(
                config.sandbox().expect_err("rejected").key,
                key,
                "{sandbox}"
            );
            let rendered = config.to_toml();
            assert!(rendered.contains("[sandbox]"), "{key}: {rendered}");

            let reloaded = crate::parse(Path::new("/home/u/.local/service.toml"), &rendered)
                .expect("the rendering loads");
            let error = reloaded
                .sandbox()
                .expect_err("the rejection is still there");
            assert_eq!(error.key, key, "{sandbox}: {rendered}");

            // The other rewrites of a live file keep it as well.
            let moved = config
                .with_active_version("0.31.7")
                .expect("the version is valid");
            let rendered = moved.to_toml();
            let reloaded = crate::parse(Path::new("/home/u/.local/service.toml"), &rendered)
                .expect("the rendering loads");
            assert_eq!(
                reloaded.sandbox().expect_err("rejected").key,
                key,
                "{sandbox}: {rendered}"
            );
        }
    }

    #[test]
    fn t14_missing_section_returns_defaults_and_omits_serialization() {
        let settings = parse_sandbox_table(None).expect("defaults");
        assert_eq!(settings.cpus, DEFAULT_SANDBOX_CPUS);
        assert_eq!(settings.memory_mib, DEFAULT_SANDBOX_MEMORY_MIB);
        assert_eq!(settings.disk_mib, DEFAULT_SANDBOX_DISK_MIB);
        assert_eq!(settings.network, SandboxNetwork::Public);
        assert!(settings.read.is_empty());
        assert!(settings.names.is_empty());
        assert_eq!(settings.ports, DEFAULT_SANDBOX_PORTS.to_vec());
        assert_eq!(to_raw_table(&settings), None);

        let config = load("");
        let loaded = config.sandbox().expect("the empty table gives defaults");
        assert_eq!(*loaded, SandboxSettings::default());
        assert!(!config.to_toml().contains("[sandbox]"));
    }
}
