//! The `[attach]` table of `service.toml`: which role a client asks for when it
//! attaches to a session for the first time.
//!
//! The table is optional and the writer omits it while the policy equals the
//! default, so a previous release reads a file an operator did not change. Only
//! a single-owner policy exists: `shared` is refused, because the daemon keeps
//! one owner per session.

// Rust guideline compliant 2026-12-14

use pohunek_service_config::{AttachOwnershipPolicy, ConfigError, DEFAULT_ATTACH_OWNERSHIP};

use crate::support::{replace, Fixture, GOLDEN};

/// `GOLDEN` with `table` (a complete table with its header) before `[limits]`.
fn with_table(table: &str) -> String {
    replace(GOLDEN, "[limits]", &format!("{table}\n\n[limits]"))
}

/// A file without the table attaches `last_wins`, and a rewrite still writes no
/// table: the file of an operator who never set the key stays unchanged.
#[test]
fn a_file_without_the_attach_table_attaches_last_wins() {
    let fixture = Fixture::new();
    let loaded = fixture.load(GOLDEN).expect("load the golden file");

    assert_eq!(loaded.attach_ownership(), AttachOwnershipPolicy::LastWins);
    assert_eq!(loaded.attach_ownership(), DEFAULT_ATTACH_OWNERSHIP);
    assert!(
        loaded.unknown_keys().is_empty(),
        "{:?}",
        loaded.unknown_keys()
    );

    let rendered = loaded.to_toml();
    assert!(!rendered.contains("[attach]"), "{rendered}");
    assert_eq!(fixture.load(&rendered).expect("reload"), loaded);
}

/// `sticky` loads as a known key, keeps the single owner and round-trips.
#[test]
fn sticky_attaches_load_as_a_known_key_and_round_trip() {
    let fixture = Fixture::new();
    let loaded = fixture
        .load(&with_table("[attach]\nownership = \"sticky\""))
        .expect("load an attach table");

    assert_eq!(loaded.attach_ownership(), AttachOwnershipPolicy::Sticky);
    assert!(
        loaded.unknown_keys().is_empty(),
        "the table and its key are known: {:?}",
        loaded.unknown_keys()
    );

    let rendered = loaded.to_toml();
    assert!(rendered.contains("[attach]"), "{rendered}");
    assert!(rendered.contains("ownership = \"sticky\""), "{rendered}");
    assert_eq!(fixture.load(&rendered).expect("reload"), loaded);

    let back = fixture.load(&rendered).expect("reload");
    assert_eq!(
        back.to_spec().attach_ownership,
        AttachOwnershipPolicy::Sticky
    );
}

/// `shared` and every other value outside the documented set are refused by
/// name, before the daemon could run two owners of one session.
#[test]
fn a_multi_owner_or_unknown_policy_is_refused_by_name() {
    let fixture = Fixture::new();
    for value in ["shared", "newest", "last-wins", "LAST_WINS"] {
        let message = match fixture.load(&with_table(&format!("[attach]\nownership = \"{value}\"")))
        {
            Err(ConfigError::Parse { message, .. }) => message,
            other => panic!("{value}: expected a parse error, got {other:?}"),
        };
        assert!(message.contains(value), "{value}: {message}");
        assert!(message.contains("last_wins"), "{value}: {message}");
        assert!(message.contains("sticky"), "{value}: {message}");
    }
}

/// A typo in the table is reported with its path and line instead of being
/// dropped, and the known key next to it still applies.
#[test]
fn an_unknown_attach_key_is_reported_with_its_line() {
    let fixture = Fixture::new();
    let text = with_table("[attach]\nownership = \"sticky\"\nsticky_ms = 5");
    let loaded = fixture.load(&text).expect("an unknown key loads");

    let reported: Vec<(&str, usize)> = loaded
        .unknown_keys()
        .iter()
        .map(|key| (key.path.as_str(), key.line))
        .collect();
    let line = text
        .lines()
        .position(|line| line.starts_with("sticky_ms"))
        .expect("key line")
        + 1;
    assert_eq!(reported, [("attach.sticky_ms", line)]);
    assert_eq!(loaded.attach_ownership(), AttachOwnershipPolicy::Sticky);
}
