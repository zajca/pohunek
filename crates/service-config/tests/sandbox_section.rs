//! Regression scenarios for the `[sandbox]` section of `service.toml`.

// Rust guideline compliant 2026-10-14

use std::path::PathBuf;

use pohunek_service_config::{ConfigError, ServiceConfig};

use crate::support::{replace, Fixture, GOLDEN, SCHEMA_SEVEN_GOLDEN};

fn cache_dir() -> PathBuf {
    PathBuf::from("/home/u/.cache/pohunek")
}

/// A schema-7 file with `[sandbox]` is refused on upgrade instead of dropping
/// the section silently, without echoing any value inside it.
#[test]
fn v7_upgrade_refuses_sandbox_section_without_echoing_values() {
    let fixture = Fixture::new();
    let text = replace(
        SCHEMA_SEVEN_GOLDEN,
        "[limits]",
        "[sandbox]\nnetwork = \"list\"\nnames = [\"secret.internal.example\"]\n\n[limits]",
    );
    let expected_line = text
        .lines()
        .position(|line| line == "[sandbox]")
        .expect("sandbox header line")
        + 1;
    let path = fixture.write(&text, 0o600);
    let message = match ServiceConfig::load_upgrade_source(&path, Some(&cache_dir())) {
        Err(ConfigError::Parse { message, .. }) => message,
        other => panic!("expected a parse refusal for schema 7 [sandbox], got {other:?}"),
    };
    assert!(message.contains("sandbox"), "{message}");
    assert!(
        message.contains(&format!("line {expected_line}")),
        "{message}"
    );
    assert!(
        !message.contains("secret.internal.example"),
        "value must not be echoed: {message}"
    );
}

/// A valid schema-7 file without `[sandbox]` still upgrades and keeps unknown
/// keys, matching the schema-7 compatibility rule.
#[test]
fn v7_upgrade_without_sandbox_keeps_other_unknown_keys() {
    let fixture = Fixture::new();
    let text = replace(SCHEMA_SEVEN_GOLDEN, "[sweep]", "[sweep]\nfuture_sweep = 1");
    let path = fixture.write(&text, 0o600);
    let source =
        ServiceConfig::load_upgrade_source(&path, Some(&cache_dir())).expect("schema 7 source");
    assert_eq!(source.source_schema_version, 7);
    let unknown: Vec<&str> = source
        .config
        .unknown_keys()
        .iter()
        .map(|key| key.path.as_str())
        .collect();
    assert_eq!(unknown, vec!["sweep.future_sweep"]);
}

/// Two valid `[sandbox]` sections with identical validated settings compare
/// equal even when written with different key ordering or explicit defaults.
#[test]
fn valid_sandbox_sections_compare_equal_regardless_of_raw_text() {
    let fixture = Fixture::new();
    let first = replace(
        GOLDEN,
        "[limits]",
        "[sandbox]\ncpus = 4\nmemory_mib = 8192\n\n[limits]",
    );
    let second = replace(
        GOLDEN,
        "[limits]",
        "[sandbox]\nmemory_mib = 8192\ncpus = 4\n\n[limits]",
    );
    assert_eq!(
        fixture.load(&first).expect("first loads"),
        fixture.load(&second).expect("second loads"),
    );

    let explicit_defaults = replace(GOLDEN, "[limits]", "[sandbox]\ncpus = 2\n\n[limits]");
    assert_eq!(
        fixture.load(GOLDEN).expect("golden loads"),
        fixture.load(&explicit_defaults).expect("defaults load"),
    );

    let rejected_open = replace(
        GOLDEN,
        "[limits]",
        "[sandbox]\nnetwork = \"open\"\n\n[limits]",
    );
    let rejected_closed = replace(
        GOLDEN,
        "[limits]",
        "[sandbox]\nnetwork = \"closed\"\n\n[limits]",
    );
    assert_ne!(
        fixture.load(&rejected_open).expect("open loads"),
        fixture.load(&rejected_closed).expect("closed loads"),
        "rejected sections keep distinct raw text so rewrites preserve the original table"
    );
}

/// Unknown keys inside `[sandbox]` are escaped and length-bounded in the
/// returned [`SandboxConfigError`] so hostile keys cannot inject terminal
/// escapes or flood a log line.
#[test]
fn unknown_sandbox_keys_are_escaped_and_bounded() {
    let fixture = Fixture::new();
    let control_key = "\"\\u001b[31mevil\" = \"x\"";
    let text = replace(
        GOLDEN,
        "[limits]",
        &format!("[sandbox]\n{control_key}\n\n[limits]"),
    );
    let loaded = fixture.load(&text).expect("invalid [sandbox] still loads");
    let error = loaded.sandbox().expect_err("unknown key rejected");
    assert!(!error.key().contains('\u{1b}'), "{:?}", error.key());
    assert!(error.key().contains("\\u{1b}"), "{:?}", error.key());
    assert!(!error.to_string().contains('\u{1b}'), "{error}");

    let long_key = "k".repeat(300);
    let long_text = replace(
        GOLDEN,
        "[limits]",
        &format!("[sandbox]\n{long_key} = 1\n\n[limits]"),
    );
    let loaded = fixture
        .load(&long_text)
        .expect("invalid long [sandbox] key still loads");
    let error = loaded.sandbox().expect_err("long unknown key rejected");
    assert!(error.key().ends_with("..."), "{:?}", error.key());
    assert!(error.key().len() <= 131, "len={}", error.key().len());
}
