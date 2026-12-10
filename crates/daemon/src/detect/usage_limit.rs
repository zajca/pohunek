//! Passive screen evidence for a provider usage limit.
//!
//! A usage limit cannot be triggered on demand, so the detector names the
//! usage-limit screen it sees and lets the session loop journal the OSC 7501
//! evidence held at that moment (#2101). The journal changes no activity, no
//! attention and no input readiness: it exists so the next real limit hit
//! leaves evidence in the daemon log.

// Rust guideline compliant 2026-11-25

use protocol::AgentActivity;

use super::osc::UnmappedProgramStatus;

/// Most usage-limit screens naming a generic phrase one detector journals.
///
/// The sighting is diagnostics, and a transcript can quote a bare phrase at
/// will, so the detector bounds how many lines one runtime launch can write.
/// After the cap the detector queues one suppression line for the class and
/// journals no further generic sighting, while the re-armed latch keeps the
/// screen diagnostic silent. The specific phrases have their own budget, so
/// quoted bare phrases cannot spend it.
pub const MAX_GENERIC_LIMIT_SIGHTINGS: usize = 16;

/// Most usage-limit screens naming a specific phrase one detector journals.
///
/// Only the specific phrases spend this budget, so a real limit hit is still
/// recorded after a transcript quoted bare phrases many times.
pub const MAX_SPECIFIC_LIMIT_SIGHTINGS: usize = 16;

/// How informative the phrase a usage-limit screen named is.
///
/// The order is the rank the sighting latch compares: a screen that first
/// names a generic phrase and later a specific one is sighted again, a screen
/// that falls back to a generic phrase is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MarkerClass {
    /// A bare phrase (`usage limit`, `weekly limit`) a transcript quotes easily.
    Generic,
    /// A phrase that names the limit as hit, its reset, or its window.
    Specific,
}

impl MarkerClass {
    /// Most sightings one detector journals for this class.
    #[must_use]
    pub const fn budget(self) -> usize {
        match self {
            Self::Generic => MAX_GENERIC_LIMIT_SIGHTINGS,
            Self::Specific => MAX_SPECIFIC_LIMIT_SIGHTINGS,
        }
    }

    /// The token the journal writes for the class.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Generic => "generic",
            Self::Specific => "specific",
        }
    }
}

/// Phrases that name a provider usage limit on screen, with their class.
///
/// The list is deliberately short: a phrase a transcript could quote costs at
/// most one diagnostic log line up to the class budget per detector, never a
/// state change. The specific phrases come first so the journal names the most
/// informative one; the bare phrases last catch a wording the list does not
/// know yet. A provider that words its limit differently is a prompt to extend
/// this list with the captured screen. Matching is ASCII case-insensitive over
/// the visible screen text.
const USAGE_LIMIT_MARKERS: [(&str, MarkerClass); 8] = [
    ("usage limit reached", MarkerClass::Specific),
    ("hit your usage limit", MarkerClass::Specific),
    ("hit your limit", MarkerClass::Specific),
    ("usage limit will reset", MarkerClass::Specific),
    ("usage limit resets", MarkerClass::Specific),
    ("5-hour limit", MarkerClass::Specific),
    ("weekly limit", MarkerClass::Generic),
    ("usage limit", MarkerClass::Generic),
];

/// Returns the first usage-limit phrase `text` names, with its class.
///
/// `None` means the screen shows no known usage-limit text.
#[must_use]
pub(crate) fn marker(text: &str) -> Option<(&'static str, MarkerClass)> {
    let lowered = text.to_ascii_lowercase();
    USAGE_LIMIT_MARKERS
        .iter()
        .copied()
        .find(|(marker, _)| lowered.contains(marker))
}

/// What the session loop journals after a usage-limit screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LimitSighting {
    /// A screen named a usage limit, with the OSC 7501 evidence held then.
    Screen(LimitScreenSighting),
    /// The detector spent the sighting budget of one marker class; this is the
    /// one line per class saying later screens naming that class are not
    /// journaled.
    Suppressed {
        /// The class whose budget is spent.
        class: MarkerClass,
        /// The cap that produced this line.
        sightings: usize,
    },
}

/// The sightings one marker class has spent.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct LimitBudget {
    /// Screens journaled for the class.
    pub(super) sightings: usize,
    /// Whether the one suppression line after the cap was queued.
    pub(super) capped: bool,
}

/// A usage-limit screen the detector saw, with the OSC 7501 evidence held at
/// that moment.
///
/// The sighting is diagnostics only (#2101): the session loop journals it so
/// the next real usage limit leaves evidence. It changes no activity, no
/// attention and no input readiness, and it never carries screen or record
/// text beyond the canonical record tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitScreenSighting {
    /// The bounded phrase the screen named.
    pub marker: &'static str,
    /// The held root record in its canonical form, empty when none is held.
    pub record: String,
    /// How long the held record was held when the screen was seen; `None`
    /// when none is held.
    pub record_age: Option<std::time::Duration>,
    /// Whether the held record was stale when the screen was seen.
    pub stale: bool,
    /// The latest 7501 payload the parser could not map; a later unmapped
    /// payload replaces it. A mapped root record, a lag resync and a
    /// reconfigure clear it; a child record or a root `clear` leaves it in place.
    pub unmapped: Option<UnmappedProgramStatus>,
    /// The published activity when the screen was seen.
    pub activity: Option<AgentActivity>,
}
