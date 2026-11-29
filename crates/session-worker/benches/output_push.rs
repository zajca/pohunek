//! Criterion harness of the `OutputHub::push` hot path (M-HOTPATH, issue #2247).
//!
//! One PTY read enters the worker through `OutputHub::push`; this benchmark
//! prints a statistically stable per-push wall-time cost for the push itself
//! and for the marginal cost of the subscriber kinds the relay serves:
//!
//! - no subscriber: the ring, terminal feed and bookkeeping only;
//! - output subscribers: each push delivers one chunk per subscriber, drained
//!   in the same iteration (the per-read relay cost);
//! - one repaint subscriber: a subscriber that fell behind overflows its
//!   queue on every push, so every push builds a terminal snapshot for the
//!   gap recovery (the lazy-snapshot cost PR #2242 traded against).
//!
//! Run with the repository's documented command (see `docs/development.md`,
//! "Benchmarks"):
//!
//! ```text
//! cargo bench -p pohunek-session-worker --bench output_push
//! ```
//!
//! The default build links the `libghostty` screen model, so export
//! `LIBGHOSTTY_VT_DIR` as described in `docs/development.md` first. A change
//! that touches a measured hot path attaches a before/after run of this
//! command to its pull request; CI does not gate on the timings.

// Rust guideline compliant 2026-11-29

use std::time::Duration;

use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};

use pohunek_session_worker::OutputHub;

/// Retained output bytes of the hub. Matches the measurement scenario of
/// `tests/output_path_cost.rs` so the two harnesses stay comparable.
const HISTORY_BYTES: usize = 1 << 20;

/// Queued bytes per subscriber of the hub for the drained cases: a subscriber
/// that keeps up never overflows, so the repaint path stays out of those
/// cases.
const DRAINED_SUBSCRIBER_BYTES: usize = 4 << 20;

/// Queued bytes per subscriber of the repaint case: half of one payload, so a
/// single push overflows the queue and every push pays the terminal-snapshot
/// gap recovery.
const REPAINT_SUBSCRIBER_BYTES: usize = 2 * 1024;

/// Terminal rows of the hub.
const ROWS: u16 = 50;

/// Terminal columns of the hub.
const COLS: u16 = 200;

/// Printable bytes forming one 4 KiB read, the per-read size the PTY relay
/// loop is sized for.
const PAYLOAD_4K: usize = 4 * 1024;

/// Printable bytes forming one 256 KiB read, the burst size that spans
/// several ring pages.
const PAYLOAD_256K: usize = 256 * 1024;

/// Live output subscribers of the drained fan-out case.
const FANOUT_SUBSCRIBERS: usize = 32;

/// Warms the ring so the measured pushes never allocate its backing storage.
fn warm_ring(hub: &OutputHub, payload: &[u8]) {
    // One full history: after 1 MiB of pushes the ring's `VecDeque` has
    // reached its limit and every further push is a stable overwrite.
    let warm = HISTORY_BYTES / payload.len().max(1) + 1;
    for _ in 0..warm {
        hub.push(payload).expect("warm-up push");
    }
}

/// Subscribes `count` output subscribers and consumes their replay markers.
fn subscribe_output(
    runtime: &tokio::runtime::Runtime,
    hub: &OutputHub,
    count: usize,
) -> Vec<pohunek_session_worker::OutputSubscriber> {
    let mut subscribers = Vec::with_capacity(count);
    for _ in 0..count {
        let mut subscriber = hub.subscribe(Some(hub.next_offset())).expect("subscribe");
        // `subscribe(Some(..))` queues one empty replay marker; drain it here
        // so the first measured `recv` is the push's own event, not one lag.
        runtime.block_on(async {
            let event = subscriber.recv().await.expect("replay marker event");
            assert!(
                matches!(event, pohunek_session_worker::OutputEvent::Replay(_)),
                "the subscription seed is a replay marker"
            );
        });
        subscribers.push(subscriber);
    }
    subscribers
}

/// Benchmarks the plain push cost without subscribers.
fn bench_push_alone(c: &mut Criterion) {
    let mut group = c.benchmark_group("OutputHub::push");
    for (label, payload_bytes) in [("4KiB", PAYLOAD_4K), ("256KiB", PAYLOAD_256K)] {
        let payload = vec![b'x'; payload_bytes];
        group.throughput(Throughput::Bytes(payload_bytes as u64));
        group.bench_function(BenchmarkId::new("no_subscriber", label), |b| {
            let hub = OutputHub::new(HISTORY_BYTES, DRAINED_SUBSCRIBER_BYTES, ROWS, COLS)
                .expect("create hub");
            warm_ring(&hub, &payload);
            b.iter(|| hub.push(&payload).expect("push"));
        });
    }
    group.finish();
}

/// Benchmarks the per-read relay cost of `count` drained output subscribers.
fn bench_push_drained(c: &mut Criterion, count: usize) {
    let payload = vec![b'x'; PAYLOAD_4K];
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("current-thread runtime");
    let mut group = c.benchmark_group("OutputHub::push");
    group.throughput(Throughput::Bytes(PAYLOAD_4K as u64));
    group.bench_function(BenchmarkId::new("output_subscribers_drained", count), |b| {
        let hub = OutputHub::new(HISTORY_BYTES, DRAINED_SUBSCRIBER_BYTES, ROWS, COLS)
            .expect("create hub");
        warm_ring(&hub, &payload);
        let mut subscribers = subscribe_output(&runtime, &hub, count);
        b.iter(|| {
            runtime.block_on(async {
                hub.push(&payload).expect("push");
                for subscriber in &mut subscribers {
                    subscriber.recv().await.expect("event");
                }
            });
        });
    });
    group.finish();
}

/// Benchmarks one never-drained subscriber whose queue overflows on every
/// push, so each push pays the terminal-snapshot repaint recovery.
fn bench_push_repaint(c: &mut Criterion) {
    let payload = vec![b'x'; PAYLOAD_4K];
    let mut group = c.benchmark_group("OutputHub::push");
    group.throughput(Throughput::Bytes(PAYLOAD_4K as u64));
    group.bench_function(BenchmarkId::new("repaint_subscriber", 1), |b| {
        let hub = OutputHub::new(HISTORY_BYTES, REPAINT_SUBSCRIBER_BYTES, ROWS, COLS)
            .expect("create hub");
        warm_ring(&hub, &payload);
        let mut subscriber = hub.subscribe_terminal_snapshot();
        // Consume the seed snapshot so the measured pushes only pay the
        // per-push repaint, not the initial one.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("seed runtime");
        runtime.block_on(async {
            loop {
                let event = tokio::time::timeout(Duration::from_secs(5), subscriber.recv())
                    .await
                    .expect("seed snapshot events arrive")
                    .expect("seed event");
                if matches!(
                    event,
                    pohunek_session_worker::OutputEvent::TerminalSnapshot(chunk)
                        if chunk.offset + chunk.bytes.len() == chunk.total_bytes
                ) {
                    break;
                }
            }
        });
        b.iter(|| hub.push(&payload).expect("push"));
    });
    group.finish();
}

criterion_group!(
    benches,
    bench_push_alone,
    bench_push_one_subscriber,
    bench_push_fanout_subscribers,
    bench_push_repaint
);
criterion_main!(benches);

/// Drained case with one output subscriber.
fn bench_push_one_subscriber(c: &mut Criterion) {
    bench_push_drained(c, 1);
}

/// Drained fan-out case with 32 output subscribers.
fn bench_push_fanout_subscribers(c: &mut Criterion) {
    bench_push_drained(c, FANOUT_SUBSCRIBERS);
}
