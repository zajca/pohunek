//! Test-only read fault injection for [`HeadlessTerminal`](crate::HeadlessTerminal).
//!
//! No safe input makes a libghostty read fail: every read the seam issues is
//! in bounds, and only an allocation or I/O class failure inside the library
//! takes the error path. This module arms such a failure on the calling
//! thread so a scenario can drive the seam's error handling. It exists only
//! with the `fault-injection` feature, which production builds never enable.
//!
//! The state is thread-local: a test arms it on its own thread, and the
//! tracker under test runs on that same thread.

use std::cell::Cell;

use crate::ffi;
use crate::ghostty::GhosttyError;

thread_local! {
    /// Reads still allowed before every read fails, or `None` when disarmed.
    static READS_BEFORE_FAULT: Cell<Option<u32>> = const { Cell::new(None) };
}

/// Makes every terminal read on this thread fail after `allowed` more
/// successful reads, until [`clear_read_fault`] disarms it.
pub fn fail_reads_after(allowed: u32) {
    READS_BEFORE_FAULT.with(|cell| cell.set(Some(allowed)));
}

/// Disarms the read fault on this thread.
pub fn clear_read_fault() {
    READS_BEFORE_FAULT.with(|cell| cell.set(None));
}

/// Counts one read and returns the injected error once the allowance is spent.
pub(crate) fn injected_read_fault(operation: &'static str) -> Result<(), GhosttyError> {
    READS_BEFORE_FAULT.with(|cell| match cell.get() {
        Some(0) => Err(GhosttyError {
            operation,
            code: ffi::OUT_OF_MEMORY,
            name: "OUT_OF_MEMORY",
        }),
        Some(remaining) => {
            cell.set(Some(remaining - 1));
            Ok(())
        }
        None => Ok(()),
    })
}
