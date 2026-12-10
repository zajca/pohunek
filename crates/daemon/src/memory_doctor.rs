//! The `memory_bounds` and `memory_pressure` checks of the daemon doctor.
//!
//! `memory_bounds` compares what `service.toml` asks for with what the user
//! manager applies, so it reports the bounds in effect and not the file's
//! intent. `memory_pressure` reports the watcher's level and last figures.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use pohunek_platform::supervisor::MemoryLimits;
use protocol::{DoctorCheck, DoctorStatus};

use crate::memory_bounds::ResolvedMemoryBounds;
use crate::memory_watch::{MemoryLevel, MemoryStatus};

// Rust guideline compliant 2026-12-10

/// Name of the check that compares configured and effective memory bounds.
pub const MEMORY_BOUNDS_CHECK: &str = "memory_bounds";

/// Name of the check that reports the host memory pressure level.
pub const MEMORY_PRESSURE_CHECK: &str = "memory_pressure";

/// What the service manager applies right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveMemory {
    /// Bounds of the sessions slice; `None` when the manager has not loaded it.
    pub slice: Option<MemoryLimits>,
    /// Bounds of each live worker generation unit.
    pub workers: Vec<MemoryLimits>,
    /// Whether the user manager has the memory controller, which is what makes
    /// it enforce a bound; `None` when that could not be read.
    pub controller_delegated: Option<bool>,
}

/// Boxed future of [`EffectiveMemorySource::read`].
pub type EffectiveMemoryFuture<'a> =
    Pin<Box<dyn Future<Output = Result<EffectiveMemory, String>> + Send + 'a>>;

/// Reads the memory bounds the service manager applies.
pub trait EffectiveMemorySource: Send + Sync + fmt::Debug {
    /// Reads the slice and every live worker unit.
    fn read(&self) -> EffectiveMemoryFuture<'_>;
}

/// How worker memory is bounded on this host.
#[derive(Debug, Clone)]
pub enum MemoryBackend {
    /// systemd: bounds are read back from the user manager.
    Systemd(Arc<dyn EffectiveMemorySource>),
    /// launchd: no per-job memory bound exists.
    Launchd,
    /// Workers run as direct children, which no bound reaches.
    Unsupervised,
}

/// Everything the doctor needs to report memory.
#[derive(Debug, Clone)]
pub struct MemoryDiagnostics {
    resolved: ResolvedMemoryBounds,
    backend: MemoryBackend,
    status: MemoryStatus,
}

/// Two diagnostics are equal only when they are the same object, which is all
/// a registry configuration comparison needs.
impl PartialEq for MemoryDiagnostics {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl Eq for MemoryDiagnostics {}

impl MemoryDiagnostics {
    /// Diagnostics for `resolved` bounds on `backend`, with the watcher's `status`.
    #[must_use]
    pub fn new(
        resolved: ResolvedMemoryBounds,
        backend: MemoryBackend,
        status: MemoryStatus,
    ) -> Self {
        Self {
            resolved,
            backend,
            status,
        }
    }

    /// The two memory checks.
    pub async fn checks(&self) -> Vec<DoctorCheck> {
        vec![self.bounds_check().await, self.pressure_check()]
    }

    async fn bounds_check(&self) -> DoctorCheck {
        let configured = self.resolved;
        let any_configured = !configured.session.is_none() || !configured.slice.is_none();
        let source = match &self.backend {
            MemoryBackend::Systemd(source) => source,
            MemoryBackend::Launchd => {
                let detail = if any_configured {
                    "launchd enforces no per-job memory bound; the configured [memory_bounds] \
                     are ignored. See the durability boundary in the runbook."
                } else {
                    "launchd enforces no per-job memory bound; see the durability boundary in \
                     the runbook."
                };
                return check(DoctorStatus::Ok, detail);
            }
            MemoryBackend::Unsupervised => {
                return check(
                    DoctorStatus::Ok,
                    "workers run as direct children of the daemon; memory bounds do not apply.",
                );
            }
        };
        match source.read().await {
            Ok(effective) => bounds_verdict(configured, &effective),
            Err(error) if any_configured => check(
                DoctorStatus::Warn,
                &format!("the effective memory bounds could not be read: {error}"),
            ),
            Err(_error) => check(DoctorStatus::Ok, "no memory bounds configured."),
        }
    }

    fn pressure_check(&self) -> DoctorCheck {
        let status = self.status.snapshot();
        if !status.active {
            let detail = match status.inactive_reason {
                Some(reason) => reason.to_owned(),
                None => "memory pressure is not sampled.".to_owned(),
            };
            return named(MEMORY_PRESSURE_CHECK, DoctorStatus::Ok, &detail);
        }
        if let Some(error) = &status.last_error {
            return named(
                MEMORY_PRESSURE_CHECK,
                DoctorStatus::Warn,
                &format!("the last memory sample failed: {error}"),
            );
        }
        let Some(sample) = status.last_sample else {
            return named(
                MEMORY_PRESSURE_CHECK,
                DoctorStatus::Ok,
                "waiting for the first memory sample.",
            );
        };
        let memory = sample.memory;
        let swap = memory.swap_free_percent().map_or_else(
            || "no swap".to_owned(),
            |free| format!("{free}% of swap free"),
        );
        let level_verdict = if status.level == MemoryLevel::Normal {
            DoctorStatus::Ok
        } else {
            DoctorStatus::Warn
        };
        let (verdict, pressure) = match sample.pressure {
            Some(pressure) => (
                level_verdict,
                format!(
                    "pressure stall some avg60 {:.1}%, full avg60 {:.1}%",
                    pressure.some_avg60, pressure.full_avg60
                ),
            ),
            None => (
                DoctorStatus::Warn,
                "pressure stall information is unavailable (PSI), so only memory and swap are \
                 watched"
                    .to_owned(),
            ),
        };
        let detail = format!(
            "level {}; {}% of memory available; {swap}; {pressure}",
            status.level.as_str(),
            memory.available_percent()
        );
        named(MEMORY_PRESSURE_CHECK, verdict, &detail)
    }
}

/// Compares the configured bounds with the effective ones.
fn bounds_verdict(configured: ResolvedMemoryBounds, effective: &EffectiveMemory) -> DoctorCheck {
    let any_configured = !configured.session.is_none() || !configured.slice.is_none();
    let mut problems = Vec::new();
    if any_configured && effective.controller_delegated == Some(false) {
        problems.push(
            "the memory controller is not delegated to the user manager, so the bounds are \
             accepted but not enforced (cgroup.controllers of user@<uid>.service lacks memory)"
                .to_owned(),
        );
    }
    let slice = effective.slice.unwrap_or(MemoryLimits::NONE);
    if slice != configured.slice {
        problems.push(format!(
            "the sessions slice runs under {} but the configuration asks for {}; restart the \
             daemon to apply the configuration (a bound below the memory the live sessions \
             hold is held back until they use less)",
            describe(slice),
            describe(configured.slice)
        ));
    }
    let stale = effective
        .workers
        .iter()
        .filter(|limits| **limits != configured.session)
        .count();
    if stale > 0 {
        problems.push(format!(
            "{stale} of {} live workers run under other bounds; the configuration applies to \
             new worker generations only",
            effective.workers.len()
        ));
    }
    if !problems.is_empty() {
        return check(DoctorStatus::Warn, &format!("{}.", problems.join("; ")));
    }
    if !any_configured {
        return check(DoctorStatus::Ok, "no memory bounds configured.");
    }
    check(
        DoctorStatus::Ok,
        &format!(
            "sessions slice {}; each worker {}.",
            describe(configured.slice),
            describe(configured.session)
        ),
    )
}

/// Spells out a limit set in bytes, `unbounded` for an absent bound.
fn describe(limits: MemoryLimits) -> String {
    let part = |name: &str, value: Option<u64>| {
        format!(
            "{name}={}",
            value.map_or_else(|| "infinity".to_owned(), |bytes| bytes.to_string())
        )
    };
    format!(
        "{} {} {}",
        part("MemoryHigh", limits.high),
        part("MemoryMax", limits.max),
        part("MemorySwapMax", limits.swap_max)
    )
}

fn check(status: DoctorStatus, detail: &str) -> DoctorCheck {
    named(MEMORY_BOUNDS_CHECK, status, detail)
}

fn named(name: &'static str, status: DoctorStatus, detail: &str) -> DoctorCheck {
    DoctorCheck::new(name, status, detail)
}

/// The systemd user manager as an [`EffectiveMemorySource`].
#[cfg(target_os = "linux")]
#[derive(Debug, Clone)]
pub struct SystemdEffectiveMemory {
    supervisor: pohunek_platform::supervisor::systemd::SystemdSupervisor,
    sampler: pohunek_platform::memory::MemorySampler,
    uid: u32,
}

#[cfg(target_os = "linux")]
impl SystemdEffectiveMemory {
    /// A source reading `supervisor`'s units and the controllers delegated to
    /// the user manager of `uid` through `sampler`.
    #[must_use]
    pub fn new(
        supervisor: pohunek_platform::supervisor::systemd::SystemdSupervisor,
        sampler: pohunek_platform::memory::MemorySampler,
        uid: u32,
    ) -> Self {
        Self {
            supervisor,
            sampler,
            uid,
        }
    }
}

#[cfg(target_os = "linux")]
impl EffectiveMemorySource for SystemdEffectiveMemory {
    fn read(&self) -> EffectiveMemoryFuture<'_> {
        Box::pin(async move {
            let effective = self
                .supervisor
                .effective_memory()
                .await
                .map_err(|error| error.to_string())?;
            let sampler = self.sampler.clone();
            let uid = self.uid;
            let controllers =
                tokio::task::spawn_blocking(move || sampler.user_manager_controllers(uid))
                    .await
                    .ok()
                    .and_then(Result::ok);
            Ok(EffectiveMemory {
                slice: effective.slice,
                workers: effective
                    .workers
                    .into_iter()
                    .map(|(_, limits)| limits)
                    .collect(),
                controller_delegated: controllers
                    .map(|names| names.iter().any(|name| name == "memory")),
            })
        })
    }
}
