//! The `[memory_bounds]` and `[memory_watch]` tables of `service.toml`, driven
//! through the load and render boundary the CLI and the daemon use.

// Rust guideline compliant 2026-12-10

use std::time::Duration;

use pohunek_service_config::{ConfigError, MemoryBound, DEFAULT_MEMORY_WATCH};

use crate::service_config::{replace, Fixture, GOLDEN};

/// Appends `table` (a complete table with its header) to the golden file, before `[limits]`.
fn with_table(table: &str) -> String {
    replace(GOLDEN, "[limits]", &format!("{table}\n\n[limits]"))
}

/// A file without the memory tables means no bounds and the watcher defaults,
/// and a rewrite writes neither table.
#[test]
fn a_file_without_memory_tables_loads_no_bounds_and_rewrites_unchanged() {
    let fixture = Fixture::new();
    let loaded = fixture.load(GOLDEN).expect("load the golden file");
    assert!(loaded.memory_bounds().is_empty());
    assert_eq!(loaded.memory_watch(), DEFAULT_MEMORY_WATCH);
    let rendered = loaded.to_toml();
    assert!(!rendered.contains("memory_"), "{rendered}");
    assert_eq!(fixture.load(&rendered).expect("reload"), loaded);
}

/// `[memory_bounds]` loads typed bounds, is a known table, and is written back
/// in canonical form (`12288M` becomes `12G`; a percentage stays one).
#[test]
fn memory_bounds_load_as_known_keys_and_round_trip_canonically() {
    const GIB: u64 = 1024 * 1024 * 1024;
    let fixture = Fixture::new();
    let loaded = fixture
        .load(&with_table(
            "[memory_bounds]\nsession_max = \"12288M\"\nsession_high = \"8G\"\nslice_max = \"90%\"\nsession_swap_max = \"4294967296\"",
        ))
        .expect("load memory bounds");
    let bounds = loaded.memory_bounds();
    assert_eq!(bounds.session_max, Some(MemoryBound::Bytes(12 * GIB)));
    assert_eq!(bounds.session_high, Some(MemoryBound::Bytes(8 * GIB)));
    assert_eq!(bounds.slice_max, Some(MemoryBound::Percent(90)));
    assert_eq!(bounds.session_swap_max, Some(MemoryBound::Bytes(4 * GIB)));
    assert_eq!(bounds.slice_high, None);
    assert!(
        loaded.unknown_keys().is_empty(),
        "{:?}",
        loaded.unknown_keys()
    );
    let rendered = loaded.to_toml();
    assert!(rendered.contains("session_max = \"12G\""), "{rendered}");
    assert!(rendered.contains("slice_max = \"90%\""), "{rendered}");
    assert!(!rendered.contains("slice_high"), "{rendered}");
    assert_eq!(fixture.load(&rendered).expect("reload"), loaded);
    assert_eq!(
        bounds.slice_max.expect("slice_max").resolve(200 * GIB),
        180 * GIB
    );
}

/// A `*_high` above its `*_max` and a session bound above the slice bound are
/// refused with the offending key named.
#[test]
fn contradicting_memory_bounds_are_refused_by_key() {
    let fixture = Fixture::new();
    for (table, key, limit) in [
        (
            "session_high = \"16G\"\nsession_max = \"12G\"",
            "memory_bounds.session_high",
            "memory_bounds.session_max",
        ),
        (
            "slice_high = \"90%\"\nslice_max = \"50%\"",
            "memory_bounds.slice_high",
            "memory_bounds.slice_max",
        ),
        (
            "session_max = \"48G\"\nslice_max = \"12G\"",
            "memory_bounds.session_max",
            "memory_bounds.slice_max",
        ),
    ] {
        match fixture.load(&with_table(&format!("[memory_bounds]\n{table}"))) {
            Err(ConfigError::InconsistentMemorySettings {
                key: rejected,
                limit: against,
            }) => assert_eq!((rejected, against), (key, limit), "{table}"),
            other => panic!("{table}: {other:?}"),
        }
    }
    fixture
        .load(&with_table(
            "[memory_bounds]\nsession_high = \"12G\"\nsession_max = \"12G\"\nslice_max = \"90%\"",
        ))
        .expect("equal high and max, and a percentage next to bytes, are accepted");
}

/// A bound below the minimum, a percentage outside `1..=100` and an
/// unparsable value are refused with the key named and the value not echoed; a
/// swap bound may be zero.
#[test]
fn malformed_memory_bounds_are_refused_without_echoing_the_value() {
    let fixture = Fixture::new();
    for value in [
        "1M", "255M", "0", "0%", "101%", "12 G", "-1G", "ten", "12g", "",
    ] {
        let error = fixture
            .load(&with_table(&format!(
                "[memory_bounds]\nsession_max = \"{value}\""
            )))
            .expect_err(value);
        let message = error.to_string();
        assert!(
            message.contains("memory_bounds.session_max"),
            "{value}: {message}"
        );
    }
    let secret = fixture
        .load(&with_table(
            "[memory_bounds]\nsession_max = \"hunter2-sentinel\"",
        ))
        .expect_err("a non-numeric value");
    assert!(!secret.to_string().contains("hunter2-sentinel"), "{secret}");
    assert!(
        !format!("{secret:?}").contains("hunter2-sentinel"),
        "{secret:?}"
    );
    let overflow = fixture
        .load(&with_table(
            "[memory_bounds]\nsession_max = \"99999999999999999T\"",
        ))
        .expect_err("a byte count that overflows u64");
    assert!(
        matches!(overflow, ConfigError::InvalidMemoryBound { .. }),
        "{overflow:?}"
    );
    let no_swap = fixture
        .load(&with_table("[memory_bounds]\nsession_swap_max = \"0\""))
        .expect("a zero swap bound forbids swap");
    assert_eq!(
        no_swap.memory_bounds().session_swap_max,
        Some(MemoryBound::Bytes(0))
    );
}

/// `[memory_watch]` keys are optional, known, bounded, and only a value that
/// differs from its default is written back.
#[test]
fn memory_watch_keys_default_validate_and_round_trip() {
    let fixture = Fixture::new();
    let loaded = fixture
        .load(&with_table(
            "[memory_watch]\nenabled = false\nsample_interval_ms = 60000\navailable_warn_percent = 20",
        ))
        .expect("load memory watch keys");
    let watch = loaded.memory_watch();
    assert!(!watch.enabled);
    assert_eq!(watch.sample_interval, Duration::from_secs(60));
    assert_eq!(watch.available_warn_percent, 20);
    assert_eq!(
        watch.available_critical_percent,
        DEFAULT_MEMORY_WATCH.available_critical_percent
    );
    assert!(
        loaded.unknown_keys().is_empty(),
        "{:?}",
        loaded.unknown_keys()
    );
    let rendered = loaded.to_toml();
    assert!(rendered.contains("enabled = false"), "{rendered}");
    assert!(
        rendered.contains("available_warn_percent = 20"),
        "{rendered}"
    );
    assert!(!rendered.contains("top_sessions"), "{rendered}");
    assert_eq!(fixture.load(&rendered).expect("reload"), loaded);

    for (line, key) in [
        (
            "sample_interval_ms = 4999",
            "memory_watch.sample_interval_ms",
        ),
        (
            "sample_interval_ms = 600001",
            "memory_watch.sample_interval_ms",
        ),
        (
            "available_warn_percent = 0",
            "memory_watch.available_warn_percent",
        ),
        ("top_sessions = 11", "memory_watch.top_sessions"),
        ("confirm_samples = 0", "memory_watch.confirm_samples"),
        (
            "clear_margin_percent = 51",
            "memory_watch.clear_margin_percent",
        ),
    ] {
        match fixture.load(&with_table(&format!("[memory_watch]\n{line}"))) {
            Err(ConfigError::OutOfRange { key: rejected, .. }) => {
                assert_eq!(rejected, key, "{line}");
            }
            other => panic!("{line}: {other:?}"),
        }
    }
    for (line, key) in [
        (
            "available_critical_percent = 15",
            "memory_watch.available_critical_percent",
        ),
        (
            "swap_free_warn_percent = 5",
            "memory_watch.swap_free_critical_percent",
        ),
        (
            "available_warn_percent = 98",
            "memory_watch.available_warn_percent",
        ),
        (
            "psi_full_avg60_critical_percent = 5",
            "memory_watch.psi_full_avg60_critical_percent",
        ),
        (
            "psi_some_avg60_warn_percent = 3",
            "memory_watch.psi_some_avg60_warn_percent",
        ),
        (
            "clear_margin_percent = 10",
            "memory_watch.psi_full_avg60_critical_percent",
        ),
    ] {
        match fixture.load(&with_table(&format!("[memory_watch]\n{line}"))) {
            Err(ConfigError::InconsistentMemorySettings { key: rejected, .. }) => {
                assert_eq!(rejected, key, "{line}");
            }
            other => panic!("{line}: {other:?}"),
        }
    }
}
