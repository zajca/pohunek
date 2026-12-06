//! Keeps unreadable-holder producers and real-host consumers on one lock.
//!
//! A test that starts a non-dumpable process (a producer) takes the host lock
//! exclusively; a registry that sweeps the real process table (a consumer) gets
//! its host view from `production_host` in `SessionRegistry::new_production`,
//! which starts the shared lock in the background and waits for it before a
//! sweep, so every consumer reaches the lock through that one constructor.
//! Three rules keep the two sides honest;
//! comments never satisfy a rule, string literals do count:
//!
//! 1. A test file that clears the dumpable flag calls `HostLock::acquire(`.
//! 2. A test file that holds the lock exclusively and spawns the daemon marks
//!    the daemon with `daemon_under_held_host_lock`, or the daemon would wait
//!    for its own parent.
//! 3. `SessionRegistry::new_production` still takes `production_host`, which
//!    begins the shared lock, and the gated view waits for it before a sweep.
//!
//! Not covered: a test that sweeps the real table without a registry (a direct
//! `HostInspector` call) and the in-process worker's own sweep; neither goes
//! through `new_production`.

// Rust guideline compliant 2026-12-05

use std::collections::BTreeMap;

use xtask::test_code::{classify, read_sources, SourceFile};

/// Spellings that make a process non-dumpable (its ownership markers unreadable).
const UNREADABLE_MARKERS: &[&str] = &[
    "set_dumpable(false)",
    "PR_SET_DUMPABLE",
    "DumpableBehavior::NotDumpable",
];

/// The call that takes the lock exclusively.
const EXCLUSIVE_ACQUIRE: &str = "HostLock::acquire(";

/// The call that marks a spawned daemon as started by the exclusive holder.
const HELD_MARKER: &str = "daemon_under_held_host_lock";

/// What marks a daemon that a service manager starts from a job definition.
const JOB_MARKER: &str = "held_host_lock_job_environment";

/// Spellings of a spawn of the real daemon binary.
const DAEMON_SPAWNS: &[&str] = &["\"pohunekd\"", "daemon_executable()", "DAEMON_NAME"];

/// Where the shared acquisition lives.
const CHOKEPOINT_FILE: &str = "crates/daemon/src/session/mod.rs";

/// What the chokepoint's constructor must call.
const CHOKEPOINT_CALL: &str = "production_host()";

/// The host view that starts the acquisition on a background thread, so a
/// daemon's readiness never waits for an exclusive holder.
const HOST_VIEW_FILE: &str = "crates/daemon/src/procwatch/mod.rs";
const HOST_VIEW_CALL: &str = "begin_host_lock_shared();";

/// The view whose sweeps wait for the lock.
const GATED_VIEW_FILE: &str = "crates/daemon/src/procwatch/lock_gated_host.rs";
const GATED_VIEW_CALL: &str = "hold_host_lock_shared();";

/// The supervised-lifecycle tests hold the lock exclusively and start every
/// daemon through this helper.
const SUPERVISED_SPAWN_FILE: &str = "crates/daemon/tests/supervised/mod.rs";
const SUPERVISED_TESTS_FILE: &str = "crates/daemon/tests/supervised_lifecycle.rs";

/// Files that name the spellings above without being a fixture, as
/// `(workspace-relative path, reason)`.
const ALLOW_LIST: &[(&str, &str)] = &[
    (
        "crates/xtask/tests/host_lock_guard.rs",
        "the guard's own patterns and fixtures",
    ),
    (
        "crates/test-support/src/host_lock.rs",
        "the lock helper itself",
    ),
    (
        "crates/platform/src/process/hold.rs",
        "the fixture image; the test that runs it takes the lock",
    ),
    (
        "crates/daemon/tests/host_lock_readiness.rs",
        "holds the lock exclusively and leaves its daemon unmarked on purpose: the scenario proves that daemon is ready behind the holder",
    ),
];

#[derive(Debug, PartialEq, Eq)]
struct Violation {
    path: String,
    rule: &'static str,
}

fn mentions_in_test_code(file: &SourceFile, needles: &[&str]) -> bool {
    let code = &file.views().code;
    needles.iter().any(|needle| {
        code.match_indices(needle)
            .any(|(offset, _)| file.in_test_code(offset))
    })
}

fn violations_in(file: &SourceFile) -> Vec<Violation> {
    if ALLOW_LIST.iter().any(|(path, _)| *path == file.path()) {
        return Vec::new();
    }
    if file.path() == SUPERVISED_SPAWN_FILE {
        // The one place the supervised-lifecycle tests spawn the daemon.
        let code = &file.views().code;
        let mut missing = Vec::new();
        if !code.contains(HELD_MARKER) {
            missing.push(Violation {
                path: file.path().to_owned(),
                rule: "the supervised daemon spawn must call daemon_under_held_host_lock",
            });
        }
        // The service manager starts the installed daemon with only the job's
        // environment, so the marker must be part of the job definition too.
        if !code.contains(JOB_MARKER) {
            missing.push(Violation {
                path: file.path().to_owned(),
                rule: "the supervised daemon job must call held_host_lock_job_environment",
            });
        }
        return missing;
    }
    if file.path() == SUPERVISED_TESTS_FILE {
        // Its daemons start through `SUPERVISED_SPAWN_FILE`, checked above.
        return Vec::new();
    }
    let code = &file.views().code;
    let mut found = Vec::new();
    let producer = mentions_in_test_code(file, UNREADABLE_MARKERS);
    if producer && !code.contains(EXCLUSIVE_ACQUIRE) {
        found.push(Violation {
            path: file.path().to_owned(),
            rule: "a test that clears the dumpable flag must take HostLock::acquire",
        });
    }
    if code.contains(EXCLUSIVE_ACQUIRE)
        && mentions_in_test_code(file, DAEMON_SPAWNS)
        && !code.contains(HELD_MARKER)
    {
        found.push(Violation {
            path: file.path().to_owned(),
            rule: "a test that holds the lock exclusively and spawns the daemon must call \
                   daemon_under_held_host_lock",
        });
    }
    found
}

fn chokepoint_violation(files: &BTreeMap<String, String>) -> Option<Violation> {
    let missing = |rule| {
        Some(Violation {
            path: CHOKEPOINT_FILE.to_owned(),
            rule,
        })
    };
    let Some(source) = files.get(CHOKEPOINT_FILE) else {
        return missing("the chokepoint file is missing");
    };
    let code = &xtask::test_code::views(source).code;
    let Some(start) = code.find("pub fn new_production(") else {
        return missing("SessionRegistry::new_production is missing or renamed");
    };
    let body = &code[start..];
    let end = body.find("\n    }\n").unwrap_or(body.len());
    if !body[..end].contains(CHOKEPOINT_CALL) {
        return missing(
            "SessionRegistry::new_production must take its host view from production_host",
        );
    }
    for (file, call, rule) in [
        (
            HOST_VIEW_FILE,
            HOST_VIEW_CALL,
            "production_host must call begin_host_lock_shared",
        ),
        (
            GATED_VIEW_FILE,
            GATED_VIEW_CALL,
            "the lock-gated host view must call hold_host_lock_shared before a sweep",
        ),
    ] {
        let has = files.get(file).is_some_and(|text| {
            let code = &xtask::test_code::views(text).code;
            if file == GATED_VIEW_FILE {
                // The wait belongs to the marker read, not anywhere in the file.
                code.find("fn ownership_markers(").is_some_and(|start| {
                    let body = &code[start..];
                    let end = body.find("\n    }\n").unwrap_or(body.len());
                    body[..end].contains(call)
                })
            } else {
                code.contains(call)
            }
        });
        if !has {
            return Some(Violation {
                path: file.to_owned(),
                rule,
            });
        }
    }
    None
}

fn scan_files(files: &BTreeMap<String, String>) -> Vec<Violation> {
    let mut found: Vec<Violation> = classify(files).values().flat_map(violations_in).collect();
    found.extend(chokepoint_violation(files));
    found
}

fn analyze(path: &str, text: &str) -> Vec<&'static str> {
    classify(&BTreeMap::from([(path.to_owned(), text.to_owned())]))
        .values()
        .flat_map(violations_in)
        .map(|violation| violation.rule)
        .collect()
}

#[test]
fn the_workspace_keeps_producers_and_consumers_on_the_host_lock() {
    let files = read_sources(&pohunek_test_support::workspace_root())
        .unwrap_or_else(|e| panic!("read workspace sources: {e}"));
    let violations = scan_files(&files);
    assert!(
        violations.is_empty(),
        "unreadable-holder tests and real-host consumers are out of step: {violations:#?}"
    );
}

#[test]
fn a_producer_without_the_exclusive_lock_is_refused() {
    let text = "#[test]\nfn holder() {\n    nix::sys::prctl::set_dumpable(false).unwrap();\n}\n";
    assert_eq!(analyze("crates/demo/tests/holder.rs", text).len(), 1);
}

#[test]
fn a_comment_does_not_take_the_lock() {
    let text = "#[test]\nfn holder() {\n    // HostLock::acquire(UNREADABLE_HOLDERS, \"x\");\n    nix::sys::prctl::set_dumpable(false).unwrap();\n}\n";
    assert_eq!(analyze("crates/demo/tests/holder.rs", text).len(), 1);
}

#[test]
fn a_producer_that_takes_the_lock_passes() {
    let text = "#[test]\nfn holder() {\n    let _l = HostLock::acquire(UNREADABLE_HOLDERS, \"x\");\n    nix::sys::prctl::set_dumpable(false).unwrap();\n}\n";
    assert!(analyze("crates/demo/tests/holder.rs", text).is_empty());
}

#[test]
fn an_exclusive_holder_that_spawns_the_daemon_must_mark_it() {
    let unmarked = "#[test]\nfn t() {\n    let _l = HostLock::acquire(U, \"x\");\n    let _c = Command::new(\"pohunekd\");\n}\n";
    assert_eq!(analyze("crates/demo/tests/t.rs", unmarked).len(), 1);
    let marked = "#[test]\nfn t() {\n    let _l = HostLock::acquire(U, \"x\");\n    let mut c = Command::new(\"pohunekd\");\n    daemon_under_held_host_lock(&mut c);\n}\n";
    assert!(analyze("crates/demo/tests/t.rs", marked).is_empty());
}

#[test]
fn a_supervised_job_that_does_not_carry_the_marker_is_refused() {
    let spawn = "daemon_under_held_host_lock_tokio(&mut command);\n";
    assert_eq!(analyze(SUPERVISED_SPAWN_FILE, spawn).len(), 1);
    let both =
        "daemon_under_held_host_lock_tokio(&mut c);\nheld_host_lock_job_environment(&mut e);\n";
    assert!(analyze(SUPERVISED_SPAWN_FILE, both).is_empty());
}

#[test]
fn a_chokepoint_that_stops_taking_the_lock_is_refused() {
    let without = "pub fn new_production(a: A) -> B {\n        Self::go(a)\n    }\n";
    let files = BTreeMap::from([(CHOKEPOINT_FILE.to_owned(), without.to_owned())]);
    assert!(chokepoint_violation(&files).is_some());
    let with =
        "pub fn new_production(a: A) -> B {\n        Self::go(a, production_host())\n    }\n";
    let mut files = BTreeMap::from([(CHOKEPOINT_FILE.to_owned(), with.to_owned())]);
    // The view files must carry their calls as well.
    assert!(chokepoint_violation(&files).is_some());
    files.insert(
        HOST_VIEW_FILE.to_owned(),
        "begin_host_lock_shared();".to_owned(),
    );
    assert!(chokepoint_violation(&files).is_some());
    files.insert(
        GATED_VIEW_FILE.to_owned(),
        "fn ownership_markers(&self) {\n        hold_host_lock_shared();\n    }\n".to_owned(),
    );
    assert!(chokepoint_violation(&files).is_none());
}

#[test]
fn a_renamed_or_missing_constructor_is_a_violation() {
    let renamed =
        "pub fn new_production_v2(a: A) -> B {\n        Self::go(a, production_host())\n    }\n";
    let files = BTreeMap::from([(CHOKEPOINT_FILE.to_owned(), renamed.to_owned())]);
    assert!(chokepoint_violation(&files).is_some());
    assert!(chokepoint_violation(&BTreeMap::new()).is_some());
}

#[test]
fn a_hold_outside_the_marker_read_is_refused() {
    let with =
        "pub fn new_production(a: A) -> B {\n        Self::go(a, production_host())\n    }\n";
    let elsewhere = "fn same_user_processes(&self) {\n        hold_host_lock_shared();\n    }\n\n    fn ownership_markers(&self) {\n        self.host.read()\n    }\n";
    let files = BTreeMap::from([
        (CHOKEPOINT_FILE.to_owned(), with.to_owned()),
        (
            HOST_VIEW_FILE.to_owned(),
            "begin_host_lock_shared();".to_owned(),
        ),
        (GATED_VIEW_FILE.to_owned(), elsewhere.to_owned()),
    ]);
    assert!(chokepoint_violation(&files).is_some());
}
