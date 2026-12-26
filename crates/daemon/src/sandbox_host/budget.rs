// Rust guideline compliant 2026-12-25

//! Create-budget accounting for the sandbox host.
//!
//! A [`Budget`] bounds the total wall-clock time a sandbox create may consume
//! and splits it into per-part deadlines. It reserves part of the total for
//! starting the instance itself, so tool work never eats the final reserve.

use std::time::{Duration, Instant};

/// Total time a sandbox create may consume: 4 * 5 min hook share of the
/// client's 60-minute create budget.
pub const DEFAULT_CREATE_BUDGET: Duration = Duration::from_mins(20);

/// Per-part deadline for an individual build or stage step.
pub const DEFAULT_PART_DEADLINE: Duration = Duration::from_mins(5);

/// Time reserved at the end of a create budget for starting the instance.
pub const INSTANCE_RESERVE: Duration = Duration::from_mins(2);

/// A bounded wall-clock budget split into per-part deadlines and a reserved tail.
#[derive(Debug, Clone, Copy)]
pub struct Budget {
    until: Instant,
    part: Duration,
    reserve: Duration,
}

impl Budget {
    /// Starts a budget that ends `total` from now.
    ///
    /// The reserve is capped at `total / 4` so short test budgets still leave
    /// room for tools plus the instance.
    #[must_use]
    pub fn start(total: Duration, part: Duration) -> Self {
        let reserve = INSTANCE_RESERVE.min(total / 4);
        Self {
            until: Instant::now() + total,
            part,
            reserve,
        }
    }

    /// When the whole create ends.
    #[must_use]
    pub fn until(&self) -> Instant {
        self.until
    }

    /// What is left of the whole create: nothing once it ran out.
    #[must_use]
    pub fn remaining(&self) -> Duration {
        self.until.saturating_duration_since(Instant::now())
    }

    /// Whether the whole create ran out.
    #[must_use]
    pub fn expired(&self) -> bool {
        self.remaining().is_zero()
    }

    /// Longest one part may take: its own deadline, within what is left.
    #[must_use]
    pub fn part(&self) -> Duration {
        self.part.min(self.remaining())
    }

    /// When the tool work has to be done, so that the instance keeps its
    /// reserve.
    #[must_use]
    pub fn tools_until(&self) -> Instant {
        self.until.checked_sub(self.reserve).unwrap_or(self.until)
    }

    /// What is left for the tool work.
    #[must_use]
    pub fn tools_remaining(&self) -> Duration {
        self.tools_until().saturating_duration_since(Instant::now())
    }

    /// Longest one part of the tool work may take.
    #[must_use]
    pub fn tools_part(&self) -> Duration {
        self.part.min(self.tools_remaining())
    }

    /// `limit`, within what is left of the whole create.
    #[must_use]
    pub fn cap(&self, limit: Duration) -> Duration {
        limit.min(self.remaining())
    }

    /// `limit`, within what is left for the tool work.
    #[must_use]
    pub fn tools_cap(&self, limit: Duration) -> Duration {
        limit.min(self.tools_remaining())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t6_create_budget_does_not_exceed_hook_share_of_client_timeout() {
        let hook_share = u128::from(4 * pohunek_client::WORKTREE_HOOK_TIMEOUT_MS);
        assert!(DEFAULT_CREATE_BUDGET.as_millis() <= hook_share);
        assert_eq!(DEFAULT_CREATE_BUDGET.as_millis(), hook_share);
    }
}
