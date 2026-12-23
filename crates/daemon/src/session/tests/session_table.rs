//! Who may hold the registry's session table and who waits for it.
//!
//! Readers run side by side: `session.list`, `session.inspect` and
//! `session.detection` answer while another reader holds the table. A writer
//! still excludes them, and a procwatch foreground probe never holds the table
//! while it blocks.

use super::*;

/// Lets the spawned tasks of the current-thread test runtime run until each
/// one finishes or parks.
async fn let_spawned_tasks_park() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

/// `session.list`, `session.inspect` and `session.detection` of a session
/// answer while another reader holds the session table.
#[tokio::test]
async fn read_requests_answer_while_another_reader_holds_the_session_table() {
    let (registry, _data, _logs) = retention_registry("read-beside-reader");
    let session = exited_session(&registry, None).await;
    // Recording an exit goes on after the state turns terminal and takes the
    // table for writing, and a queued writer holds back every later reader.
    registry.settled(&session.id).await;
    let reader = registry.inner.sessions.read().await;

    let listed = guard(
        "session.list while another reader holds the table",
        registry.list(),
    )
    .await;
    assert!(
        listed.iter().any(|info| info.id == session.id),
        "{listed:?}"
    );
    let inspected = guard(
        "session.inspect while another reader holds the table",
        registry.inspect(&session.id),
    )
    .await
    .expect("inspect the session");
    assert_eq!(inspected.id, session.id);
    // An exited session has no live detector; the refusal still comes from
    // its entry, read beside the held reader.
    guard(
        "session.detection while another reader holds the table",
        registry.detection(&session.id),
    )
    .await
    .expect_err("an exited session has no live detector");

    drop(reader);
}

/// A writer holding the session table keeps `session.list` waiting until it
/// releases the table; the list then answers.
#[tokio::test]
async fn a_list_waits_while_a_writer_holds_the_session_table() {
    let (registry, _data, _logs) = retention_registry("list-behind-writer");
    let session = exited_session(&registry, None).await;
    let writer = registry.hold_sessions_for_test().await;

    let list = tokio::spawn({
        let registry = registry.clone();
        async move { registry.list().await }
    });
    let_spawned_tasks_park().await;
    assert!(
        !list.is_finished(),
        "session.list answered while a writer held the table"
    );

    drop(writer);
    let listed = guard("session.list once the writer released the table", list)
        .await
        .expect("the list task ends");
    assert!(
        listed.iter().any(|info| info.id == session.id),
        "{listed:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreground_probe_does_not_hold_global_session_lock() {
    let (registry, inspector, created) = mock_procwatch_registry("foreground-lock").await;
    inspector.set_descendants(created.pid, Vec::new());
    inspector.set_foreground_group(created.pid, Some(created.pid));
    let block = inspector.block_foreground();
    let _release_guard = ForegroundReleaseGuard(Arc::clone(&block));
    let scan_registry = registry.clone();
    let scan_id = created.id.clone();
    let root_pid = created.pid;
    let runtime = tokio::runtime::Handle::current();
    // The probe deliberately blocks synchronously; keep it off Tokio's worker pool.
    let scan = std::thread::spawn(move || {
        runtime.block_on(scan_registry.rescan_procwatch_at(&scan_id, root_pid, Instant::now()));
    });

    let entered = tokio::time::timeout(HANG_GUARD, async {
        while !block.entered.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
    })
    .await;

    let inspected = if entered.is_ok() {
        Some(tokio::time::timeout(HANG_GUARD, registry.inspect(&created.id)).await)
    } else {
        None
    };

    block.release();
    let scan_result = scan.join();
    entered.expect("foreground probe should start");
    inspected
        .expect("inspect was attempted")
        .expect("inspect must not wait for foreground probe")
        .expect("inspect session");
    scan_result.expect("foreground rescan thread");
    registry.stop(&created.id).await.expect("stop the session");
}
