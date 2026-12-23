//! Whether the host's kernel is one a published KVM escape still works on.
//!
//! A sandbox relies on the host's KVM, so `sandbox.status` says when the
//! kernel's version is below the upstream fixes. A distribution can carry a fix
//! under an older version, which the version cannot tell, so it is a warning
//! and refuses nothing.

// Rust guideline compliant 2026-12-23

use std::fs;
use std::path::Path;

/// Where Linux says which kernel runs, below the host's root.
const RELEASE: &str = "proc/sys/kernel/osrelease";
/// The advisories: escapes from a guest on `x86_64` through KVM's shadow paging.
const ADVISORIES: &str = "CVE-2026-53359, CVE-2026-64561";
/// The first version of each long-term series that has both fixes, as the
/// kernel's own CVE records list them. A series before [`FIXED_SINCE`] that is
/// not here never got them.
const FIXED_IN_SERIES: [((u32, u32), u32); 6] = [
    ((5, 15), 222),
    ((6, 1), 183),
    ((6, 6), 148),
    ((6, 12), 101),
    ((6, 18), 42),
    ((7, 1), 6),
];
/// The series from which every kernel has both fixes.
const FIXED_SINCE: (u32, u32) = (7, 2);

/// What to tell of the kernel of the host at `root`, or `None` for one with the
/// fixes and for one whose version cannot be read.
pub(super) fn warning(root: &Path) -> Option<String> {
    let release = fs::read_to_string(root.join(RELEASE)).ok()?;
    let release = release.trim();
    let mut numbers = release
        .split(|c: char| !c.is_ascii_digit())
        .map(str::parse::<u32>);
    let series = (numbers.next()?.ok()?, numbers.next()?.ok()?);
    let patch = numbers.next().and_then(Result::ok).unwrap_or(0);
    let fixed = series >= FIXED_SINCE
        || FIXED_IN_SERIES
            .iter()
            .any(|(known, first)| *known == series && patch >= *first);
    (!fixed).then(|| {
        format!(
            "Linux {} is older than the upstream fixes of escapes from a KVM guest \
             ({ADVISORIES}); unless your distribution carries them, update the host kernel",
            release.escape_debug()
        )
    })
}
