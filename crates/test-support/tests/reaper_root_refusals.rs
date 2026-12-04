//! Integration tests: the test reaper refuses an implausible sweep root before
//! it signals any process, and the armed helper carries the owner's canonical
//! home through `POHUNEK_REAPER_HOME`.
//!
//! Each refusal scenario runs the real `pohunek-test-reaper` binary end to end:
//! the root's lock is held, the helper blocks on it, the lock is released, and
//! the helper resolves its link argument back to the root and refuses it. A
//! sleeper under the root, a sleeper under a nested directory, and a shell with
//! a sleep child all keep their start identities, so the refusal happened
//! before anything was removed. Every scenario hands the helper its own process
//! directory as `POHUNEK_REAPER_SCOPE`, so a sweep that runs when the refusal
//! should have fired can only signal the processes this test started. One more
//! scenario proves that scope directly: a foreign process outside the scope
//! keeps its start identity while the scoped process is swept.

#![cfg(unix)]

#[path = "support/reaper.rs"]
mod reaper_support;
#[path = "support/refusal.rs"]
mod refusal_support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use pohunek_test_support::owner::{try_scoped_identities, OWNER_LOCK_FILE};
use pohunek_test_support::tempdir;
use pohunek_test_support::wait::poll_until;

use reaper_support::{owner_link, Sleeper};
use refusal_support::{create_lock, reaped_status, ProcessTree};

/// Spawns every kind of process the sweep criterion selects: two direct
/// sleepers (one under a nested directory) and a shell with a sleep child.
fn spawn_scoped_processes(root: &Path) -> (Sleeper, Sleeper, ProcessTree) {
    let nested = root.join("nested");
    fs::create_dir(&nested).expect("create the nested directory");
    (
        Sleeper::spawn(root),
        Sleeper::spawn(&nested),
        ProcessTree::spawn(root),
    )
}

/// Asserts that a refused sweep left every scoped process and the sentinel file
/// exactly as they were.
fn assert_refused_before_removal(
    lock_path: &Path,
    process_dir: &Path,
    home: Option<&Path>,
    context: &str,
) {
    let sentinel = process_dir.join("refusal-sentinel");
    fs::write(&sentinel, b"untouched").expect("write the refusal sentinel");
    let (mut direct, mut nested, mut tree) = spawn_scoped_processes(process_dir);

    let status = reaped_status(lock_path, home, Some(process_dir));

    assert_eq!(
        status.code(),
        Some(1),
        "{context}: the helper must refuse the root and fail: {status:?}"
    );
    assert_eq!(
        fs::read(&sentinel).expect("read the refusal sentinel"),
        b"untouched",
        "{context}: the refusal must happen before anything is removed"
    );
    direct.assert_alive(context);
    nested.assert_alive(context);
    tree.assert_all_alive(context);
}

#[test]
fn the_reaper_refuses_the_armed_home_before_it_removes_anything() {
    let root = tempdir().expect("private home as the sweep root");
    let root = fs::canonicalize(root.path()).expect("canonical home root");
    let lock_path = root.join(OWNER_LOCK_FILE);
    let _lock = create_lock(&lock_path);

    assert_refused_before_removal(&lock_path, &root, Some(&root), "armed home root");
}

/// A root that is an ancestor of the armed home must be refused too: sweeping
/// it would take the home's processes down with everything else under it.
#[test]
fn the_reaper_refuses_an_enclosing_home_root_before_it_removes_anything() {
    let root = tempdir().expect("enclosing sweep root");
    let root = fs::canonicalize(root.path()).expect("canonical enclosing root");
    let home = root.join("home");
    fs::create_dir(&home).expect("create the home below the root");
    let lock_path = root.join(OWNER_LOCK_FILE);
    let _lock = create_lock(&lock_path);

    assert_refused_before_removal(&lock_path, &root, Some(&home), "enclosing home root");
}

/// `/var` encloses the refused `/var/tmp`, so it must be refused as well. The
/// check reads no process table and signals nothing, so it is safe to run on
/// the shared host root.
#[test]
fn an_enclosing_var_root_is_refused() {
    let error = try_scoped_identities(Path::new("/var"))
        .expect_err("a root that encloses /var/tmp must be refused");
    assert_eq!(
        error.kind(),
        std::io::ErrorKind::InvalidInput,
        "the refusal names the implausible root: {error}"
    );
}

/// A sweep signals only the processes under its scope: the scoped process ends,
/// a process outside the scope keeps its start identity. This is what lets the
/// `/tmp` and `/var/tmp` refusal scenarios run the real helper without risking
/// an unrelated process under the host's temporary directory.
#[test]
fn the_reaper_signals_only_processes_under_its_scope() {
    let root = tempdir().expect("private sweep root");
    let root = fs::canonicalize(root.path()).expect("canonical sweep root");
    let scoped = root.join("scoped");
    fs::create_dir(&scoped).expect("create the scoped directory");
    let lock_path = root.join(OWNER_LOCK_FILE);
    let _lock = create_lock(&lock_path);

    let mut inside = Sleeper::spawn(&scoped);
    let mut outside = Sleeper::spawn(&root);

    // No home to refuse and a root that is not refused, so the helper sweeps.
    let status = reaped_status(&lock_path, None, Some(&scoped));
    assert_eq!(
        status.code(),
        Some(0),
        "the helper must sweep the private root: {status:?}"
    );
    inside.wait_until_gone("the scoped sleeper to end");
    outside.assert_alive("a process outside the scope");
}

#[test]
fn the_reaper_refuses_the_tmp_root_before_it_removes_anything() {
    let tmp_root = Path::new("/tmp");
    let lock = tempfile::Builder::new()
        .prefix("pohunek-reaper-tmp-lock-")
        .tempfile_in(tmp_root)
        .expect("temporary owner lock under /tmp");
    let processes = tempfile::Builder::new()
        .prefix("pohunek-reaper-tmp-processes-")
        .tempdir_in(tmp_root)
        .expect("process directory under /tmp");

    assert_refused_before_removal(lock.path(), processes.path(), None, "/tmp root");
}

#[test]
fn the_reaper_refuses_the_var_tmp_root_before_it_removes_anything() {
    let tmp_root = Path::new("/var/tmp");
    let lock = tempfile::Builder::new()
        .prefix("pohunek-reaper-var-tmp-lock-")
        .tempfile_in(tmp_root)
        .expect("temporary owner lock under /var/tmp");
    let processes = tempfile::Builder::new()
        .prefix("pohunek-reaper-var-tmp-processes-")
        .tempdir_in(tmp_root)
        .expect("process directory under /var/tmp");

    assert_refused_before_removal(lock.path(), processes.path(), None, "/var/tmp root");
}

/// Marker argument that selects the child scenario run of this binary, so a
/// plain `--ignored` sweep of this binary returns at once.
const SCENARIO_MARKER: &str = "arm-home-scenario";

/// Child scenario: `HOME` is the root, so [`pohunek_test_support::owner::OwnerReaper::arm`]
/// hands the helper that home through `POHUNEK_REAPER_HOME`; the child then
/// exits without unwinding, the kernel releases the owner lock, and the helper
/// sweeps (or refuses) the root.
#[test]
#[ignore = "child process of the armed-reaper scenario"]
fn arm_home_scenario() {
    let arguments: Vec<String> = std::env::args().collect();
    if !arguments.iter().any(|argument| argument == SCENARIO_MARKER) {
        return;
    }
    let root = PathBuf::from(std::env::var_os("HOME").expect("HOME is the scenario root"));
    let reaper = pohunek_test_support::owner::OwnerReaper::arm(&root)
        .expect("arm the reaper on the home root");
    // Exiting must not run the drop that kills the helper before it can sweep.
    std::mem::forget(reaper);
    std::process::exit(0);
}

/// End-to-end proof through [`pohunek_test_support::owner::OwnerReaper::arm`]:
/// a child whose `HOME` is the root arms the reaper on that root and exits
/// without unwinding; once the armed helper has finished (its link is gone),
/// every process under the root survives, because the sweep root resolves to
/// the armed home and is refused.
#[test]
fn an_armed_reaper_refuses_the_home_root_when_its_owner_dies() {
    // The scenario root doubles as the child's HOME.
    let root = tempdir().expect("scenario root doubling as HOME");
    let root = fs::canonicalize(root.path()).expect("canonical scenario root");

    let sentinel = root.join("refusal-sentinel");
    fs::write(&sentinel, b"untouched").expect("write the refusal sentinel");
    let (mut direct, mut nested, mut tree) = spawn_scoped_processes(&root);

    // The scenario child runs with HOME=root, arms the reaper on it, and
    // exits without unwinding.
    let exe = std::env::current_exe().expect("path of the running test binary");
    let [exact, test] =
        pohunek_test_support::exact_test_filter(module_path!(), "arm_home_scenario");
    let mut child = std::process::Command::new(exe)
        .arg(exact)
        .arg(test)
        .arg("--ignored")
        .arg(SCENARIO_MARKER)
        .env("HOME", &root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn the scenario child");
    let child_pid = child.id();
    let status = child.wait().expect("wait for the scenario child");
    assert_eq!(
        status.code(),
        Some(0),
        "the child exited without unwinding: {status:?}"
    );

    // The armed helper finishes when it has refused the root and removed its
    // link: `/tmp/pohunek-test-locks-<uid>/reaper-<pid>-<name>.lock`.
    let link = owner_link(&root, child_pid);
    poll_until("the armed helper to finish and remove its link", || {
        std::fs::symlink_metadata(&link).is_err().then_some(())
    });

    assert_eq!(
        fs::read(&sentinel).expect("read the refusal sentinel"),
        b"untouched",
        "the armed home refusal must happen before anything is removed"
    );
    direct.assert_alive("armed home root");
    nested.assert_alive("armed home root");
    tree.assert_all_alive("armed home root");
}
