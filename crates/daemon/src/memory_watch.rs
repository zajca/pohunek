//! Watches host memory pressure and tells the owner before the host runs out.
//!
//! A [`MemoryWatcher`] samples the host (`meminfo`, memory pressure stall
//! information) on a fixed interval and feeds each sample to a [`LevelMachine`],
//! a pure state machine `Normal -> Warning -> Critical` with debounce and
//! hysteresis. Entering a level raises one host notice in the notification
//! inbox that names the heaviest sessions; recovery acknowledges it. A sustained
//! level updates nothing.
//!
//! The watcher reads the kernel's files through a [`MemorySampler`] and learns
//! which sessions are live from a [`LiveSessionSource`], so a scenario drives it
//! with fixture files and a fixed session list, one [`MemoryWatcher::tick`] at a
//! time and with no timer.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};

use pohunek_platform::memory::{CgroupUsage, HostMemory, MemorySampler, Pressure};
use pohunek_platform::process::ControlGroupPath;
use pohunek_service_config::MemoryWatch;
use protocol::{
    NotificationCreateParams, NotificationKind, NotificationSeverity, NotificationSource, SessionId,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::notifications::{
    NotificationService, MEMORY_PRESSURE_CRITICAL_KEY, MEMORY_PRESSURE_WARNING_KEY,
};
use crate::session::SessionRegistry;
use crate::shutdown::{DaemonShutdown, DriverHandle, Stage};

// Rust guideline compliant 2026-12-10

/// Provider recorded on a host memory notice: the daemon process itself, which
/// is neither a hook provider nor the session projector.
const NOTICE_PROVIDER: &str = "pohunekd";

/// Provider event recorded on a host memory notice.
const NOTICE_EVENT: &str = "memory_pressure";

const BYTES_PER_MIB: u64 = 1024 * 1024;
const BYTES_PER_GIB: u64 = 1024 * BYTES_PER_MIB;

/// How bad the memory situation is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MemoryLevel {
    /// No signal crosses a threshold.
    Normal,
    /// A warning threshold is crossed.
    Warning,
    /// A critical threshold is crossed.
    Critical,
}

impl MemoryLevel {
    /// The stable name of the level.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Warning => "warning",
            Self::Critical => "critical",
        }
    }
}

/// One reading of the host.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HostSample {
    /// `meminfo`.
    pub memory: HostMemory,
    /// Memory pressure stall information; `None` when the host has none.
    pub pressure: Option<Pressure>,
}

/// A signal that crossed a threshold, with the figures that crossed it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Signal {
    /// `MemAvailable` as a percentage of `MemTotal`.
    AvailableMemory {
        /// The reading.
        percent: u8,
        /// The threshold it is at or below.
        threshold: u8,
    },
    /// `SwapFree` as a percentage of `SwapTotal`.
    SwapFree {
        /// The reading.
        percent: u8,
        /// The threshold it is at or below.
        threshold: u8,
    },
    /// Pressure stall `some avg60`: some task waited for memory.
    PressureSome {
        /// The reading.
        avg60: f64,
        /// The threshold it is at or above.
        threshold: u8,
    },
    /// Pressure stall `full avg60`: every task waited for memory.
    PressureFull {
        /// The reading.
        avg60: f64,
        /// The threshold it is at or above.
        threshold: u8,
    },
}

impl fmt::Display for Signal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::AvailableMemory { percent, threshold } => {
                write!(f, "available memory {percent}% (threshold {threshold}%)")
            }
            Self::SwapFree { percent, threshold } => {
                write!(f, "free swap {percent}% (threshold {threshold}%)")
            }
            Self::PressureSome { avg60, threshold } => write!(
                f,
                "memory pressure some avg60 {avg60:.1}% (threshold {threshold}%)"
            ),
            Self::PressureFull { avg60, threshold } => write!(
                f,
                "memory pressure full avg60 {avg60:.1}% (threshold {threshold}%)"
            ),
        }
    }
}

/// What one sample did to the level.
#[derive(Debug, Clone, PartialEq)]
pub enum Transition {
    /// The level did not change.
    Unchanged,
    /// The level rose after `confirm_samples` consecutive crossing samples.
    Entered {
        /// The level before.
        from: MemoryLevel,
        /// The level now.
        to: MemoryLevel,
        /// The signals that cross a threshold in the sample that confirmed it.
        crossed: Vec<Signal>,
    },
    /// The level fell because every signal of the old level is back past its
    /// threshold by the clear margin.
    Cleared {
        /// The level before.
        from: MemoryLevel,
        /// The level now.
        to: MemoryLevel,
        /// The signals still held at a warning or critical threshold or inside
        /// its clear margin; empty when the level fell to normal.
        crossed: Vec<Signal>,
    },
}

/// The pressure level as a pure function of the samples seen so far.
#[derive(Debug, Clone)]
pub struct LevelMachine {
    settings: MemoryWatch,
    level: MemoryLevel,
    /// The lowest level the consecutive crossing samples agree on, and how many
    /// there are.
    pending: Option<(MemoryLevel, u32)>,
}

impl LevelMachine {
    /// A machine at [`MemoryLevel::Normal`].
    #[must_use]
    pub fn new(settings: MemoryWatch) -> Self {
        Self {
            settings,
            level: MemoryLevel::Normal,
            pending: None,
        }
    }

    /// The current level.
    #[must_use]
    pub fn level(&self) -> MemoryLevel {
        self.level
    }

    /// Feeds one sample.
    ///
    /// A level is entered after [`MemoryWatch::confirm_samples`] consecutive
    /// samples that cross it, and left only when every signal of it is back past
    /// its threshold by [`MemoryWatch::clear_margin_percent`].
    pub fn observe(&mut self, sample: &HostSample) -> Transition {
        let (raw, _) = classify(&self.settings, sample, 0);
        if raw > self.level {
            let (lowest, seen) = match self.pending {
                Some((lowest, seen)) => (lowest.min(raw), seen + 1),
                None => (raw, 1),
            };
            if seen < self.settings.confirm_samples {
                self.pending = Some((lowest, seen));
                return Transition::Unchanged;
            }
            self.pending = None;
            let from = self.level;
            self.level = lowest;
            let (_, crossed) = classify(&self.settings, sample, 0);
            return Transition::Entered {
                from,
                to: lowest,
                crossed: crossed
                    .into_iter()
                    .filter(|(level, _)| *level >= MemoryLevel::Warning)
                    .map(|(_, signal)| signal)
                    .collect(),
            };
        }
        self.pending = None;
        let (held, held_signals) =
            classify(&self.settings, sample, self.settings.clear_margin_percent);
        if held < self.level {
            let from = self.level;
            self.level = held;
            return Transition::Cleared {
                from,
                to: held,
                crossed: held_signals.into_iter().map(|(_, signal)| signal).collect(),
            };
        }
        Transition::Unchanged
    }
}

/// The highest level a sample reaches and every signal that reaches one.
///
/// A `margin` loosens each threshold by that many percentage points, which is
/// the view the level is held with.
fn classify(
    settings: &MemoryWatch,
    sample: &HostSample,
    margin: u8,
) -> (MemoryLevel, Vec<(MemoryLevel, Signal)>) {
    let mut crossed = Vec::new();
    let available = sample.memory.available_percent();
    for (level, threshold) in [
        (MemoryLevel::Critical, settings.available_critical_percent),
        (MemoryLevel::Warning, settings.available_warn_percent),
    ] {
        if sample
            .memory
            .available_at_most(threshold.saturating_add(margin))
        {
            crossed.push((
                level,
                Signal::AvailableMemory {
                    percent: available,
                    threshold,
                },
            ));
            break;
        }
    }
    if let Some(free) = sample.memory.swap_free_percent() {
        for (level, threshold) in [
            (MemoryLevel::Critical, settings.swap_free_critical_percent),
            (MemoryLevel::Warning, settings.swap_free_warn_percent),
        ] {
            if sample
                .memory
                .swap_free_at_most(threshold.saturating_add(margin))
                == Some(true)
            {
                crossed.push((
                    level,
                    Signal::SwapFree {
                        percent: free,
                        threshold,
                    },
                ));
                break;
            }
        }
    }
    if let Some(pressure) = sample.pressure {
        let loosen = |threshold: u8| f64::from(threshold.saturating_sub(margin));
        if pressure.full_avg60 >= loosen(settings.psi_full_avg60_critical_percent) {
            crossed.push((
                MemoryLevel::Critical,
                Signal::PressureFull {
                    avg60: pressure.full_avg60,
                    threshold: settings.psi_full_avg60_critical_percent,
                },
            ));
        }
        if pressure.some_avg60 >= loosen(settings.psi_some_avg60_warn_percent) {
            crossed.push((
                MemoryLevel::Warning,
                Signal::PressureSome {
                    avg60: pressure.some_avg60,
                    threshold: settings.psi_some_avg60_warn_percent,
                },
            ));
        }
    }
    let level = crossed
        .iter()
        .map(|(level, _)| *level)
        .max()
        .unwrap_or(MemoryLevel::Normal);
    (level, crossed)
}

/// A live session worker and the cgroup its memory is charged to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveSession {
    /// The session.
    pub id: SessionId,
    /// The agent profile that runs in it.
    pub agent: String,
    /// The worker unit's control group.
    pub control_group: ControlGroupPath,
}

/// Boxed future of [`LiveSessionSource::live_sessions`].
pub type LiveSessionsFuture<'a> = Pin<Box<dyn Future<Output = Vec<LiveSession>> + Send + 'a>>;

/// Names the sessions whose workers are live and their cgroups.
pub trait LiveSessionSource: Send + Sync + fmt::Debug {
    /// The live sessions; a session that has no worker cgroup is left out.
    fn live_sessions(&self) -> LiveSessionsFuture<'_>;
}

/// One session's memory, as a notice ranks it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionMemory {
    /// The session.
    pub id: SessionId,
    /// The agent profile.
    pub agent: String,
    /// Memory and swap the session's cgroup holds.
    pub usage: CgroupUsage,
}

/// What the watcher last saw, for `doctor`.
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryStatusSnapshot {
    /// Whether the watcher runs: enabled in `[memory_watch]` on a host that
    /// exposes memory figures.
    pub active: bool,
    /// Why the watcher does not run, when it does not.
    pub inactive_reason: Option<&'static str>,
    /// The current level.
    pub level: MemoryLevel,
    /// The last successful sample.
    pub last_sample: Option<HostSample>,
    /// Why the last sample failed, cleared by the next success.
    pub last_error: Option<String>,
}

/// Shared view of the watcher's state.
#[derive(Debug, Clone)]
pub struct MemoryStatus(Arc<Mutex<MemoryStatusSnapshot>>);

impl MemoryStatus {
    /// A status for a watcher that is `active` or inactive for `inactive_reason`.
    #[must_use]
    pub fn new(active: bool, inactive_reason: Option<&'static str>) -> Self {
        Self(Arc::new(Mutex::new(MemoryStatusSnapshot {
            active,
            inactive_reason,
            level: MemoryLevel::Normal,
            last_sample: None,
            last_error: None,
        })))
    }

    /// A copy of the current state.
    #[must_use]
    pub fn snapshot(&self) -> MemoryStatusSnapshot {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn update(&self, change: impl FnOnce(&mut MemoryStatusSnapshot)) {
        change(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner));
    }
}

/// Samples the host and raises or acknowledges the host memory notice.
#[derive(Debug)]
pub struct MemoryWatcher {
    settings: MemoryWatch,
    sampler: MemorySampler,
    sessions: Arc<dyn LiveSessionSource>,
    notifications: NotificationService,
    machine: LevelMachine,
    status: MemoryStatus,
    /// Whether the notices a previous daemon left open were acknowledged.
    startup_resolved: bool,
    /// Whether the last attempt to publish a transition failed, so the next
    /// failure of the same streak is not logged again.
    publish_failed: bool,
    /// Whether the last sample failed, for the same reason.
    sample_failed: bool,
}

impl MemoryWatcher {
    /// A watcher over `sampler` that publishes to `notifications`.
    #[must_use]
    pub fn new(
        settings: MemoryWatch,
        sampler: MemorySampler,
        sessions: Arc<dyn LiveSessionSource>,
        notifications: NotificationService,
        status: MemoryStatus,
    ) -> Self {
        Self {
            settings,
            sampler,
            sessions,
            notifications,
            machine: LevelMachine::new(settings),
            status,
            startup_resolved: false,
            publish_failed: false,
            sample_failed: false,
        }
    }

    /// Takes one sample and publishes what it changed.
    ///
    /// A failed sample leaves the level alone and is reported through the status
    /// and one warning per streak; the next tick tries again.
    pub async fn tick(&mut self) -> Transition {
        let sampler = self.sampler.clone();
        let sample = tokio::task::spawn_blocking(move || read_host(&sampler)).await;
        let sample = match sample {
            Ok(Ok(sample)) => sample,
            Ok(Err(error)) => {
                self.note_sample_failure(&error);
                return Transition::Unchanged;
            }
            Err(join_error) => {
                self.note_sample_failure(&join_error.to_string());
                return Transition::Unchanged;
            }
        };
        self.sample_failed = false;
        if !self.startup_resolved {
            // A notice a previous daemon left open is stale: this run raises its
            // own when the pressure is still there.
            self.resolve_all();
            self.startup_resolved = true;
        }
        let transition = self.machine.observe(&sample);
        self.status.update(|status| {
            status.level = self.machine.level();
            status.last_sample = Some(sample);
            status.last_error = None;
        });
        debug!(
            memory.level = self.machine.level().as_str(),
            memory.available_percent = sample.memory.available_percent(),
            "sampled host memory"
        );
        match &transition {
            Transition::Entered { from, to, crossed } => {
                let top = self.top_sessions().await;
                self.publish_entered(*from, *to, crossed, &sample, &top);
            }
            Transition::Cleared { from, to, crossed } => {
                let top = if *to == MemoryLevel::Normal {
                    Vec::new()
                } else {
                    self.top_sessions().await
                };
                self.publish_cleared(*from, *to, crossed, &sample, &top);
            }
            Transition::Unchanged => {}
        }
        transition
    }

    fn note_sample_failure(&mut self, error: &str) {
        self.status.update(|status| {
            status.last_error = Some(error.to_owned());
        });
        if !self.sample_failed {
            warn!(error, "host memory could not be sampled");
        }
        self.sample_failed = true;
    }

    /// Ranks the live sessions by memory plus swap, heaviest first, and keeps
    /// the configured number.
    async fn top_sessions(&self) -> Vec<SessionMemory> {
        let live = self.sessions.live_sessions().await;
        let sampler = self.sampler.clone();
        let limit = usize::try_from(self.settings.top_sessions).unwrap_or(usize::MAX);
        tokio::task::spawn_blocking(move || rank_sessions(&sampler, live, limit))
            .await
            .unwrap_or_default()
    }

    fn publish_entered(
        &mut self,
        from: MemoryLevel,
        to: MemoryLevel,
        crossed: &[Signal],
        sample: &HostSample,
        top: &[SessionMemory],
    ) {
        info!(
            memory.level = to.as_str(),
            memory.previous_level = from.as_str(),
            memory.signals = %join_signals(crossed),
            memory.top_sessions = %top.iter().map(|session| session.id.0.as_str()).collect::<Vec<_>>().join(","),
            "host memory pressure level entered"
        );
        let result = self
            .notifications
            .create_host_notice(notice(to, crossed, sample, top))
            .map(|_created| ())
            .and_then(|()| {
                if from == MemoryLevel::Warning && to == MemoryLevel::Critical {
                    self.notifications
                        .resolve_session_notifications(MEMORY_PRESSURE_WARNING_KEY, None)
                        .map(|_resolved| ())
                } else {
                    Ok(())
                }
            });
        self.note_publish(result.map_err(|error| error.to_string()));
    }

    /// Acknowledges the notice of the level left. A fall from critical to
    /// warning raises a fresh warning notice, so the owner still has an open
    /// one while the host is squeezed.
    fn publish_cleared(
        &mut self,
        from: MemoryLevel,
        to: MemoryLevel,
        crossed: &[Signal],
        sample: &HostSample,
        top: &[SessionMemory],
    ) {
        info!(
            memory.level = to.as_str(),
            memory.previous_level = from.as_str(),
            "host memory pressure level cleared"
        );
        let mut result = Ok(());
        if from == MemoryLevel::Critical {
            result = self
                .notifications
                .resolve_session_notifications(MEMORY_PRESSURE_CRITICAL_KEY, None)
                .map(|_resolved| ())
                .map_err(|error| error.to_string());
        }
        if to == MemoryLevel::Warning {
            result = result.and(
                self.notifications
                    .create_host_notice(notice(to, crossed, sample, top))
                    .map(|_created| ())
                    .map_err(|error| error.to_string()),
            );
        }
        if to == MemoryLevel::Normal {
            result = result.and(
                self.notifications
                    .resolve_session_notifications(MEMORY_PRESSURE_WARNING_KEY, None)
                    .map(|_resolved| ())
                    .map_err(|error| error.to_string()),
            );
        }
        self.note_publish(result);
    }

    /// Acknowledges every open host notice, as a daemon that starts at a normal
    /// level does for those a previous run left behind.
    fn resolve_all(&mut self) {
        let mut result = Ok(());
        for key in [MEMORY_PRESSURE_WARNING_KEY, MEMORY_PRESSURE_CRITICAL_KEY] {
            result = result.and(
                self.notifications
                    .resolve_session_notifications(key, None)
                    .map(|_resolved| ())
                    .map_err(|error| error.to_string()),
            );
        }
        self.note_publish(result);
    }

    /// Logs a failed publish once per streak and keeps sampling.
    fn note_publish(&mut self, result: Result<(), String>) {
        match result {
            Ok(()) => self.publish_failed = false,
            Err(error) => {
                if !self.publish_failed {
                    warn!(
                        error,
                        "the host memory notice could not be recorded in the inbox"
                    );
                }
                self.publish_failed = true;
            }
        }
    }
}

/// Reads the host figures and the pressure stall information.
fn read_host(sampler: &MemorySampler) -> Result<HostSample, String> {
    let memory = sampler.host_memory().map_err(|error| error.to_string())?;
    let pressure = sampler.pressure().map_err(|error| error.to_string())?;
    Ok(HostSample { memory, pressure })
}

/// Reads each session's cgroup and returns the `limit` heaviest, heaviest first.
///
/// A session whose cgroup is gone or unreadable is skipped, so one ended
/// session never hides the others.
fn rank_sessions(
    sampler: &MemorySampler,
    live: Vec<LiveSession>,
    limit: usize,
) -> Vec<SessionMemory> {
    let mut ranked: Vec<SessionMemory> = live
        .into_iter()
        .filter_map(
            |session| match sampler.cgroup_usage(&session.control_group) {
                Ok(Some(usage)) => Some(SessionMemory {
                    id: session.id,
                    agent: session.agent,
                    usage,
                }),
                Ok(None) => None,
                Err(error) => {
                    debug!(session = %session.id.0, %error, "session memory could not be read");
                    None
                }
            },
        )
        .collect();
    ranked.sort_by(|left, right| {
        right
            .usage
            .total_bytes()
            .cmp(&left.usage.total_bytes())
            .then_with(|| left.id.0.cmp(&right.id.0))
    });
    ranked.truncate(limit);
    ranked
}

fn join_signals(signals: &[Signal]) -> String {
    signals
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

/// Formats a byte count with one decimal in GiB, or whole MiB below 1 GiB.
fn format_bytes(bytes: u64) -> String {
    if bytes >= BYTES_PER_GIB {
        // A display figure: precision beyond one decimal is noise.
        #[expect(
            clippy::cast_precision_loss,
            reason = "the figure is rounded to one decimal for display"
        )]
        let gib = bytes as f64 / BYTES_PER_GIB as f64;
        format!("{gib:.1} GiB")
    } else {
        format!("{} MiB", bytes / BYTES_PER_MIB)
    }
}

/// Builds the host notice for entering `level`.
///
/// The body names ids and agent profiles only, never a session label, and one
/// line: the inbox collapses whitespace.
fn notice(
    level: MemoryLevel,
    crossed: &[Signal],
    sample: &HostSample,
    top: &[SessionMemory],
) -> NotificationCreateParams {
    let (severity, key, lead) = match level {
        MemoryLevel::Critical => (
            NotificationSeverity::Error,
            MEMORY_PRESSURE_CRITICAL_KEY,
            "Host memory critically low",
        ),
        _ => (
            NotificationSeverity::Warning,
            MEMORY_PRESSURE_WARNING_KEY,
            "Host memory low",
        ),
    };
    let title = format!(
        "{lead}: {} available ({}%)",
        format_bytes(sample.memory.available_bytes),
        sample.memory.available_percent()
    );
    let mut parts = vec![format!("Signals: {}.", join_signals(crossed))];
    if let Some(shmem) = sample.memory.shmem_bytes {
        parts.push(format!(
            "Shared memory and tmpfs (Shmem): {}; stopping processes does not free it.",
            format_bytes(shmem)
        ));
    }
    if top.is_empty() {
        parts.push("No live session reports memory.".to_owned());
    } else {
        let sessions: Vec<String> = top
            .iter()
            .map(|session| {
                format!(
                    "{} ({}) {}",
                    session.id.0,
                    session.agent,
                    format_bytes(session.usage.total_bytes())
                )
            })
            .collect();
        parts.push(format!(
            "Heaviest sessions by memory plus swap: {}.",
            sessions.join("; ")
        ));
    }
    let body = parts.join(" ");
    NotificationCreateParams {
        source: NotificationSource {
            provider: NOTICE_PROVIDER.to_owned(),
            provider_event: NOTICE_EVENT.to_owned(),
            host_local_source_id: NOTICE_EVENT.to_owned(),
        },
        kind: NotificationKind::System,
        severity,
        title,
        body,
        metadata: std::collections::BTreeMap::new(),
        session_id: None,
        agent_kind: None,
        source_id: None,
        retryable_admission: false,
        dedupe_key: Some(key.to_owned()),
        project_id: None,
    }
}

/// Builds the [`LiveSessionSource`] of a registry once it exists.
pub type LiveSourceFactory =
    Arc<dyn Fn(&SessionRegistry) -> Arc<dyn LiveSessionSource> + Send + Sync>;

/// What the daemon needs to start its watcher after the registry is built.
#[derive(Clone)]
pub struct MemoryRuntime {
    /// The `[memory_watch]` settings.
    pub settings: MemoryWatch,
    /// The state `doctor` reports; shared with the watcher.
    pub status: MemoryStatus,
    /// How to find the live sessions; `None` when the watcher does not run.
    pub live: Option<LiveSourceFactory>,
}

impl fmt::Debug for MemoryRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemoryRuntime")
            .field("settings", &self.settings)
            .field("status", &self.status)
            .field("live", &self.live.is_some())
            .finish()
    }
}

impl MemoryRuntime {
    /// Starts the watcher when this host can run one.
    ///
    /// A host without memory figures, a disabled watcher and a daemon whose
    /// workers are direct children have no `live` source and start nothing.
    pub fn spawn(
        self,
        tasks: &DaemonShutdown,
        sessions: &SessionRegistry,
        notifications: NotificationService,
    ) {
        let Some(live) = self.live else {
            return;
        };
        let sampler = match MemorySampler::host() {
            Ok(sampler) => sampler,
            Err(error) => {
                warn!(%error, "the host memory watcher cannot start");
                return;
            }
        };
        let watcher = MemoryWatcher::new(
            self.settings,
            sampler,
            live(sessions),
            notifications,
            self.status,
        );
        let _handle = spawn_memory_watcher(tasks, watcher);
    }
}

/// Spawns the sampling loop as a driver of `tasks`.
///
/// The first sample is taken at once; shutdown cancels the loop between ticks.
#[expect(
    clippy::must_use_candidate,
    reason = "the handle only stops the task before daemon shutdown does"
)]
pub fn spawn_memory_watcher(tasks: &DaemonShutdown, mut watcher: MemoryWatcher) -> DriverHandle {
    let shutdown = CancellationToken::new();
    let task_shutdown = shutdown.clone();
    let interval = watcher.settings.sample_interval;
    tasks.spawn(
        "memory_watch",
        Stage::Driver,
        move || shutdown.cancel(),
        async move {
            let mut ticks = tokio::time::interval(interval);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    () = task_shutdown.cancelled() => break,
                    _ = ticks.tick() => {
                        watcher.tick().await;
                    }
                }
            }
        },
    )
}
