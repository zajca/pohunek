//! The optional `[inventory]` table of `service.toml`: its on-disk shape and
//! validation.

use serde::{Deserialize, Serialize};

use crate::{
    millis, validate_duration, ConfigError, InventoryProbe, DEFAULT_INVENTORY_PROBE,
    MAX_PROBE_CACHE_ENTRIES, MAX_PROBE_PARALLELISM, MIN_PROBE_CACHE_ENTRIES, MIN_PROBE_PARALLELISM,
};

/// On-disk `[inventory]` table in milliseconds.
///
/// Every key is optional: a file that lacks one means its default, and the
/// writer omits a key that equals its default, so a file written without a
/// deliberate setting stays readable by a release that predates the table.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_field_names,
    reason = "the keys are the four probe settings"
)]
pub(crate) struct RawInventory {
    #[serde(
        default = "default_probe_cache_ttl_ms",
        skip_serializing_if = "is_default_probe_cache_ttl_ms"
    )]
    pub(crate) probe_cache_ttl_ms: u64,
    #[serde(
        default = "default_probe_failure_ttl_ms",
        skip_serializing_if = "is_default_probe_failure_ttl_ms"
    )]
    pub(crate) probe_failure_ttl_ms: u64,
    #[serde(
        default = "default_probe_cache_max_entries",
        skip_serializing_if = "is_default_probe_cache_max_entries"
    )]
    pub(crate) probe_cache_max_entries: u32,
    #[serde(
        default = "default_probe_parallelism",
        skip_serializing_if = "is_default_probe_parallelism"
    )]
    pub(crate) probe_parallelism: u32,
}

impl RawInventory {
    /// Whether every key equals its default, so the whole table is omitted.
    pub(crate) fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// A value of every key, none at its default, used only to derive the set
    /// of known keys.
    pub(crate) fn known_keys_sample() -> Self {
        Self {
            probe_cache_ttl_ms: default_probe_cache_ttl_ms() + 1,
            probe_failure_ttl_ms: default_probe_failure_ttl_ms() + 1,
            probe_cache_max_entries: default_probe_cache_max_entries() + 1,
            probe_parallelism: default_probe_parallelism() + 1,
        }
    }
}

impl Default for RawInventory {
    fn default() -> Self {
        Self::from(DEFAULT_INVENTORY_PROBE)
    }
}

impl From<InventoryProbe> for RawInventory {
    fn from(probe: InventoryProbe) -> Self {
        Self {
            probe_cache_ttl_ms: millis(probe.cache_ttl),
            probe_failure_ttl_ms: millis(probe.failure_ttl),
            probe_cache_max_entries: probe.cache_max_entries,
            probe_parallelism: probe.parallelism,
        }
    }
}

fn default_probe_cache_ttl_ms() -> u64 {
    millis(DEFAULT_INVENTORY_PROBE.cache_ttl)
}

fn default_probe_failure_ttl_ms() -> u64 {
    millis(DEFAULT_INVENTORY_PROBE.failure_ttl)
}

fn default_probe_cache_max_entries() -> u32 {
    DEFAULT_INVENTORY_PROBE.cache_max_entries
}

fn default_probe_parallelism() -> u32 {
    DEFAULT_INVENTORY_PROBE.parallelism
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes the field by reference"
)]
fn is_default_probe_cache_ttl_ms(value: &u64) -> bool {
    *value == default_probe_cache_ttl_ms()
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes the field by reference"
)]
fn is_default_probe_failure_ttl_ms(value: &u64) -> bool {
    *value == default_probe_failure_ttl_ms()
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes the field by reference"
)]
fn is_default_probe_cache_max_entries(value: &u32) -> bool {
    *value == default_probe_cache_max_entries()
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes the field by reference"
)]
fn is_default_probe_parallelism(value: &u32) -> bool {
    *value == default_probe_parallelism()
}

/// Validates each `[inventory]` bound.
pub(crate) fn validate_inventory_probe(probe: InventoryProbe) -> Result<(), ConfigError> {
    validate_duration("inventory.probe_cache_ttl_ms", probe.cache_ttl)?;
    validate_duration("inventory.probe_failure_ttl_ms", probe.failure_ttl)?;
    if !(MIN_PROBE_CACHE_ENTRIES..=MAX_PROBE_CACHE_ENTRIES).contains(&probe.cache_max_entries) {
        return Err(ConfigError::OutOfRange {
            key: "inventory.probe_cache_max_entries",
            value: u64::from(probe.cache_max_entries),
            min: u64::from(MIN_PROBE_CACHE_ENTRIES),
            max: u64::from(MAX_PROBE_CACHE_ENTRIES),
        });
    }
    if !(MIN_PROBE_PARALLELISM..=MAX_PROBE_PARALLELISM).contains(&probe.parallelism) {
        return Err(ConfigError::OutOfRange {
            key: "inventory.probe_parallelism",
            value: u64::from(probe.parallelism),
            min: u64::from(MIN_PROBE_PARALLELISM),
            max: u64::from(MAX_PROBE_PARALLELISM),
        });
    }
    Ok(())
}
