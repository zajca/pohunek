//! A directly spawned process kept alive for the reaper integration tests.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command};

use pohunek_test_support::wait::poll_until;
use pohunek_test_support::workers;

/// Lifetime of a sleeper that the sweep should (or should not) end.
const SLEEPER_SECONDS: &str = "300";

/// A directly spawned process whose working directory is under a sweep root.
#[derive(Debug)]
pub(crate) struct Sleeper {
    child: Child,
    pid: u32,
    start: String,
}

impl Sleeper {
    /// Spawns `sleep` with `dir` as its working directory.
    pub(crate) fn spawn(dir: &Path) -> Self {
        let child = Command::new("sleep")
            .arg(SLEEPER_SECONDS)
            .current_dir(dir)
            .spawn()
            .expect("spawn the sleeper under the sweep root");
        let pid = child.id();
        let start = poll_until("the sleeper to run", || workers::try_start_of(pid));
        Self { child, pid, start }
    }

    /// Asserts that the process is still the same live process.
    pub(crate) fn assert_alive(&mut self, context: &str) {
        assert!(
            self.child.try_wait().expect("poll the sleeper").is_none(),
            "{context}: the sleeper {} was removed",
            self.pid
        );
        assert_eq!(
            workers::try_start_of(self.pid).as_deref(),
            Some(self.start.as_str()),
            "{context}: the sleeper {} lost its start identity",
            self.pid
        );
    }

    /// Waits until the sweep ended the process and reaps it.
    #[allow(
        dead_code,
        reason = "the refusal test binaries share this helper but only the isolation test waits for a sweep"
    )]
    pub(crate) fn wait_until_gone(&mut self, context: &str) {
        poll_until(context, || {
            self.child.try_wait().expect("poll the sleeper").map(|_| ())
        });
        assert_eq!(
            workers::try_start_of(self.pid),
            None,
            "{context}: the reaped sleeper {} still reports a start identity",
            self.pid
        );
    }
}

impl Drop for Sleeper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The per-user link [`pohunek_test_support::owner::OwnerReaper::arm`] creates
/// for `root` owned by `owner_pid`.
pub(crate) fn owner_link(root: &Path, owner_pid: u32) -> PathBuf {
    let uid = rustix::process::geteuid().as_raw();
    let name = root.file_name().map_or_else(
        || "root".to_owned(),
        |name| name.to_string_lossy().into_owned(),
    );
    Path::new("/tmp")
        .join(format!("pohunek-test-locks-{uid}"))
        .join(format!("reaper-{owner_pid}-{name}.lock"))
}
