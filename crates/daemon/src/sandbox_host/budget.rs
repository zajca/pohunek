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

    /// Deterministic constructor for unit tests.
    #[must_use]
    pub fn start_at(now: Instant, total: Duration, part: Duration, reserve: Duration) -> Self {
        Self {
            until: now + total,
            part,
            reserve: reserve.min(total),
        }
    }

    #[must_use]
    pub fn until(&self) -> Instant {
        self.until
    }

    #[must_use]
    pub fn remaining_at(&self, now: Instant) -> Duration {
        self.until.saturating_duration_since(now)
    }

    #[must_use]
    pub fn remaining(&self) -> Duration {
        self.remaining_at(Instant::now())
    }

    #[must_use]
    pub fn expired(&self) -> bool {
        self.remaining().is_zero()
    }

    #[must_use]
    pub fn part_at(&self, now: Instant) -> Duration {
        self.part.min(self.remaining_at(now))
    }

    #[must_use]
    pub fn part(&self) -> Duration {
        self.part_at(Instant::now())
    }

    #[must_use]
    pub fn tools_until(&self) -> Instant {
        self.until.checked_sub(self.reserve).unwrap_or(self.until)
    }

    #[must_use]
    pub fn tools_remaining_at(&self, now: Instant) -> Duration {
        self.tools_until().saturating_duration_since(now)
    }

    #[must_use]
    pub fn tools_remaining(&self) -> Duration {
        self.tools_remaining_at(Instant::now())
    }

    #[must_use]
    pub fn tools_part_at(&self, now: Instant) -> Duration {
        self.part.min(self.tools_remaining_at(now))
    }

    #[must_use]
    pub fn tools_part(&self) -> Duration {
        self.tools_part_at(Instant::now())
    }

    #[must_use]
    pub fn cap_at(&self, now: Instant, limit: Duration) -> Duration {
        limit.min(self.remaining_at(now))
    }

    #[must_use]
    pub fn cap(&self, limit: Duration) -> Duration {
        self.cap_at(Instant::now(), limit)
    }

    #[must_use]
    pub fn tools_cap_at(&self, now: Instant, limit: Duration) -> Duration {
        limit.min(self.tools_remaining_at(now))
    }

    #[must_use]
    pub fn tools_cap(&self, limit: Duration) -> Duration {
        self.tools_cap_at(Instant::now(), limit)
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

    #[test]
    fn t4_each_part_gets_its_own_share_until_overall_budget_caps_it() {
        let now = Instant::now();
        let budget = Budget::start_at(
            now,
            DEFAULT_CREATE_BUDGET,
            DEFAULT_PART_DEADLINE,
            INSTANCE_RESERVE,
        );

        let five = now + Duration::from_mins(5);
        assert_eq!(budget.part_at(five), DEFAULT_PART_DEADLINE);
        assert_eq!(budget.tools_part_at(five), DEFAULT_PART_DEADLINE);

        let sixteen = now + Duration::from_mins(16);
        assert_eq!(budget.tools_part_at(sixteen), Duration::from_mins(2));
        assert_eq!(budget.part_at(sixteen), Duration::from_mins(4));

        let eighteen = now + Duration::from_mins(18);
        assert_eq!(budget.tools_remaining_at(eighteen), Duration::ZERO);
        assert_eq!(budget.remaining_at(eighteen), Duration::from_mins(2));
    }

    #[test]
    fn cap_at_bounds_doubled_backstops_to_remaining_budget() {
        let now = Instant::now();
        let budget = Budget::start_at(
            now,
            DEFAULT_CREATE_BUDGET,
            DEFAULT_PART_DEADLINE,
            INSTANCE_RESERVE,
        );
        let seventeen = now + Duration::from_mins(17);
        let limit = Duration::from_mins(10);
        assert_eq!(budget.cap_at(seventeen, limit), Duration::from_mins(3));
        assert_eq!(
            budget.tools_cap_at(seventeen, limit),
            Duration::from_mins(1)
        );
    }

    #[test]
    fn short_budget_scales_reserve_so_tools_still_have_time() {
        let budget = Budget::start(Duration::from_secs(4), Duration::from_secs(2));
        assert!(budget.tools_remaining() > Duration::ZERO);
    }

    #[tokio::test]
    async fn t2_build_lock_wait_times_out_within_budget() {
        let held = tokio::sync::Mutex::new(());
        let _guard = held.lock().await;
        let budget = Budget::start(Duration::from_millis(50), Duration::from_millis(50));
        let started = std::time::Instant::now();
        let error =
            super::super::lock_within(&held, Some(budget), "another sandbox build to finish")
                .await
                .expect_err("the held build lock times out");
        assert_eq!(error.code, super::super::SANDBOX_UNAVAILABLE_CODE);
        assert!(
            error.msg.contains("another sandbox build to finish"),
            "{}",
            error.msg
        );
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "{:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn t15_turn_lock_wait_times_out_within_budget() {
        let held = tokio::sync::Mutex::new(());
        let _guard = held.lock().await;
        let budget = Budget::start(Duration::from_millis(50), Duration::from_millis(50));
        let started = std::time::Instant::now();
        let error = super::super::lock_within(&held, Some(budget), "the sandbox turn lock")
            .await
            .expect_err("the held turn lock times out");
        assert_eq!(error.code, super::super::SANDBOX_UNAVAILABLE_CODE);
        assert!(error.msg.contains("the sandbox turn lock"), "{}", error.msg);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "{:?}",
            started.elapsed()
        );
    }
}
