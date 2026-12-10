//! Host memory pressure watching: thresholds, the single host notice, recovery
//! and what `doctor` reports.
//!
//! The watcher reads fixture files in the kernel's own `meminfo`,
//! `pressure/memory` and cgroup formats and learns its live sessions from a
//! fixed list, so each scenario steps it one sample at a time with no timer and
//! asserts what an inbox reader sees: the records of `notification.list`, the
//! broadcast events and the doctor checks.

// Rust guideline compliant 2026-12-10

use std::path::PathBuf;
use std::sync::Arc;

use pohunek_daemon::memory_bounds::ResolvedMemoryBounds;
use pohunek_daemon::memory_doctor::{
    EffectiveMemory, EffectiveMemoryFuture, EffectiveMemorySource, MemoryBackend, MemoryDiagnostics,
};
use pohunek_daemon::memory_watch::{
    LiveSession, LiveSessionSource, LiveSessionsFuture, MemoryLevel, MemoryStatus, MemoryWatcher,
    Transition,
};
use pohunek_daemon::notifications::NotificationService;
use pohunek_platform::memory::MemorySampler;
use pohunek_platform::process::ControlGroupPath;
use pohunek_platform::supervisor::MemoryLimits;
use pohunek_service_config::{MemoryWatch, DEFAULT_MEMORY_WATCH};
use protocol::{
    DoctorCheck, DoctorStatus, NotificationListParams, NotificationRecord, NotificationSeverity,
    NotificationStatus, SessionId,
};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;
const GIB: u64 = 1024 * MIB;

/// A host of 16 GiB with 8 GiB of swap and 3 GiB of `Shmem`.
const TOTAL: u64 = 16 * GIB;
const SWAP_TOTAL: u64 = 8 * GIB;
const SHMEM: u64 = 3 * GIB;

struct Host {
    root: tempfile::TempDir,
}

impl Host {
    fn new() -> Self {
        let root = pohunek_test_support::tempdir().expect("create a fixture root");
        std::fs::create_dir_all(root.path().join("proc/pressure")).expect("create proc");
        std::fs::create_dir_all(root.path().join("cgroup")).expect("create cgroup root");
        let host = Self { root };
        host.meminfo(TOTAL / 2, SWAP_TOTAL);
        host.pressure(0.5, 0.0);
        host
    }

    fn proc_root(&self) -> PathBuf {
        self.root.path().join("proc")
    }

    fn cgroup_root(&self) -> PathBuf {
        self.root.path().join("cgroup")
    }

    fn sampler(&self) -> MemorySampler {
        MemorySampler::with_roots(self.proc_root(), self.cgroup_root())
    }

    /// Writes `meminfo` with `available` bytes available and `swap_free` free.
    fn meminfo(&self, available: u64, swap_free: u64) {
        let text = format!(
            "MemTotal:       {} kB\nMemFree:        {} kB\nMemAvailable:   {} kB\nBuffers:           1024 kB\n\
             Cached:         {} kB\nSwapTotal:      {} kB\nSwapFree:       {} kB\nShmem:          {} kB\n",
            TOTAL / KIB,
            available / KIB / 2,
            available / KIB,
            available / KIB / 4,
            SWAP_TOTAL / KIB,
            swap_free / KIB,
            SHMEM / KIB,
        );
        std::fs::write(self.proc_root().join("meminfo"), text).expect("write meminfo");
    }

    /// Writes `meminfo` for a host without swap.
    fn meminfo_without_swap(&self, available: u64) {
        let text = format!(
            "MemTotal:       {} kB\nMemAvailable:   {} kB\nSwapTotal:      0 kB\nSwapFree:       0 kB\nShmem:          {} kB\n",
            TOTAL / KIB,
            available / KIB,
            SHMEM / KIB,
        );
        std::fs::write(self.proc_root().join("meminfo"), text).expect("write meminfo");
    }

    fn pressure(&self, some_avg60: f64, full_avg60: f64) {
        let text = format!(
            "some avg10=0.00 avg60={some_avg60:.2} avg300=0.00 total=123\n\
             full avg10=0.00 avg60={full_avg60:.2} avg300=0.00 total=45\n"
        );
        std::fs::write(self.proc_root().join("pressure/memory"), text).expect("write pressure");
    }

    fn without_pressure(&self) {
        std::fs::remove_file(self.proc_root().join("pressure/memory")).expect("remove pressure");
    }

    /// Creates a session cgroup holding `current` bytes and `swap` swapped out.
    fn cgroup(&self, name: &str, current: u64, swap: u64) -> ControlGroupPath {
        let path = format!("/user.slice/user@1000.service/pohunek-sessions.slice/{name}.service");
        let directory = self.cgroup_root().join(path.trim_start_matches('/'));
        std::fs::create_dir_all(&directory).expect("create the session cgroup");
        std::fs::write(directory.join("memory.current"), format!("{current}\n"))
            .expect("write memory.current");
        std::fs::write(directory.join("memory.swap.current"), format!("{swap}\n"))
            .expect("write memory.swap.current");
        ControlGroupPath::parse(path).expect("a valid control group")
    }

    fn remove_cgroup(&self, group: &ControlGroupPath) {
        std::fs::remove_dir_all(
            self.cgroup_root()
                .join(group.as_str().trim_start_matches('/')),
        )
        .expect("remove the session cgroup");
    }
}

#[derive(Debug)]
struct FixedSessions(Vec<LiveSession>);

impl LiveSessionSource for FixedSessions {
    fn live_sessions(&self) -> LiveSessionsFuture<'_> {
        Box::pin(async move { self.0.clone() })
    }
}

fn session(host: &Host, id: &str, agent: &str, current: u64, swap: u64) -> LiveSession {
    LiveSession {
        id: SessionId(id.to_owned()),
        agent: agent.to_owned(),
        control_group: host.cgroup(id, current, swap),
    }
}

/// Five sessions; by memory plus swap `s-3` > `s-5` > `s-1` > `s-4` > `s-2`.
fn five_sessions(host: &Host) -> Vec<LiveSession> {
    vec![
        session(host, "s-1", "claude", 2 * GIB, 0),
        session(host, "s-2", "codex", 100 * MIB, 0),
        session(host, "s-3", "claude", 4 * GIB, GIB),
        session(host, "s-4", "shell", GIB, 0),
        session(host, "s-5", "codex", 3 * GIB, 256 * MIB),
    ]
}

struct Fixture {
    host: Host,
    notifications: NotificationService,
    events: tokio::sync::broadcast::Receiver<Arc<protocol::Event>>,
    watcher: MemoryWatcher,
    status: MemoryStatus,
    _data: tempfile::TempDir,
}

impl Fixture {
    fn new(settings: MemoryWatch, sessions: impl FnOnce(&Host) -> Vec<LiveSession>) -> Self {
        let host = Host::new();
        let data = pohunek_test_support::tempdir().expect("create a data directory");
        let notifications = NotificationService::open(data.path()).expect("open the inbox");
        let events = notifications.subscribe();
        let status = MemoryStatus::new(true, None);
        let live = sessions(&host);
        let watcher = MemoryWatcher::new(
            settings,
            host.sampler(),
            Arc::new(FixedSessions(live)),
            notifications.clone(),
            status.clone(),
        );
        Self {
            host,
            notifications,
            events,
            watcher,
            status,
            _data: data,
        }
    }

    fn records(&self) -> Vec<NotificationRecord> {
        self.notifications
            .list(NotificationListParams::default())
            .expect("list the inbox")
            .notifications
    }

    /// The event names broadcast since the last call.
    fn drain_events(&mut self) -> Vec<String> {
        let mut names = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            names.push(event.event().to_owned());
        }
        names
    }

    async fn ticks(&mut self, count: usize) -> Vec<Transition> {
        let mut transitions = Vec::new();
        for _ in 0..count {
            transitions.push(self.watcher.tick().await);
        }
        transitions
    }
}

fn critical_available() -> u64 {
    // 4% of 16 GiB, below the 5% critical threshold.
    TOTAL * 4 / 100
}

fn warning_available() -> u64 {
    // 12% of 16 GiB: below the 15% warning threshold, above the 5% critical one.
    TOTAL * 12 / 100
}

#[tokio::test]
async fn a_critical_squeeze_raises_one_host_notice_naming_the_heaviest_sessions() {
    let mut fixture = Fixture::new(DEFAULT_MEMORY_WATCH, five_sessions);
    fixture.host.meminfo(critical_available(), SWAP_TOTAL);
    fixture.host.pressure(0.5, 0.0);

    let transitions = fixture
        .ticks(DEFAULT_MEMORY_WATCH.confirm_samples as usize)
        .await;

    assert!(
        matches!(
            transitions.last(),
            Some(Transition::Entered {
                to: MemoryLevel::Critical,
                ..
            })
        ),
        "{transitions:?}"
    );
    let records = fixture.records();
    assert_eq!(records.len(), 1, "{records:?}");
    let record = &records[0];
    assert_eq!(record.severity, NotificationSeverity::Error);
    assert_eq!(record.session_id, None);
    assert_eq!(
        record.dedupe_key.as_deref(),
        Some("memory_pressure:critical")
    );
    assert_eq!(record.source.provider, "pohunekd");
    assert!(record.title.contains("4%"), "{}", record.title);
    let body = &record.body;
    let position = |id: &str| body.find(id).unwrap_or_else(|| panic!("{id} in {body}"));
    assert!(position("s-3") < position("s-5"), "{body}");
    assert!(position("s-5") < position("s-1"), "{body}");
    assert!(!body.contains("s-4") && !body.contains("s-2"), "{body}");
    assert!(body.contains("3.0 GiB"), "Shmem is named: {body}");
    assert!(body.contains("available memory 4%"), "{body}");
    assert_eq!(
        fixture.drain_events(),
        vec!["notification_created".to_owned()]
    );
    assert_eq!(fixture.status.snapshot().level, MemoryLevel::Critical);
}

#[tokio::test]
async fn one_low_sample_is_debounced_and_a_sustained_level_stays_one_record() {
    let mut fixture = Fixture::new(DEFAULT_MEMORY_WATCH, five_sessions);

    fixture.host.meminfo(warning_available(), SWAP_TOTAL);
    fixture.ticks(1).await;
    fixture.host.meminfo(TOTAL / 2, SWAP_TOTAL);
    fixture.ticks(3).await;
    assert!(fixture.records().is_empty(), "a single low sample is noise");
    assert!(fixture.drain_events().is_empty());

    fixture.host.meminfo(warning_available(), SWAP_TOTAL);
    let transitions = fixture.ticks(10).await;
    let entered = transitions
        .iter()
        .filter(|transition| matches!(transition, Transition::Entered { .. }))
        .count();
    assert_eq!(entered, 1, "{transitions:?}");
    let records = fixture.records();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].severity, NotificationSeverity::Warning);
    assert_eq!(
        records[0].dedupe_key.as_deref(),
        Some("memory_pressure:warning")
    );
    assert_eq!(
        fixture.drain_events(),
        vec!["notification_created".to_owned()],
        "ten sustained samples change nothing after the first record"
    );
}

#[tokio::test]
async fn escalation_acknowledges_the_warning_and_recovery_acknowledges_the_rest() {
    let mut fixture = Fixture::new(DEFAULT_MEMORY_WATCH, five_sessions);

    fixture.host.meminfo(warning_available(), SWAP_TOTAL);
    fixture.ticks(2).await;
    fixture.host.meminfo(critical_available(), SWAP_TOTAL);
    fixture.ticks(2).await;

    let by_key = |records: &[NotificationRecord], key: &str| {
        records
            .iter()
            .find(|record| record.dedupe_key.as_deref() == Some(key))
            .cloned()
            .unwrap_or_else(|| panic!("a record under {key} in {records:?}"))
    };
    let records = fixture.records();
    assert_eq!(records.len(), 2, "{records:?}");
    let warning = by_key(&records, "memory_pressure:warning");
    assert_eq!(warning.status, NotificationStatus::Acknowledged);
    assert!(warning.acked_at.is_some());
    let critical = by_key(&records, "memory_pressure:critical");
    assert_eq!(critical.status, NotificationStatus::Unread);
    let events = fixture.drain_events();
    assert_eq!(
        events,
        vec![
            "notification_created".to_owned(),
            "notification_created".to_owned(),
            "notification_updated".to_owned()
        ],
        "{events:?}"
    );

    // Back to a healthy host: the critical notice is acknowledged too.
    fixture.host.meminfo(TOTAL / 2, SWAP_TOTAL);
    fixture.ticks(1).await;
    let critical = by_key(&fixture.records(), "memory_pressure:critical");
    assert_eq!(critical.status, NotificationStatus::Acknowledged);
    assert_eq!(fixture.status.snapshot().level, MemoryLevel::Normal);
}

#[tokio::test]
async fn a_level_clears_only_past_the_margin() {
    let mut fixture = Fixture::new(DEFAULT_MEMORY_WATCH, five_sessions);
    fixture.host.meminfo(warning_available(), SWAP_TOTAL);
    fixture.ticks(2).await;
    assert_eq!(fixture.records().len(), 1);
    fixture.drain_events();

    // 17% is above the 15% warning threshold but inside its 5-point margin.
    fixture.host.meminfo(TOTAL * 17 / 100, SWAP_TOTAL);
    fixture.ticks(3).await;
    let records = fixture.records();
    assert_eq!(records[0].status, NotificationStatus::Unread, "{records:?}");
    assert!(fixture.drain_events().is_empty());

    // 21% is past the margin.
    fixture.host.meminfo(TOTAL * 21 / 100, SWAP_TOTAL);
    fixture.ticks(1).await;
    let records = fixture.records();
    assert_eq!(
        records[0].status,
        NotificationStatus::Acknowledged,
        "{records:?}"
    );
    assert!(records[0].acked_at.is_some());
    assert_eq!(
        fixture.drain_events(),
        vec!["notification_updated".to_owned()]
    );
}

#[tokio::test]
async fn pressure_stall_and_swap_signals_count_and_are_skipped_when_absent() {
    // Without PSI the meminfo signal still fires, and doctor says PSI is absent.
    let mut fixture = Fixture::new(DEFAULT_MEMORY_WATCH, five_sessions);
    fixture.host.without_pressure();
    fixture.host.meminfo(critical_available(), SWAP_TOTAL);
    fixture.ticks(2).await;
    assert_eq!(fixture.records().len(), 1);
    let diagnostics = diagnostics(&fixture.status, MemoryBackend::Unsupervised);
    let check = named(&diagnostics.checks().await, "memory_pressure");
    assert_eq!(check.status, DoctorStatus::Warn);
    assert!(check.detail.contains("PSI"), "{}", check.detail);

    // Pressure stall information alone raises a warning.
    let mut fixture = Fixture::new(DEFAULT_MEMORY_WATCH, five_sessions);
    fixture.host.pressure(35.0, 0.0);
    fixture.ticks(2).await;
    let records = fixture.records();
    assert_eq!(records.len(), 1, "{records:?}");
    assert!(
        records[0].body.contains("memory pressure some avg60 35.0%"),
        "{}",
        records[0].body
    );

    // A host without swap never divides by its zero size and raises nothing
    // from swap; free swap at zero on a host that has swap is critical.
    let mut fixture = Fixture::new(DEFAULT_MEMORY_WATCH, five_sessions);
    fixture.host.meminfo_without_swap(TOTAL / 2);
    fixture.ticks(3).await;
    assert!(fixture.records().is_empty());
    fixture.host.meminfo(TOTAL / 2, 0);
    fixture.ticks(2).await;
    let records = fixture.records();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].severity, NotificationSeverity::Error);
}

#[tokio::test]
async fn an_unreadable_sample_or_a_vanished_session_never_stops_the_watcher() {
    let mut fixture = Fixture::new(DEFAULT_MEMORY_WATCH, five_sessions);
    // A meminfo without MemAvailable is a failed sample: no record, no panic.
    std::fs::write(
        fixture.host.proc_root().join("meminfo"),
        "MemTotal:       16777216 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n",
    )
    .expect("write a damaged meminfo");
    let transitions = fixture.ticks(3).await;
    assert!(transitions
        .iter()
        .all(|transition| *transition == Transition::Unchanged));
    assert!(fixture.records().is_empty());
    let snapshot = fixture.status.snapshot();
    assert!(snapshot.last_error.is_some(), "{snapshot:?}");
    let diagnostics = diagnostics(&fixture.status, MemoryBackend::Unsupervised);
    let check = named(&diagnostics.checks().await, "memory_pressure");
    assert_eq!(check.status, DoctorStatus::Warn);
    assert!(check.detail.contains("failed"), "{}", check.detail);

    // The next healthy sample recovers, and a session whose cgroup vanished
    // between listing and reading is skipped while the others are ranked.
    fixture.host.meminfo(critical_available(), SWAP_TOTAL);
    let gone =
        ControlGroupPath::parse("/user.slice/user@1000.service/pohunek-sessions.slice/s-3.service")
            .expect("a valid control group");
    fixture.host.remove_cgroup(&gone);
    fixture.ticks(2).await;
    let records = fixture.records();
    assert_eq!(records.len(), 1, "{records:?}");
    let body = &records[0].body;
    assert!(!body.contains("s-3"), "{body}");
    assert!(body
        .find("s-5")
        .is_some_and(|five| body.find("s-1") > Some(five)));
    assert_eq!(fixture.status.snapshot().last_error, None);
}

#[tokio::test]
async fn host_notices_are_retained_while_open_and_never_count_as_session_attention() {
    let mut fixture = Fixture::new(DEFAULT_MEMORY_WATCH, five_sessions);
    fixture.host.meminfo(warning_available(), SWAP_TOTAL);
    fixture.ticks(2).await;
    fixture.host.meminfo(critical_available(), SWAP_TOTAL);
    fixture.ticks(2).await;
    assert_eq!(fixture.records().len(), 2);

    // A sweep far past the lifetime of a resolved record removes the
    // acknowledged warning and keeps the open critical one.
    let ttl = fixture.notifications.settings().record_ttl_secs;
    let later = time::OffsetDateTime::now_utc()
        + time::Duration::seconds(i64::try_from(ttl).expect("a sane ttl") + 60);
    let outcome = fixture
        .notifications
        .run_retention_at(later)
        .expect("sweep the inbox");
    assert_eq!(outcome.removed, 1, "{outcome:?}");
    let records = fixture.records();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(
        records[0].dedupe_key.as_deref(),
        Some("memory_pressure:critical")
    );

    // An open host notice never keeps a session from idle handling.
    for id in ["s-1", "s-3", "unrelated"] {
        assert!(
            !fixture
                .notifications
                .has_active_attention(&SessionId(id.to_owned())),
            "{id}"
        );
    }
}

#[tokio::test]
async fn a_restarted_daemon_acknowledges_the_notices_a_previous_run_left_open() {
    let mut fixture = Fixture::new(DEFAULT_MEMORY_WATCH, five_sessions);
    fixture.host.meminfo(critical_available(), SWAP_TOTAL);
    fixture.ticks(2).await;
    assert_eq!(fixture.records()[0].status, NotificationStatus::Unread);

    // A new watcher over the same inbox starts at a healthy level.
    fixture.host.meminfo(TOTAL / 2, SWAP_TOTAL);
    let mut restarted = MemoryWatcher::new(
        DEFAULT_MEMORY_WATCH,
        fixture.host.sampler(),
        Arc::new(FixedSessions(Vec::new())),
        fixture.notifications.clone(),
        MemoryStatus::new(true, None),
    );
    restarted.tick().await;
    assert_eq!(
        fixture.records()[0].status,
        NotificationStatus::Acknowledged
    );

    // A daemon restarted while the host is still squeezed raises its own
    // notice and leaves exactly one open: the one from the previous run is
    // acknowledged, not duplicated.
    fixture.host.meminfo(warning_available(), SWAP_TOTAL);
    fixture.ticks(2).await;
    let mut restarted = MemoryWatcher::new(
        DEFAULT_MEMORY_WATCH,
        fixture.host.sampler(),
        Arc::new(FixedSessions(Vec::new())),
        fixture.notifications.clone(),
        MemoryStatus::new(true, None),
    );
    for _ in 0..DEFAULT_MEMORY_WATCH.confirm_samples {
        restarted.tick().await;
    }
    let open: Vec<_> = fixture
        .records()
        .into_iter()
        .filter(|record| record.status == NotificationStatus::Unread)
        .collect();
    assert_eq!(open.len(), 1, "{open:?}");
    assert_eq!(
        open[0].dedupe_key.as_deref(),
        Some("memory_pressure:warning")
    );
}

#[tokio::test]
async fn falling_from_critical_to_warning_leaves_one_open_warning() {
    let mut fixture = Fixture::new(DEFAULT_MEMORY_WATCH, five_sessions);
    fixture.host.meminfo(critical_available(), SWAP_TOTAL);
    fixture.ticks(2).await;
    fixture.host.meminfo(warning_available(), SWAP_TOTAL);
    let transitions = fixture.ticks(1).await;
    assert!(
        matches!(
            transitions.as_slice(),
            [Transition::Cleared {
                from: MemoryLevel::Critical,
                to: MemoryLevel::Warning,
                ..
            }]
        ),
        "{transitions:?}"
    );
    let records = fixture.records();
    let open: Vec<_> = records
        .iter()
        .filter(|record| record.status == NotificationStatus::Unread)
        .collect();
    assert_eq!(open.len(), 1, "{records:?}");
    assert_eq!(
        open[0].dedupe_key.as_deref(),
        Some("memory_pressure:warning")
    );
    assert_eq!(open[0].severity, NotificationSeverity::Warning);
    assert_eq!(fixture.status.snapshot().level, MemoryLevel::Warning);
}

/// The configured thresholds decide: a stricter warning level fires where the
/// default does not.
#[tokio::test]
async fn configured_thresholds_replace_the_defaults() {
    let settings = MemoryWatch {
        available_warn_percent: 40,
        confirm_samples: 1,
        ..DEFAULT_MEMORY_WATCH
    };
    let mut fixture = Fixture::new(settings, five_sessions);
    fixture.host.meminfo(TOTAL * 30 / 100, SWAP_TOTAL);
    fixture.ticks(1).await;
    let records = fixture.records();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].severity, NotificationSeverity::Warning);
}

#[derive(Debug)]
struct FixedEffective(Result<EffectiveMemory, String>);

impl EffectiveMemorySource for FixedEffective {
    fn read(&self) -> EffectiveMemoryFuture<'_> {
        Box::pin(async move { self.0.clone() })
    }
}

fn diagnostics(status: &MemoryStatus, backend: MemoryBackend) -> MemoryDiagnostics {
    MemoryDiagnostics::new(
        ResolvedMemoryBounds {
            session: MemoryLimits::NONE,
            slice: MemoryLimits::NONE,
        },
        backend,
        status.clone(),
    )
}

fn named(checks: &[DoctorCheck], name: &str) -> DoctorCheck {
    checks
        .iter()
        .find(|check| check.name == name)
        .cloned()
        .unwrap_or_else(|| panic!("a `{name}` check in {checks:?}"))
}

fn bounds() -> ResolvedMemoryBounds {
    ResolvedMemoryBounds {
        session: MemoryLimits {
            high: Some(8 * GIB),
            max: Some(12 * GIB),
            swap_max: Some(4 * GIB),
        },
        slice: MemoryLimits {
            high: Some(40 * GIB),
            max: Some(48 * GIB),
            swap_max: None,
        },
    }
}

async fn bounds_check(resolved: ResolvedMemoryBounds, effective: EffectiveMemory) -> DoctorCheck {
    let backend = MemoryBackend::Systemd(Arc::new(FixedEffective(Ok(effective))));
    let diagnostics = MemoryDiagnostics::new(resolved, backend, MemoryStatus::new(true, None));
    named(&diagnostics.checks().await, "memory_bounds")
}

#[tokio::test]
async fn doctor_compares_the_configured_bounds_with_the_ones_the_manager_applies() {
    let resolved = bounds();
    let matching = EffectiveMemory {
        slice: Some(resolved.slice),
        workers: vec![resolved.session, resolved.session],
        controller_delegated: Some(true),
    };

    let check = bounds_check(resolved, matching.clone()).await;
    assert_eq!(check.status, DoctorStatus::Ok, "{}", check.detail);
    assert!(
        check.detail.contains(&(12 * GIB).to_string()),
        "the bounds in effect are listed in bytes: {}",
        check.detail
    );

    let check = bounds_check(
        resolved,
        EffectiveMemory {
            controller_delegated: Some(false),
            ..matching.clone()
        },
    )
    .await;
    assert_eq!(check.status, DoctorStatus::Warn);
    assert!(check.detail.contains("not enforced"), "{}", check.detail);

    let check = bounds_check(
        resolved,
        EffectiveMemory {
            slice: Some(MemoryLimits::NONE),
            ..matching.clone()
        },
    )
    .await;
    assert_eq!(check.status, DoctorStatus::Warn);
    assert!(check.detail.contains("sessions slice"), "{}", check.detail);

    let check = bounds_check(
        resolved,
        EffectiveMemory {
            workers: vec![resolved.session, MemoryLimits::NONE, MemoryLimits::NONE],
            ..matching
        },
    )
    .await;
    assert_eq!(check.status, DoctorStatus::Warn);
    assert!(
        check.detail.contains("2 of 3 live workers") && check.detail.contains("new worker"),
        "{}",
        check.detail
    );
}

#[tokio::test]
async fn doctor_reports_no_bounds_configured_and_other_backends() {
    let none = ResolvedMemoryBounds {
        session: MemoryLimits::NONE,
        slice: MemoryLimits::NONE,
    };
    let unbounded = EffectiveMemory {
        slice: None,
        workers: vec![MemoryLimits::NONE],
        controller_delegated: Some(true),
    };
    let check = bounds_check(none, unbounded).await;
    assert_eq!(check.status, DoctorStatus::Ok, "{}", check.detail);
    assert!(
        check.detail.contains("no memory bounds"),
        "{}",
        check.detail
    );

    // A slice still carrying an earlier configuration's bounds is reported.
    let check = bounds_check(
        none,
        EffectiveMemory {
            slice: Some(bounds().slice),
            workers: Vec::new(),
            controller_delegated: Some(true),
        },
    )
    .await;
    assert_eq!(check.status, DoctorStatus::Warn, "{}", check.detail);

    for (backend, expected) in [
        (MemoryBackend::Launchd, "launchd enforces no per-job"),
        (MemoryBackend::Unsupervised, "direct children"),
    ] {
        let diagnostics = MemoryDiagnostics::new(bounds(), backend, MemoryStatus::new(true, None));
        let check = named(&diagnostics.checks().await, "memory_bounds");
        assert_eq!(check.status, DoctorStatus::Ok);
        assert!(check.detail.contains(expected), "{}", check.detail);
    }

    let unreadable = MemoryBackend::Systemd(Arc::new(FixedEffective(Err("bus gone".to_owned()))));
    let diagnostics = MemoryDiagnostics::new(bounds(), unreadable, MemoryStatus::new(true, None));
    let check = named(&diagnostics.checks().await, "memory_bounds");
    assert_eq!(check.status, DoctorStatus::Warn);
    assert!(check.detail.contains("bus gone"), "{}", check.detail);
}

#[tokio::test]
async fn doctor_reports_the_level_and_a_disabled_watcher() {
    let mut fixture = Fixture::new(DEFAULT_MEMORY_WATCH, five_sessions);
    let diagnostics = diagnostics(&fixture.status, MemoryBackend::Unsupervised);

    let check = named(&diagnostics.checks().await, "memory_pressure");
    assert_eq!(check.status, DoctorStatus::Ok, "{}", check.detail);
    assert!(check.detail.contains("waiting"), "{}", check.detail);

    fixture.ticks(1).await;
    let check = named(&diagnostics.checks().await, "memory_pressure");
    assert_eq!(check.status, DoctorStatus::Ok, "{}", check.detail);
    assert!(check.detail.contains("level normal"), "{}", check.detail);

    fixture.host.meminfo(warning_available(), SWAP_TOTAL);
    fixture.ticks(2).await;
    let check = named(&diagnostics.checks().await, "memory_pressure");
    assert_eq!(check.status, DoctorStatus::Warn);
    assert!(check.detail.contains("level warning"), "{}", check.detail);
    assert!(check.detail.contains("12%"), "{}", check.detail);

    let disabled = MemoryStatus::new(false, Some("disabled by [memory_watch] enabled = false."));
    let diagnostics = MemoryDiagnostics::new(bounds(), MemoryBackend::Unsupervised, disabled);
    let check = named(&diagnostics.checks().await, "memory_pressure");
    assert_eq!(check.status, DoctorStatus::Ok);
    assert!(check.detail.contains("disabled"), "{}", check.detail);
}
