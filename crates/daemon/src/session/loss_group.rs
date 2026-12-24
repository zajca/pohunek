//! Loss groups: which runtime losses belong to one incident.
//!
//! Every runtime that becomes `lost` is stamped with the time the daemon
//! committed the loss and a group id. The losses of one daemon-start reconcile
//! pass share one group; live losses share the open group while each is
//! detected within the configured window of the group's latest member. A loss
//! that was already recorded keeps its stamp, so a restart never moves an old
//! session into a new group.

// Rust guideline compliant 2026-06-26

use std::sync::Mutex;
use std::time::{Duration, Instant};

use protocol::{RuntimeState, SessionRuntime, LOSS_GROUP_ID_PREFIX};
use ulid::Ulid;

/// Failed jobs read before their session's `Lost` was committed, by session.
pub(super) type UnrecordedExits = std::sync::Mutex<
    std::collections::HashMap<
        String,
        (
            pohunek_platform::supervisor::ServiceId,
            protocol::RuntimeExit,
        ),
    >,
>;

/// The group new losses join, and when its latest member was detected.
#[derive(Debug)]
struct OpenGroup {
    id: String,
    latest: Instant,
}

#[derive(Debug, Default)]
struct Tracker {
    open: Option<OpenGroup>,
    in_startup_pass: bool,
}

/// Assigns loss groups to runtimes classified as lost.
#[derive(Debug)]
pub(super) struct LossGroups {
    window: Duration,
    tracker: Mutex<Tracker>,
}

/// Marks the startup reconcile pass while it lives.
///
/// Every loss committed during the pass joins one fresh group, whatever the
/// window. The group stays open afterwards, so a `conflict` that the
/// background re-check turns into `lost` soon after still joins it.
#[derive(Debug)]
#[must_use = "the pass ends when the guard is dropped"]
pub(super) struct StartupPass<'a> {
    groups: &'a LossGroups,
}

impl LossGroups {
    pub(super) fn new(window: Duration) -> Self {
        Self {
            window,
            tracker: Mutex::new(Tracker::default()),
        }
    }

    /// Opens a fresh group for the losses of one startup reconcile pass.
    pub(super) fn begin_startup_pass(&self) -> StartupPass<'_> {
        let mut tracker = self.lock();
        tracker.open = None;
        tracker.in_startup_pass = true;
        drop(tracker);
        StartupPass { groups: self }
    }

    /// Applies the loss stamp that goes with `state` to `runtime`.
    ///
    /// `was_lost` is whether the runtime was already lost before this
    /// classification: the first classification of a loss owns its stamp, so
    /// a runtime that stays lost keeps what it holds. Any other state carries
    /// no stamp.
    pub(super) fn stamp(
        &self,
        runtime: &mut SessionRuntime,
        state: RuntimeState,
        was_lost: bool,
        detected_at: &str,
    ) {
        if state != RuntimeState::Lost {
            runtime.loss_detected_at = None;
            runtime.loss_group = None;
            return;
        }
        if was_lost {
            return;
        }
        runtime.loss_detected_at = Some(detected_at.to_owned());
        runtime.loss_group = Some(self.join(Instant::now()));
    }

    /// The group a loss detected at `now` joins, opening one when needed.
    fn join(&self, now: Instant) -> String {
        let mut tracker = self.lock();
        let in_pass = tracker.in_startup_pass;
        let window = self.window;
        if let Some(open) = tracker.open.as_mut() {
            if in_pass || now.saturating_duration_since(open.latest) <= window {
                open.latest = now;
                return open.id.clone();
            }
        }
        let id = format!("{LOSS_GROUP_ID_PREFIX}{}", Ulid::new());
        tracker.open = Some(OpenGroup {
            id: id.clone(),
            latest: now,
        });
        id
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Tracker> {
        self.tracker
            .lock()
            .expect("the loss group tracker is never poisoned")
    }
}

impl Drop for StartupPass<'_> {
    fn drop(&mut self) {
        let mut tracker = self.groups.lock();
        tracker.in_startup_pass = false;
        if let Some(open) = tracker.open.as_mut() {
            open.latest = Instant::now();
        }
    }
}
