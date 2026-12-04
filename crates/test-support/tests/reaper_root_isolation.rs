//! Integration test for case row 8: two tests on one host, one dies.
//!
//! Two owner processes arm a reaper for their own fixture root and block. A
//! sleeper under each root makes that root's sweep criterion select it. Killing
//! one owner must sweep only its root: the dying root's sleepers end, and the
//! sibling root's sleepers keep their start identities until their own owner is
//! killed.

#![cfg(unix)]

#[path = "support/reaper.rs"]
mod reaper_support;

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::channel;

use pohunek_test_support::owner::OwnerReaper;
use pohunek_test_support::wait::{poll_until, HANG_GUARD};
use pohunek_test_support::{exact_test_filter, tempdir};

use reaper_support::{owner_link, Sleeper};

/// Marker argument that selects the child scenario run of this binary.
const SCENARIO_MARKER: &str = "sibling-owner-scenario";

/// Environment variable that carries the child scenario's fixture root.
const SCENARIO_ROOT_VAR: &str = "POHUNEK_REAPER_SCENARIO_ROOT";

/// A child process that arms a reaper for its root, reports readiness, and
/// blocks until the parent kills it.
#[derive(Debug)]
struct OwnerChild {
    child: Child,
}

impl OwnerChild {
    fn spawn(root: &Path) -> Self {
        let exe = std::env::current_exe().expect("path of the running test binary");
        let [exact, test] = exact_test_filter(module_path!(), "owner_child_scenario");
        let stderr_dir = tempdir().expect("stderr directory for the owner scenario child");
        let stderr = stderr_dir.path().join("stderr");
        let stderr_file = std::fs::File::create(&stderr).expect("create the child stderr file");
        let mut child = Command::new(exe)
            .arg(exact)
            .arg(test)
            .arg("--ignored")
            .arg(SCENARIO_MARKER)
            .env(SCENARIO_ROOT_VAR, root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(stderr_file))
            .spawn()
            .expect("spawn the owner scenario child");
        let stdout = child.stdout.take().expect("piped child stdout");
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { return };
                if !line.trim().is_empty() && tx.send(line).is_err() {
                    return;
                }
            }
        });
        let stderr_tail = || {
            std::fs::read_to_string(&stderr)
                .unwrap_or_default()
                .chars()
                .take(2000)
                .collect::<String>()
        };
        let deadline = std::time::Instant::now() + HANG_GUARD;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let line = rx.recv_timeout(remaining).unwrap_or_else(|error| {
                panic!(
                    "the owner scenario child reports readiness: {error}\nchild stderr: {}",
                    stderr_tail()
                )
            });
            if line.trim() == "ready" {
                break;
            }
        }
        Self { child }
    }

    fn id(&self) -> u32 {
        self.child.id()
    }

    fn assert_alive(&mut self, context: &str) {
        assert!(
            self.child
                .try_wait()
                .expect("poll the owner child")
                .is_none(),
            "{context}: the owner child {} died before its own root was swept",
            self.id()
        );
    }

    fn kill(&mut self) {
        self.child.kill().expect("kill the owner scenario child");
        let _ = self.child.wait();
    }
}

impl Drop for OwnerChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Child scenario: arm a reaper for `SCENARIO_ROOT_VAR`, report readiness, then
/// block on standard input until the parent kills this process.
#[test]
#[ignore = "child process of the sibling-root scenario"]
fn owner_child_scenario() {
    let arguments: Vec<String> = std::env::args().collect();
    if !arguments.iter().any(|argument| argument == SCENARIO_MARKER) {
        return;
    }
    let root = PathBuf::from(
        std::env::var_os(SCENARIO_ROOT_VAR).expect("the scenario root is in the environment"),
    );
    let _reaper = OwnerReaper::arm(&root).expect("arm the reaper on the scenario root");
    let mut stdout = std::io::stdout();
    writeln!(stdout, "ready").expect("write the readiness report");
    stdout.flush().expect("flush the readiness report");

    let mut stdin = std::io::stdin();
    let mut buffer = [0_u8; 64];
    loop {
        match stdin.read(&mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
    }
}

/// Spawns two sleepers under `root`, one in a nested directory.
fn spawn_pair(root: &Path) -> (Sleeper, Sleeper) {
    let nested = root.join("nested");
    std::fs::create_dir(&nested).expect("create the nested directory");
    (Sleeper::spawn(root), Sleeper::spawn(&nested))
}

fn wait_for_helper(root: &Path, owner_pid: u32, context: &str) {
    let link = owner_link(root, owner_pid);
    poll_until(context, || {
        std::fs::symlink_metadata(&link).is_err().then_some(())
    });
}

#[test]
fn a_dead_owner_sweeps_only_its_own_root_and_leaves_a_sibling_root_alive() {
    let dying = tempdir().expect("dying fixture root");
    let sibling = tempdir().expect("sibling fixture root");
    let dying = std::fs::canonicalize(dying.path()).expect("canonical dying root");
    let sibling = std::fs::canonicalize(sibling.path()).expect("canonical sibling root");

    let (mut dying_direct, mut dying_nested) = spawn_pair(&dying);
    let (mut sibling_direct, mut sibling_nested) = spawn_pair(&sibling);
    // Both roots hold the owner lock of a live test process on the same host.
    let mut dying_owner = OwnerChild::spawn(&dying);
    let mut sibling_owner = OwnerChild::spawn(&sibling);
    let dying_pid = dying_owner.id();
    let sibling_pid = sibling_owner.id();

    // One test dies without unwinding; its reaper sweeps only its root.
    dying_owner.kill();
    wait_for_helper(
        &dying,
        dying_pid,
        "the dying root's reaper to finish its own sweep",
    );
    dying_direct.wait_until_gone("the dying root's direct sleeper to end");
    dying_nested.wait_until_gone("the dying root's nested sleeper to end");

    // The sibling test is still live, and every process of its root survived.
    sibling_owner.assert_alive("live sibling root");
    sibling_direct.assert_alive("live sibling root");
    sibling_nested.assert_alive("live sibling root");

    // The sibling's own death then sweeps its root, proving the sleepers were
    // in its scope and only the sibling reaper may end them.
    sibling_owner.kill();
    wait_for_helper(
        &sibling,
        sibling_pid,
        "the sibling root's reaper to finish its own sweep",
    );
    sibling_direct.wait_until_gone("the sibling root's direct sleeper to end");
    sibling_nested.wait_until_gone("the sibling root's nested sleeper to end");
}
