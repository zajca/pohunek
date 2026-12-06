//! The SSH host policy: an allowlist of options that cannot influence which host
//! key the `ssh` client trusts, and the fixed prefix that pins the two decisive
//! keys.
//!
//! A denylist cannot hold this line. `KnownHostsCommand` with the `%K` token
//! makes ssh accept whatever key the server offers, so a list of forbidden names
//! would have had to know that key in advance, and the next OpenSSH release adds
//! another. The policy is therefore built the other way round: a key is usable
//! only when it is on `ADMITTED_OPTION_KEYS`, and the tests below pin both
//! directions of that list.

// Rust guideline compliant 2026-11-30

#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use pohunek_client::{ClientError, HostConfig, SshHost, ADMITTED_OPTION_KEYS};

/// Owner-private directory mode the configuration tree requires.
const PRIVATE_DIR_MODE: u32 = 0o700;

/// Owner-only file mode of `hosts.toml`.
const PRIVATE_FILE_MODE: u32 = 0o600;

/// Keys that select, replace, discard or pre-accept a host key. None of them may
/// be admitted, whatever the entry says, and there is no opt-in that admits one.
const TRUST_KEYS: &[&str] = &[
    "BatchMode",
    "StrictHostKeyChecking",
    "UserKnownHostsFile",
    "GlobalKnownHostsFile",
    "KnownHostsCommand",
    "HostKeyAlias",
    "RevokedHostKeys",
    "VerifyHostKeyDNS",
    "CheckHostIP",
    "UpdateHostKeys",
    "HostKeyAlgorithms",
    "HostCertificate",
    "ProxyCommand",
    "ProxyJump",
];

/// Keys the transport derives itself and always sends first, so an entry value
/// would load and then be shadowed by OpenSSH's first-value rule. They are
/// refused like a trust key: a setting that cannot take effect must not be
/// accepted silently.
const DERIVED_KEYS: &[&str] = &["ConnectTimeout", "connecttimeout"];

fn route(options: &[String]) -> Result<SshHost, ClientError> {
    SshHost::new("box", "box.example.net").and_then(|host| host.with_options(options))
}

/// Write `hosts.toml` into an owner-private configuration directory below
/// `root` and return that directory.
fn write_configuration(root: &Path, body: &str) -> PathBuf {
    let config_dir = root.join("config");
    fs::create_dir_all(&config_dir).expect("create the config directory");
    fs::set_permissions(&config_dir, fs::Permissions::from_mode(PRIVATE_DIR_MODE))
        .expect("make the config directory owner-private");
    let path = config_dir.join("hosts.toml");
    pohunek_test_support::fs::write_file(&path, body).expect("write hosts.toml");
    fs::set_permissions(&path, fs::Permissions::from_mode(PRIVATE_FILE_MODE))
        .expect("make hosts.toml owner-private");
    config_dir
}

fn test_root() -> PathBuf {
    pohunek_test_support::tempdir_with_prefix("pohunek-ssh-policy-")
        .expect("private test root")
        .keep()
}

/// Every key that can decide what the client trusts is refused, and the refusal
/// names the key so an owner can act on it.
#[test]
fn every_trust_key_is_refused_by_name() {
    for key in TRUST_KEYS {
        let error = route(&[format!("{key}=yes")])
            .err()
            .unwrap_or_else(|| panic!("{key} is refused"));
        match error {
            ClientError::SshOptionNotAllowed { host, option } => {
                assert_eq!(host, "box", "{key}");
                assert!(
                    option.eq_ignore_ascii_case(key),
                    "the refusal names {key}: {option}"
                );
            }
            other => panic!("{key} is refused as an unadmitted option, not {other:?}"),
        }
    }
}

/// The refusal does not depend on the value or on the case of the key: OpenSSH
/// reads option keys case-insensitively, so the allowlist does too.
#[test]
fn the_refusal_ignores_the_value_and_the_key_case() {
    for option in [
        "knownhostscommand=/bin/echo %K",
        "KNOWNHOSTSCOMMAND=/bin/true",
        "userknownhostsfile=/work/anything",
        "stricthostkeychecking=yes",
        "batchmode=yes",
    ] {
        let error = route(&[option.to_owned()])
            .err()
            .unwrap_or_else(|| panic!("{option} is refused"));
        assert!(
            matches!(error, ClientError::SshOptionNotAllowed { .. }),
            "{option} is refused as an unadmitted option, not {error:?}"
        );
    }
}

/// A key the transport derives is refused too, so an entry never carries a value
/// that OpenSSH would silently discard.
#[test]
fn every_derived_key_is_refused_by_name() {
    for key in DERIVED_KEYS {
        let error = route(&[format!("{key}=30")])
            .err()
            .unwrap_or_else(|| panic!("{key} is refused"));
        match error {
            ClientError::SshOptionNotAllowed { host, option } => {
                assert_eq!(host, "box", "{key}");
                assert!(
                    option.eq_ignore_ascii_case("connecttimeout"),
                    "the refusal names {key}: {option}"
                );
            }
            other => panic!("{key} is refused as an unadmitted option, not {other:?}"),
        }
    }
}

/// Every admitted key is accepted and carries the reason it is safe, so adding
/// one to the allowlist means writing down why it cannot influence trust.
/// A key the transport emits itself may never be admitted: its value would lose
/// to the derived one without a word.
#[test]
fn every_admitted_key_is_accepted_and_carries_its_reason() {
    for (key, why) in ADMITTED_OPTION_KEYS {
        assert!(
            !why.trim().is_empty(),
            "the allowlist documents why {key} cannot influence host key trust"
        );
        assert!(
            !DERIVED_KEYS
                .iter()
                .any(|derived| derived.eq_ignore_ascii_case(key)),
            "{key} is emitted by the transport, so admitting it would shadow the entry value"
        );
        let host = route(&[format!("{key}=value")])
            .unwrap_or_else(|error| panic!("{key} is admitted: {error:?}"));
        assert_eq!(host.options().len(), 1, "{key} reaches the option list");
    }
}

/// A configuration that names a trust key is refused when the file is read, so
/// the host never reaches the `ssh` command line.
#[test]
fn a_configuration_with_a_trust_key_is_refused_when_it_is_read() {
    let config_dir = write_configuration(
        &test_root(),
        "[[host]]\nname = \"box\"\ntransport = \"ssh\"\nssh_host = \"box.example.net\"\n\
         options = [\"KnownHostsCommand=/bin/echo %H %t %K\"]\n",
    );
    let error = HostConfig::load_from(&config_dir).expect_err("the configuration is refused");
    match error {
        ClientError::SshOptionNotAllowed { host, option } => {
            assert_eq!(host, "box");
            assert!(option.eq_ignore_ascii_case("KnownHostsCommand"), "{option}");
        }
        other => panic!("refused as an unadmitted option, not {other:?}"),
    }
}

/// A configuration with an admitted option loads, and its command line carries
/// the pinned policy first and the admitted option after it.
#[test]
fn a_configuration_with_an_admitted_option_pins_the_policy_first() {
    let config_dir = write_configuration(
        &test_root(),
        "[[host]]\nname = \"box\"\ntransport = \"ssh\"\nssh_host = \"box.example.net\"\n\
         options = [\"ServerAliveInterval=30\"]\n",
    );
    let config = HostConfig::load_from(&config_dir).expect("the configuration loads");
    let host = config.ssh("box").expect("the ssh route");
    let args: Vec<String> = host
        .args(Duration::from_secs(5))
        .into_iter()
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        &args[..6],
        [
            "-T",
            "-o",
            "BatchMode=yes",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
        ],
        "the pinned keys come first: {args:?}"
    );
    assert!(
        args.contains(&"ServerAliveInterval=30".to_owned()),
        "the admitted option follows the prefix: {args:?}"
    );
    for (pinned, count) in [
        ("StrictHostKeyChecking=yes", 1),
        ("BatchMode=yes", 1),
        ("ConnectTimeout=5", 1),
    ] {
        assert_eq!(
            args.iter().filter(|argument| *argument == pinned).count(),
            count,
            "the key {pinned} appears exactly once, so no later value can be read: {args:?}"
        );
    }
}

/// The overlay transport still takes no ssh key, so a transport switch cannot
/// smuggle an option in.
#[test]
fn an_overlay_entry_takes_no_ssh_option() {
    let config_dir = write_configuration(
        &test_root(),
        "[[host]]\nname = \"plain\"\ntransport = \"overlay\"\n\
         options = [\"ServerAliveInterval=30\"]\n",
    );
    let error = HostConfig::load_from(&config_dir).expect_err("the overlay entry is refused");
    assert!(
        matches!(error, ClientError::HostConfiguration { .. }),
        "an overlay entry with ssh keys is a configuration error, not {error:?}"
    );
}
