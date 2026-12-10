//! Notes about overlays that failed while a host name still resolved.
//!
//! An unqualified host name is sent to every configured overlay and a unique
//! healthy answer wins. When one overlay failed meanwhile, that answer may name
//! a different peer than the failed overlay would have, so the caller is told.
//! The library only records the notes; the process that owns the terminal
//! decides how to show them.

// Rust guideline compliant 2026-12-10

use std::cell::RefCell;
use std::future::Future;

use overlay::{HostTarget, OverlayFailure, OverlayRegistry, RegistryError};

tokio::task_local! {
    /// Notes of the innermost [`collect_resolution_notes`] scope of this task.
    static NOTES: RefCell<Vec<String>>;
}

/// Records one note per failed overlay for `host` in the enclosing collection
/// scope. A note already recorded is not recorded again, because one command
/// resolves a name more than once. Outside a scope nothing is recorded.
pub(crate) fn record(host: &str, failures: &[OverlayFailure]) {
    // Without a scope nobody asked for notes, so the access error is dropped.
    let _outside_scope = NOTES.try_with(|notes| {
        let mut notes = notes.borrow_mut();
        for failure in failures {
            let message = crate::error::overlay_error_to_protocol(&failure.error).msg;
            let note = format!(
                "overlay {} is unavailable ({message}); host '{host}' was resolved on the \
                 other configured overlays only",
                failure.overlay
            );
            if !notes.contains(&note) {
                notes.push(note);
            }
        }
    });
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

/// Runs `future` and returns its output with the notes left by every host it
/// resolved on this task, in the order they were first recorded.
///
/// A host resolved through [`crate::connect_raw`] and the other connection
/// functions can leave a note. Work spawned onto another task is not
/// collected, and a process that never opens a scope keeps no notes.
pub async fn collect_resolution_notes<F: Future>(future: F) -> (F::Output, Vec<String>) {
    NOTES
        .scope(RefCell::new(Vec::new()), async {
            let output = future.await;
            let notes = NOTES.with(|notes| std::mem::take(&mut *notes.borrow_mut()));
            (output, notes)
        })
        .await
}
