//! What a build of the tool disks does when a copy stalls, when a tool is too
//! large for its disk, and when the file system fills while a disk is
//! written.
//!
//! Every scenario drives the setup of a host whose provider is a program of
//! the scenario: it answers what the setup asks, and it may fail the write of
//! a disk as a full file system does. None of them needs a machine: a tool
//! disk is a file the provider writes.

// Rust guideline compliant 2026-12-25

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::fs;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use pohunek_daemon::sandbox_host::hold::Hold;
use pohunek_daemon::sandbox_host::{
    MachineSize, SandboxHost, SandboxHostConfig, DEFAULT_CREATE_BUDGET, MAX_TOOL_BYTES,
    TOOL_SPARE_BYTES,
};
use pohunek_sandbox::egress::Policy;
use protocol::{SandboxDownload, SandboxFile, SandboxPacking, SandboxSetupState};
use sha2::{Digest as _, Sha256};

/// The size of the file whose copy stalls: more than one chunk, so that the
/// copy that waits has left a part of it behind.
const STALLED_BYTES: u64 = 9 * 1024 * 1024;
/// The size of a tool that is above the limit of one disk: the limit is
/// 4 GiB, so one byte more is above it.
const TOO_LARGE_BYTES: u64 = 4 * 1024 * 1024 * 1024 + 1;
/// What the provider answers when the file system fills while it writes the
/// disk of a tool.
const FULL: &str = r#"{"result":"unavailable","what":"No space left on device","remedy":"free room on the file system of the tools directory, then run `pohunek sandbox setup` again"}"#;
/// The provider of a scenario: it answers what the setup asks.
const PROVIDER: &str = r#"#!/bin/sh
request=$(cat)
case "$request" in
  *'"action":{"name":"preflight"'*) action=preflight ;;
  *'"action":{"name":"setup"'*) action=setup ;;
  *'"action":{"name":"probe"'*) action=probe ;;
  *'"action":{"name":"seed"'*) action=seed ;;
  *'"action":{"name":"probe_tools"'*) action=probe_tools ;;
  *) action=other ;;
esac
case "$action" in
  preflight|setup) printf '{"result":"done"}' ;;
  probe) printf '{"result":"ready","version":"1.2.3"}' ;;
  seed)
    disk=$(printf '%s' "$request" | sed -n 's/.*"disk":"\([^"]*\)".*/\1/p')
    case "$disk" in
      *rust-*) @RUST@ ;;
      *) printf 'a disk' > "$disk"; printf '{"result":"done"}' ;;
    esac
    ;;
  probe_tools) printf '{"result":"tools_probed","failed":[]}' ;;
  *) printf '{"result":"failed","message":"unexpected request"}' ;;
esac
"#;

/// What the provider of a scenario answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Provider {
    /// Every request is answered as the setup expects it.
    Answering,
    /// The write of the disk of the rust tool fails as a full file system
    /// does, after it wrote a part of the disk.
    Full,
}

/// The host of a scenario, with the files it works on.
struct Fixture {
    /// The directory of the fixture, removed when it ends.
    _directory: tempfile::TempDir,
    /// The host under test.
    host: SandboxHost,
    /// The root of the fixture.
    root: PathBuf,
    /// The home of the owner, whose tool folders are read.
    home: PathBuf,
}

impl Fixture {
    /// A host with the tools of a home and the provider `provider`. Every
    /// part of its build may take `part_deadline`.
    fn new(provider: Provider, part_deadline: Duration) -> Self {
        let directory = pohunek_test_support::tempdir().expect("a fixture directory");
        let root = directory.path().to_path_buf();
        let sandbox = root.join("sandbox");
        let images = sandbox.join("images");
        let mut downloads = Vec::new();
        for (name, content) in [
            ("firecracker", "monitor"),
            ("cpu-template-helper", "helper"),
            ("kernel-x86_64", "kernel"),
            ("rootfs-x86_64.ext4", "rootfs"),
        ] {
            let file = installed(&images, name, content);
            downloads.push(SandboxDownload {
                url: format!("https://example.invalid/{name}"),
                sha256: file.sha256.clone(),
                bytes: file.bytes,
                packing: SandboxPacking::Plain,
                files: vec![file],
            });
        }
        let guest = root.join("guest");
        fs::write(&guest, "guest").expect("write the guest");
        let supervisor = root.join("supervisor");
        fs::write(&supervisor, supervisor_script(&root, provider)).expect("write the supervisor");
        fs::set_permissions(&supervisor, fs::Permissions::from_mode(0o755))
            .expect("make the supervisor run");
        let home = root.join("home");
        write(&home.join(".cargo/bin/tool"), "the rust tool");
        write(
            &home.join(".nvm/versions/node/v22.0.0/bin/node"),
            "the node tool",
        );
        let mut host = SandboxHost::new(SandboxHostConfig {
            directory: sandbox,
            supervisor,
            guest,
            machine: MachineSize {
                cpus: 1,
                memory_mib: 512,
                disk_mib: 256,
            },
            idle_export_interval: Duration::from_mins(10),
            home: home.clone(),
            read: Vec::new(),
            create_budget: DEFAULT_CREATE_BUDGET,
            part_deadline,
            tool_spare_bytes: TOOL_SPARE_BYTES,
            host_root: root.clone(),
            network: Policy::default(),
            config_error: None,
        });
        host.set_downloads(downloads);
        Self {
            _directory: directory,
            host,
            root,
            home,
        }
    }
}

/// The provider of the fixture: it answers every request of the setup, and it
/// fails the write of the disk of the rust tool when it is `Provider::Full`.
fn supervisor_script(root: &Path, provider: Provider) -> String {
    let failure = root.join("seed-failure.json");
    fs::write(&failure, FULL).expect("write the failure of the provider");
    let rust = match provider {
        Provider::Answering => {
            "printf 'a disk' > \"$disk\"; printf '{\"result\":\"done\"}'".to_owned()
        }
        Provider::Full => format!(
            "printf 'half of a disk' > \"$disk.new\"; cat '{}'",
            failure.display()
        ),
    };
    PROVIDER.replace("@RUST@", &rust)
}

/// A file of the installed images with its pinned digest, kept under the
/// digest's folder as the daemon installs it.
fn installed(images: &Path, name: &str, content: &str) -> SandboxFile {
    let bytes = content.as_bytes();
    let sha256 = hex(&Sha256::digest(bytes));
    let folder = images.join(&sha256);
    fs::create_dir_all(&folder).expect("create the image folder");
    fs::write(folder.join(name), bytes).expect("write the installed file");
    SandboxFile {
        name: name.to_owned(),
        member: None,
        sha256,
        bytes: bytes.len() as u64,
    }
}

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().expect("a file has a folder")).expect("create a folder");
    fs::write(path, content).expect("write a file");
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut out, "{byte:02x}").expect("write into a string");
    }
    out
}

/// The directory of the tool disks.
fn tools(root: &Path) -> PathBuf {
    root.join("sandbox/tools")
}

/// The disk of the tool `name`, if it is there.
fn disk(root: &Path, name: &str) -> Option<PathBuf> {
    let prefix = format!("{name}-");
    fs::read_dir(tools(root))
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(&prefix))
        })
}

/// The tree a copy is written into, if one is there.
fn staged(root: &Path) -> Option<PathBuf> {
    fs::read_dir(tools(root))
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.contains(".tree-"))
        })
}

/// What the last build left out, as the notes of the tools keep it.
fn notes(root: &Path) -> Vec<String> {
    fs::read(tools(root).join("left-out.json"))
        .ok()
        .and_then(|notes| serde_json::from_slice(&notes).ok())
        .unwrap_or_default()
}

/// Waits until `wanted` holds, and panics naming what was waited for when it
/// does not hold after ten seconds.
async fn wait_for(what: &str, mut wanted: impl FnMut() -> bool) {
    let until = tokio::time::Instant::now() + Duration::from_secs(10);
    while !wanted() {
        assert!(
            tokio::time::Instant::now() < until,
            "{what} is not there after ten seconds"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The hold of a copy, let go when the scenario ends.
struct Held(Arc<Hold>);

impl Held {
    /// Holds the copy of the file the hold was armed for, which waits `after`
    /// at the most.
    fn of(path: &Path, after: Duration) -> Self {
        Self(Arc::clone(&Hold::of(path, after)))
    }

    /// Lets the held copy go.
    fn release(&self) {
        self.0.release();
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.0.release();
    }
}

/// T3: the copy of a folder stalls. The tool is left out and named, no copy
/// of it is left behind, and the tool that comes after it arrives.
#[tokio::test]
async fn t3_a_stalled_copy_leaves_the_tool_out_and_the_next_tool_arrives() {
    let fixture = Fixture::new(Provider::Answering, Duration::from_secs(2));
    let stalled = fixture.home.join(".cargo/bin/tool");
    let size = usize::try_from(STALLED_BYTES).expect("the size of the file fits in a memory");
    fs::write(&stalled, vec![0_u8; size]).expect("write the tool");
    // The copy waits longer than the deadline of its part, and less than the
    // backstop of the build: the part is given up on, and the copy goes on.
    let held = Held::of(&stalled, Duration::from_secs(3));
    let root = fixture.root.clone();
    let setup = tokio::spawn(async move { fixture.host.setup(None).await });

    // The copy waits: what it opened is in the tree of the copy, and it is
    // not the whole of the file.
    wait_for("the tree of the copy", || staged(&root).is_some()).await;
    let tree = staged(&root).expect("the tree of the copy");
    let partial = tree.join("0/bin/tool");
    assert!(partial.is_file(), "the copy of the tool is in the tree");
    assert!(
        fs::metadata(&partial).map_or(0, |file| file.len()) < STALLED_BYTES,
        "the copy of the tool is not the whole of it"
    );

    let ready = setup.await.expect("the setup ends").expect("setup");
    assert_eq!(ready.state, SandboxSetupState::Ready, "{ready:?}");

    // The copy is let go and the tree goes with it.
    held.release();
    wait_for("the tree of the copy", || staged(&root).is_none()).await;

    // The tool is left out and named.
    let notes = notes(&root);
    assert!(
        notes
            .iter()
            .any(|note| note.contains("rust") && note.contains("not read within 2 s")),
        "{notes:?}"
    );
    // The tool that comes after it arrives.
    assert!(disk(&root, "node").is_some(), "the node disk is there");
    assert!(disk(&root, "rust").is_none(), "the rust disk is not there");
}

/// T7: a tool above the limit of one disk is left out and named, and the
/// build goes on.
#[tokio::test]
async fn t7_a_tool_above_the_limit_is_left_out_and_named() {
    let fixture = Fixture::new(Provider::Answering, Duration::from_secs(10));
    assert_eq!(
        MAX_TOOL_BYTES,
        TOO_LARGE_BYTES - 1,
        "the limit of the files of one tool is 4 GiB"
    );
    let large = fixture.home.join(".cargo/bin/large");
    let file = fs::File::options()
        .write(true)
        .create_new(true)
        .open(&large)
        .expect("create the file");
    file.set_len(TOO_LARGE_BYTES).expect("make the file large");
    let metadata = file.metadata().expect("metadata of the file");
    assert_eq!(
        metadata.blocks(),
        0,
        "the file system of the fixture keeps the file sparse"
    );

    let ready = fixture.host.setup(None).await.expect("setup");
    assert_eq!(ready.state, SandboxSetupState::Ready, "{ready:?}");

    // The tool is left out and named.
    let notes = notes(&fixture.root);
    assert!(
        notes
            .iter()
            .any(|note| note.contains("rust") && note.contains("above") && note.contains("large")),
        "{notes:?}"
    );
    assert!(
        disk(&fixture.root, "node").is_some(),
        "the node disk is there"
    );
    assert!(
        disk(&fixture.root, "rust").is_none(),
        "the rust disk is not there"
    );

    // The status names it as well.
    let status = fixture.host.status().await.expect("status");
    assert!(
        status
            .tools_left_out
            .iter()
            .any(|note| note.contains("rust") && note.contains("above")),
        "{:?}",
        status.tools_left_out
    );
}

/// T8: the file system fills while the disk of a tool is written. The tool is
/// left out and named, no part of the disk is left behind, and the build
/// goes on.
#[tokio::test]
async fn t8_a_full_file_system_leaves_the_tool_out_and_no_disk_behind() {
    let fixture = Fixture::new(Provider::Full, Duration::from_secs(10));

    let ready = fixture.host.setup(None).await.expect("setup");
    assert_eq!(ready.state, SandboxSetupState::Ready, "{ready:?}");

    // The tool is left out and named, with the reason the provider gave.
    let notes = notes(&fixture.root);
    assert!(
        notes
            .iter()
            .any(|note| note.contains("rust") && note.contains("No space left on device")),
        "{notes:?}"
    );

    // No part of the disk of the tool is left behind.
    let left: Vec<String> = fs::read_dir(tools(&fixture.root))
        .expect("the tool directory")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("rust-"))
        .collect();
    assert!(
        left.is_empty(),
        "the disk of the rust tool is left: {left:?}"
    );

    // The tool that comes after it arrives.
    assert!(
        disk(&fixture.root, "node").is_some(),
        "the node disk is there"
    );
}
