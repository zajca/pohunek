//! Notes about overlays that failed while a host name still resolved.
//!
//! An unqualified host name is sent to every configured overlay and a unique
//! healthy answer wins. When one overlay failed meanwhile, that answer may name
//! a different peer than the failed overlay would have, so the caller is told.
//! The library only records the notes; the process that owns the terminal
//! decides how to show them.

// Rust guideline compliant 2026-12-10

use std::sync::{Mutex, PoisonError};

use overlay::{HostTarget, OverlayFailure, OverlayRegistry, RegistryError};

/// Notes recorded by this process, in the order they were first recorded.
static NOTES: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Records one note per failed overlay for `host`. A note already recorded is
/// not recorded again, because one command resolves a name more than once.
pub(crate) fn record(host: &str, failures: &[OverlayFailure]) {
    let mut notes = NOTES.lock().unwrap_or_else(PoisonError::into_inner);
    for failure in failures {
        let message = crate::error::overlay_error_to_protocol(&failure.error).msg;
        let note = format!(
            "overlay {} is unavailable ({message}); host '{host}' was resolved on the other \
             configured overlays only",
            failure.overlay
        );
        if !notes.contains(&note) {
            notes.push(note);
        }
    }
}

/// [`OverlayRegistry::resolve_host`] that records the failed overlays it
/// resolved around.
pub(crate) async fn resolve_host(
    registry: &OverlayRegistry,
    host: &str,
) -> Result<overlay::OverlayRoute, RegistryError> {
    let (route, failures) = registry.resolve_host_noted(host).await?;
    record(host, &failures);
    Ok(route)
}

/// [`OverlayRegistry::resolve_target`] that records the failed overlays it
/// resolved around.
pub(crate) async fn resolve_target(
    registry: &OverlayRegistry,
    host: &str,
) -> Result<HostTarget, RegistryError> {
    let (target, failures) = registry.resolve_target_noted(host).await?;
    record(host, &failures);
    Ok(target)
}

/// Takes the notes recorded so far, leaving none behind.
///
/// A host resolved through [`crate::connect_raw`] and the other connection
/// functions can leave a note; a caller that prints diagnostics calls this
/// once its command is done.
#[must_use]
pub fn take_resolution_notes() -> Vec<String> {
    std::mem::take(&mut *NOTES.lock().unwrap_or_else(PoisonError::into_inner))
}
