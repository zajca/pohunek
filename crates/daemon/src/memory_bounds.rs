//! Resolves the `[memory_bounds]` table of `service.toml` into byte limits.
//!
//! A bound is bytes or a percentage of physical memory; the daemon resolves a
//! percentage against `MemTotal` when it starts, so the limits it applies and
//! the ones `doctor` compares are always bytes. A configured bound that cannot
//! be applied is a startup failure, never a silent skip.

use pohunek_platform::supervisor::MemoryLimits;
use pohunek_service_config::{MemoryBound, MemoryBounds, MIN_MEMORY_BOUND_BYTES};

// Rust guideline compliant 2026-12-10

/// The byte limits `[memory_bounds]` resolves to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedMemoryBounds {
    /// Bounds of each new worker generation unit.
    pub session: MemoryLimits,
    /// Bounds of the sessions slice.
    pub slice: MemoryLimits,
}

/// A configured memory bound cannot be applied.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum MemoryBoundsError {
    /// A percentage was configured but the physical memory is unknown.
    #[error("memory_bounds names a percentage of physical memory, which could not be read: {0}")]
    TotalMemoryUnknown(#[source] pohunek_platform::memory::Error),
    /// A percentage resolves to fewer bytes than a session can run in.
    #[error(
        "memory_bounds.{key} resolves to {bytes} bytes, below the {} byte minimum; \
         raise the percentage",
        MIN_MEMORY_BOUND_BYTES
    )]
    BelowMinimum {
        /// The bound's key.
        key: &'static str,
        /// The resolved byte count.
        bytes: u64,
    },
    /// The resolved bounds contradict each other.
    #[error("memory_bounds resolve to inconsistent limits: {0}")]
    Inconsistent(String),
}

/// Resolves `bounds`, reading the physical memory with `total_memory` only
/// when a percentage needs it.
///
/// # Errors
///
/// Returns [`MemoryBoundsError`] when the physical memory is needed and
/// unknown, when a percentage resolves below the minimum bound, or when the
/// resolved session bounds exceed the slice bounds or a high bound exceeds its
/// maximum.
pub fn resolve_memory_bounds(
    bounds: MemoryBounds,
    total_memory: impl FnOnce() -> Result<u64, pohunek_platform::memory::Error>,
) -> Result<ResolvedMemoryBounds, MemoryBoundsError> {
    let entries = [
        ("session_high", bounds.session_high),
        ("session_max", bounds.session_max),
        ("session_swap_max", bounds.session_swap_max),
        ("slice_high", bounds.slice_high),
        ("slice_max", bounds.slice_max),
        ("slice_swap_max", bounds.slice_swap_max),
    ];
    let needs_total = entries
        .iter()
        .any(|(_, bound)| matches!(bound, Some(MemoryBound::Percent(_))));
    let total = if needs_total {
        total_memory().map_err(MemoryBoundsError::TotalMemoryUnknown)?
    } else {
        0
    };
    let resolve = |key: &'static str, bound: Option<MemoryBound>| match bound {
        None => Ok(None),
        Some(bound) => {
            let bytes = bound.resolve(total);
            if bytes < MIN_MEMORY_BOUND_BYTES {
                return Err(MemoryBoundsError::BelowMinimum { key, bytes });
            }
            Ok(Some(bytes))
        }
    };
    let resolved = ResolvedMemoryBounds {
        session: MemoryLimits {
            high: resolve("session_high", bounds.session_high)?,
            max: resolve("session_max", bounds.session_max)?,
            swap_max: resolve_swap(bounds.session_swap_max, total),
        },
        slice: MemoryLimits {
            high: resolve("slice_high", bounds.slice_high)?,
            max: resolve("slice_max", bounds.slice_max)?,
            swap_max: resolve_swap(bounds.slice_swap_max, total),
        },
    };
    for limits in [resolved.session, resolved.slice] {
        limits
            .validate()
            .map_err(|error| MemoryBoundsError::Inconsistent(error.to_string()))?;
    }
    if let (Some(session), Some(slice)) = (resolved.session.max, resolved.slice.max) {
        if session > slice {
            return Err(MemoryBoundsError::Inconsistent(format!(
                "session_max {session} exceeds slice_max {slice}"
            )));
        }
    }
    Ok(resolved)
}

/// Resolves a swap bound, which has no minimum: a small value only limits swap.
fn resolve_swap(bound: Option<MemoryBound>, total: u64) -> Option<u64> {
    bound.map(|bound| bound.resolve(total))
}
