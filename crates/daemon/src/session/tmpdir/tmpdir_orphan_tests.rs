//! The session temporary root holds session directories and nothing else.
//!
//! A startup sweep deletes the directories of sessions whose record is gone.
//! Anything else under the root - a plain file an agent left behind, a
//! symlink - is not a session directory: it is neither followed nor deleted,
//! and it is not a removal failure worth one warning per entry.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::session::{SessionRegistry, SessionRegistryConfig};

/// Creates a private directory, as the daemon requires of both roots.
fn private_dir(path: &Path) {
    std::fs::create_dir_all(path).expect("create a private directory");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .expect("make the directory owner-only");
}

/// Creates a session temporary directory with one file in it, returning that
/// file so the assertion can tell the directory was removed.
fn session_dir_with_data(tmp_root: &Path, id: &str) -> PathBuf {
    let dir = tmp_root.join(id);
    private_dir(&dir);
    let data = dir.join("data");
    std::fs::write(&data, b"agent data").expect("write the session's temporary data");
    data
}

#[tokio::test]
async fn startup_leaves_entries_that_are_not_session_directories() {
    let root = crate::test_support::scoped_dir("ph-tmp-orphan-");
    let tmp_root = root.as_path().join("cache/session-tmp");
    private_dir(&tmp_root);
    let unowned_data = session_dir_with_data(&tmp_root, "s-gone");
    let plain = tmp_root.join("notes.txt");
    std::fs::write(&plain, b"an agent left a file here").expect("write a plain file");
    let link = tmp_root.join("s-link");
    std::os::unix::fs::symlink(&plain, &link).expect("link a plain file");

    let config = SessionRegistryConfig {
        session_tmp_root: Some(tmp_root.clone()),
        store_path: Some(root.as_path().join("data/metadata.jsonl")),
        worker_runtime_root: Some(root.as_path().join("runtime/workers")),
        worker_state_root: Some(root.as_path().join("state/workers")),
        worker_connect_deadline: Duration::from_millis(300),
        ..SessionRegistryConfig::default()
    };
    Box::pin(SessionRegistry::new(config).reconcile_workers())
        .await
        .expect("reconcile a root that holds entries other than session directories");

    assert!(
        !unowned_data.exists(),
        "the directory of a session whose record is gone is deleted"
    );
    assert!(plain.exists(), "a plain file in the root is left alone");
    assert!(
        std::fs::symlink_metadata(&link).is_ok_and(|meta| meta.file_type().is_symlink()),
        "a symlink in the root is neither followed nor deleted"
    );
}
