//! What a build of the tool disks does when a copy stalls, when a tool is too
//! large for its disk, and when the file system fills while a disk is
//! written; and what a create does with its budget when a build, a lock or the
//! provider does not answer.
//!
//! Every scenario drives the setup of a host whose provider is a program of
//! the scenario: it answers what the setup asks, and it may fail the write of
//! a disk as a full file system does, or not answer at all. None of them needs
//! a machine: a tool disk is a file the provider writes.

// Rust guideline compliant 2026-12-25

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use pohunek_daemon::sandbox_host::hold::Hold;
use pohunek_daemon::sandbox_host::{
    Budget, MachineSize, SandboxHost, SandboxHostConfig, Work, DEFAULT_CREATE_BUDGET,
    MAX_TOOL_BYTES, TOOL_SPARE_BYTES,
};
use pohunek_sandbox::egress::Policy;
use pohunek_sandbox::Checkout;
use pohunek_test_support::wait::wait_until;
use protocol::{SandboxDownload, SandboxFile, SandboxPacking, SandboxSetupState};
use sha2::{Digest as _, Sha256};

/// The size of the file whose copy stalls: more than one chunk, so that the
/// copy that waits has left a part of it behind.
const STALLED_BYTES: u64 = 9 * 1024 * 1024;
/// The size of a tool that is above the limit of one disk: the limit is
/// 4 GiB, so one byte more is above it.
const TOO_LARGE_BYTES: u64 = 4 * 1024 * 1024 * 1024 + 1;
/// The provider of a scenario: it answers what the setup asks.
const PROVIDER: &str = r#"#!/bin/sh
request=$(cat)
case "$request" in
  *'"action":{"name":"preflight"'*) action=preflight ;;
  *'"action":{"name":"setup"'*) action=setup ;;
  *'"action":{"name":"probe_tools"'*) action=probe_tools ;;
  *'"action":{"name":"probe"'*) action=probe ;;
  *'"action":{"name":"seed"'*) action=seed ;;
  *'"action":{"name":"prepare"'*) action=prepare ;;
  *'"action":{"name":"remove"'*) action=remove ;;
  *) action=other ;;
esac
[ "$action" = "@SLOW@" ] && { : > "@MARK@"; while [ ! -e "@RELEASE@" ]; do sleep 0.05; done; }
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
  prepare) printf '{"result":"prepared","arguments":["--instance","s-01"]}' ;;
  remove) printf '{"result":"gone"}' ;;
  *) printf '{"result":"failed","message":"unexpected request"}' ;;
esac
"#;
/// The answer of the provider to a disk it writes.
const DISK_WRITTEN: &str = r#"printf 'a disk' > "$disk"; printf '{"result":"done"}'"#;
/// Longest a create of a scenario may wait for the build it holds, the turn it
/// waits for or the provider: far above what a prompt answer takes on a loaded
/// host, and far below the deadline of a request the provider never answers.
const SHORT_BUDGET: Duration = Duration::from_secs(5);
/// The whole create of the scenario that spends its tool share on a request
/// that never ends, and starts the instance from what the budget reserved
/// (9 s tool share, 3 s instance reserve).
const RESERVE_BUDGET: Duration = Duration::from_secs(12);

/// What the provider of a scenario answers, and what it does not answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Provider {
    /// Every request is answered as the setup expects it.
    Answering,
    /// The write of the disk of the rust tool fails as a full file system
    /// does, after it wrote a part of the disk.
    Full,
    /// The probe of the host is not answered, as a host that does not answer
    /// keeps one.
    SlowProbe,
    /// The probe of the tool disks is not answered, so the build of the tools
    /// is held by the setup.
    SlowProbeTools,
    /// The write of the disk of the rust tool is not answered, so it spends
    /// the share of the tools.
    SlowRustSeed,
}

/// The host of a scenario, with the files it works on.
struct Fixture {
    /// The directory of the fixture, removed when it ends.
    _directory: tempfile::TempDir,
    /// The host under test.
    host: Arc<SandboxHost>,
    /// The root of the fixture.
    root: PathBuf,
    /// The home of the owner, whose tool folders are read.
    home: PathBuf,
}

impl Fixture {
    /// A host with the tools of a home and the provider `provider`. Every
    /// part of its build may take `part_deadline`, and every create has
    /// [`DEFAULT_CREATE_BUDGET`].
    fn new(provider: Provider, part_deadline: Duration) -> Self {
        Self::new_with_budget(provider, part_deadline, DEFAULT_CREATE_BUDGET)
    }

    /// [`Self::new`] with a create that may take `create_budget`.
    fn new_with_budget(
        provider: Provider,
        part_deadline: Duration,
        create_budget: Duration,
    ) -> Self {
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
        pohunek_test_support::fs::write_executable(&supervisor, supervisor_script(&root, provider))
            .expect("write the supervisor");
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
            create_budget,
            part_deadline,
            tool_spare_bytes: TOOL_SPARE_BYTES,
            host_root: root.clone(),
            network: Policy::default(),
            config_error: None,
        });
        host.set_downloads(downloads);
        Self {
            _directory: directory,
            host: Arc::new(host),
            root,
            home,
        }
    }

    /// The marker the provider writes before it stops answering.
    fn stopped_answering(&self) -> PathBuf {
        self.root.join("stopped-answering")
    }

    /// The gate file that lets a blocked provider answer and exit cleanly.
    fn release_gate(&self) -> PathBuf {
        self.root.join("release-provider")
    }

    /// Opens the provider's release gate so blocked requests finish cleanly.
    fn release(&self) {
        let _ = fs::write(self.release_gate(), "go");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.release();
    }
}

/// Shell snippet that exercises a real kernel `ENOSPC` condition: first tries
/// mounting a 64 KiB `tmpfs` inside an unprivileged user+mount namespace and
/// formatting/filling a disk image there; if user namespaces are unavailable,
/// falls back to writing to `/dev/full`.
fn full_disk_script(root: &Path) -> String {
    let mnt = root.join("t8-mnt");
    format!(
        "printf 'half of a disk' > \"$disk.new\"; \
         err=''; mnt='{mnt}'; mkdir -p \"$mnt\" 2>/dev/null || true; \
         if command -v unshare >/dev/null 2>&1; then \
           err=$(unshare --user --map-root-user --mount sh -c \
             'mount -t tmpfs -o size=64k tmpfs \"$1\" || exit 2; \
              truncate -s 16M \"$1/disk.new\" || exit 3; \
              if command -v mke2fs >/dev/null 2>&1; then \
                mke2fs -q -F -t ext4 \"$1/disk.new\"; \
              else \
                dd if=/dev/zero of=\"$1/disk.new\" bs=64k count=4; \
              fi' sh \"$mnt\" 2>&1); \
         fi; \
         rmdir \"$mnt\" 2>/dev/null || true; \
         case \"$err\" in *'No space left on device'*) ;; *) \
           if [ -w /dev/full ]; then err=$(dd if=/dev/zero of=/dev/full bs=1 count=1 2>&1); fi ;; \
         esac; \
         safe=$(printf '%s' \"$err\" | tr '\\r\\n\"' '   ' | tr '\\\\' '/'); \
         case \"$err\" in \
           *'No space left on device'*) \
             printf '{{\"result\":\"unavailable\",\"what\":\"%s\",\"remedy\":\"free room on the file system of the tools directory, then run `pohunek sandbox setup` again\"}}' \"$safe\" ;; \
           *) \
             printf '{{\"result\":\"failed\",\"message\":\"did not trigger ENOSPC: %s\"}}' \"$safe\" ;; \
         esac",
        mnt = mnt.display()
    )
}

/// The provider of the fixture: it answers every request of the setup, holds
/// `@SLOW@` on the release gate, and writes the disk of the rust tool as
/// `provider` says.
fn supervisor_script(root: &Path, provider: Provider) -> String {
    let mark = root.join("stopped-answering");
    let release = root.join("release-provider");
    let rust = match provider {
        Provider::Full => full_disk_script(root),
        Provider::SlowRustSeed => format!(
            ": > '{}'; while [ ! -e '{}' ]; do sleep 0.05; done; printf '{{\"result\":\"done\"}}'",
            mark.display(),
            release.display()
        ),
        Provider::Answering | Provider::SlowProbe | Provider::SlowProbeTools => {
            DISK_WRITTEN.to_owned()
        }
    };
    let slow = match provider {
        Provider::SlowProbe => "probe",
        Provider::SlowProbeTools => "probe_tools",
        Provider::Answering | Provider::Full | Provider::SlowRustSeed => "",
    };
    PROVIDER
        .replace("@RUST@", &rust)
        .replace("@SLOW@", slow)
        .replace("@MARK@", &mark.display().to_string())
        .replace("@RELEASE@", &release.display().to_string())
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

/// The disk of the tool `name`, if it is there. A tree of a copy that ended is
/// no disk, so only a name ending in `.ext4` counts.
fn disk(root: &Path, name: &str) -> Option<PathBuf> {
    let prefix = format!("{name}-");
    fs::read_dir(tools(root))
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            let named = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(&prefix));
            named
                && path
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("ext4"))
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

/// The tree a copy is written into, once the copy of the tool itself is
/// there: a tree that is made but whose file is not written yet is no sign
/// that the copy began.
fn staged_tool(root: &Path) -> Option<PathBuf> {
    let tree = staged(root)?;
    tree.join("0/bin/tool").is_file().then_some(tree)
}

/// What the last build left out, as the notes of the tools keep it.
fn notes(root: &Path) -> Vec<String> {
    fs::read(tools(root).join("left-out.json"))
        .ok()
        .and_then(|notes| serde_json::from_slice(&notes).ok())
        .unwrap_or_default()
}

/// A git of the host that reads no configuration of the owner, so that a
/// repository of a scenario is built by the rules of the scenario alone.
fn host_git(root: &Path) -> PathBuf {
    let path = root.join("git");
    pohunek_test_support::fs::write_executable(
        &path,
        "#!/bin/sh\nexport GIT_CONFIG_GLOBAL=/dev/null\nexport GIT_CONFIG_NOSYSTEM=1\n\
         exec /usr/bin/git \"$@\"\n",
    )
    .expect("make git run");
    path
}

/// Runs the `git` of a scenario in `repository`.
fn run_git(git: &Path, repository: &Path, arguments: &[&str]) -> String {
    let output = std::process::Command::new(git)
        .arg("-C")
        .arg(repository)
        .args(arguments)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {arguments:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// A repository of one commit at `repository`, by the git of the host.
fn repository_with_one_commit(git: &Path, repository: &Path) {
    fs::create_dir_all(repository).expect("create the repository");
    run_git(git, repository, &["init", "-q", "-b", "main"]);
    fs::write(repository.join("one"), "one").expect("write a file");
    run_git(git, repository, &["add", "one"]);
    run_git(
        git,
        repository,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            "one",
        ],
    );
}

/// The work of a session on `repository`, as the host's own git sees it.
fn work_of(git: &Path, repository: &Path) -> Work {
    Work {
        git: git.to_path_buf(),
        repository: repository.to_path_buf(),
        checkout: Checkout {
            path: "/home/owner/work".to_owned(),
            commit: run_git(git, repository, &["rev-parse", "HEAD"]),
            branch: "sandbox/scenario".to_owned(),
            author_name: "Owner".to_owned(),
            author_email: "owner@example.invalid".to_owned(),
            started: 0,
            extra_ref: None,
        },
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
    // Hold the copy strictly until `held.release()` below (far above
    // `part_deadline` and its 2x backstop) so the gate never races a timer.
    let held = Held::of(&stalled, Duration::from_secs(60));
    let root = fixture.root.clone();
    let host = Arc::clone(&fixture.host);
    let setup = tokio::spawn(async move { host.setup(None).await });

    // The copy waits: what it opened is in the tree of the copy, and it is
    // not the whole of the file.
    let tree = wait_until("the copy of the tool in the tree", || {
        let found = staged_tool(&root);
        async move { found }
    })
    .await;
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
    wait_until("the tree of the copy", || {
        let gone = staged(&root).is_none();
        async move { gone.then_some(()) }
    })
    .await;

    // The tool is left out and named.
    let notes = notes(&root);
    assert!(
        notes
            .iter()
            .any(|note| note.contains("rust") && note.contains("not copied within 2 s")),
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

/// T2: a create that waits for a build in progress gives up within its budget
/// instead of waiting for the build to end.
#[tokio::test]
async fn t2_a_create_waiting_for_a_build_gives_up_within_its_budget() {
    let fixture = Fixture::new_with_budget(Provider::SlowProbeTools, SHORT_BUDGET, SHORT_BUDGET);
    let git = host_git(&fixture.root);
    let repository = fixture.root.join("repository");
    repository_with_one_commit(&git, &repository);

    let host = Arc::clone(&fixture.host);
    let setup = tokio::spawn(async move { host.setup(None).await });
    // The setup holds the build of the tools once its probe of them is asked.
    let mark = fixture.stopped_answering();
    wait_until("the build the setup holds", || {
        let asked = mark.is_file();
        async move { asked.then_some(()) }
    })
    .await;

    let work = work_of(&git, &repository);
    let error = fixture
        .host
        .prepare("s-01WAITING", &work, None)
        .await
        .expect_err("a create waits for the build in progress");
    assert_eq!(error.code, "sandbox_unavailable", "{error:?}");
    assert!(
        error.msg.contains("another sandbox build to finish"),
        "{}",
        error.msg
    );
    // The refused create wrote nothing of the session.
    assert!(
        !fixture
            .root
            .join("sandbox/state/instances/s-01WAITING")
            .exists(),
        "no instance of the refused create is written"
    );

    assert!(
        !setup.is_finished(),
        "prepare gave up while setup was still gated"
    );
    fixture.release();
    let ready = setup.await.expect("setup joins").expect("setup completes");
    assert_eq!(ready.state, SandboxSetupState::Ready, "{ready:?}");
}

/// T15: the status of a host about to start a session waits for no other
/// operation longer than its budget.
#[tokio::test]
async fn t15_a_status_for_a_launch_gives_up_within_its_budget() {
    let fixture = Fixture::new(Provider::SlowProbe, SHORT_BUDGET);
    let host = Arc::clone(&fixture.host);
    let setup = tokio::spawn(async move { host.setup(None).await });
    // The setup holds the turn of the host once its probe is asked.
    let mark = fixture.stopped_answering();
    wait_until("the turn the setup holds", || {
        let asked = mark.is_file();
        async move { asked.then_some(()) }
    })
    .await;

    let budget = Budget::start(SHORT_BUDGET, SHORT_BUDGET);
    let error = fixture
        .host
        .status_for_launch(Some(budget))
        .await
        .expect_err("a status waits for the operation in progress");
    assert_eq!(error.code, "sandbox_unavailable", "{error:?}");
    assert!(error.msg.contains("the sandbox turn lock"), "{}", error.msg);

    assert!(
        !setup.is_finished(),
        "status_for_launch gave up while setup was still gated"
    );
    fixture.release();
    let ready = setup.await.expect("setup joins").expect("setup completes");
    assert_eq!(ready.state, SandboxSetupState::Ready, "{ready:?}");
}

/// T5: a request the provider never answers is given up on once the budget of
/// the create runs out, naming the provider.
#[tokio::test]
async fn t5_a_provider_that_does_not_answer_is_given_up_on_within_the_budget() {
    let fixture = Fixture::new(Provider::SlowProbe, SHORT_BUDGET);

    let budget = Budget::start(SHORT_BUDGET, SHORT_BUDGET);
    let error = fixture
        .host
        .status_for_launch(Some(budget))
        .await
        .expect_err("the provider does not answer");
    assert_eq!(error.code, "sandbox_unavailable", "{error:?}");
    assert!(
        error.msg.contains("did not answer in time"),
        "{}",
        error.msg
    );
    let remedy = error.recover.unwrap_or_default();
    assert!(remedy.contains("sandbox setup"), "{remedy}");
}

/// T4: removing an instance prunes the tool disks no instance names, and the
/// cached probe of the tools that are left stays.
#[tokio::test]
async fn t4_removing_an_instance_keeps_the_probe_cache() {
    let fixture = Fixture::new(Provider::Answering, Duration::from_secs(10));
    let ready = fixture.host.setup(None).await.expect("setup");
    assert_eq!(ready.state, SandboxSetupState::Ready, "{ready:?}");
    let before = fixture.host.status().await.expect("status");
    let probe = tools(&fixture.root).join("probe.json");
    assert!(probe.is_file(), "the probe of the tools is cached");

    // The disks are read before the tree is made, so that only a disk is named.
    let named = |name: &str| disk(&fixture.root, name).map(|path| path.display().to_string());
    let rust = named("rust");
    let node = named("node");

    // A tree a build that ended left behind, which the removal takes with it.
    let stale = tools(&fixture.root).join("rust-0000.tree-9");
    write(&stale.join("0/bin/tool"), "a copy that ended");

    // The record of an instance that names the disks of the tools.
    let instance = "s-01PRUNED";
    let folder = fixture.root.join("sandbox/state/instances").join(instance);
    fs::create_dir_all(&folder).expect("create the instance folder");
    let record = serde_json::json!({
        "plan": {
            "tool_disks": [
                {"path": rust, "mounts": []},
                {"path": node, "mounts": []},
            ],
            "read_only_disks": [
                {"path": named("rootfs-x86_64"), "sha256": "0"},
                {"path": "/nonexistent/seed.ext4", "sha256": "0"},
            ],
        },
    });
    fs::write(folder.join("instance.json"), record.to_string()).expect("write the record");

    fixture.host.remove(instance).await.expect("remove");

    assert!(probe.is_file(), "the probe of the tools stays");
    assert!(!stale.exists(), "the tree no record names is removed");
    let after = fixture.host.status().await.expect("status");
    assert_eq!(before.state, after.state, "{after:?}");
    assert_eq!(before.tools_left_out, after.tools_left_out, "{after:?}");
    assert_eq!(after.state, SandboxSetupState::Ready, "{after:?}");
}

/// The tool share of a create runs out while a tool is being written, and the
/// reserve of the budget still starts the instance.
#[tokio::test]
async fn a_tool_that_spends_the_share_leaves_the_reserve_for_the_instance() {
    let fixture = Fixture::new_with_budget(Provider::SlowRustSeed, RESERVE_BUDGET, RESERVE_BUDGET);
    let git = host_git(&fixture.root);
    let repository = fixture.root.join("repository");
    repository_with_one_commit(&git, &repository);
    let mark = fixture.stopped_answering();

    let prepared = fixture
        .host
        .prepare("s-01RESERVE", &work_of(&git, &repository), None)
        .await
        .expect("the stage of the instance still runs on the reserve");

    // The request the provider never answered is given up on, and the tool it
    // belonged to is named.
    assert!(mark.is_file(), "the provider was asked for the disk");
    assert!(
        prepared
            .notes
            .iter()
            .any(|note| note.contains("rust") && note.contains("did not answer in time")),
        "{:?}",
        prepared.notes
    );
}

/// An extra project-pinned Rust toolchain built during `prepare` is named
/// `rust-pinned-<digest>.ext4`, so a subsequent `status` does not ask the owner
/// to run `pohunek sandbox setup` (which cannot build or clear pinned disks).
#[tokio::test]
async fn pinned_toolchain_disk_does_not_ask_for_setup_after_prepare() {
    let fixture = Fixture::new(Provider::Answering, Duration::from_secs(10));
    let toolchains = fixture.home.join(".rustup/toolchains");
    write(
        &toolchains.join("1.84.0-x86_64-unknown-linux-gnu/bin/rustc"),
        "default rustc",
    );
    write(
        &toolchains.join("1.80.0-x86_64-unknown-linux-gnu/bin/rustc"),
        "pinned rustc",
    );
    write(
        &fixture.home.join(".rustup/settings.toml"),
        "default_toolchain = \"1.84.0-x86_64-unknown-linux-gnu\"\n",
    );
    let ready = fixture.host.setup(None).await.expect("setup");
    assert_eq!(ready.state, SandboxSetupState::Ready, "{ready:?}");

    let git = host_git(&fixture.root);
    let repository = fixture.root.join("repository");
    repository_with_one_commit(&git, &repository);
    fs::write(
        repository.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.80.0\"\n",
    )
    .expect("write rust-toolchain.toml");
    run_git(&git, &repository, &["add", "rust-toolchain.toml"]);
    run_git(
        &git,
        &repository,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            "pin rust",
        ],
    );

    let prepared = fixture
        .host
        .prepare("s-01PINNED", &work_of(&git, &repository), None)
        .await
        .expect("prepare with pinned toolchain");
    assert!(prepared.notes.is_empty(), "{:?}", prepared.notes);
    assert!(
        disk(&fixture.root, "rust-pinned").is_some(),
        "expected rust-pinned disk in {:?}",
        tools(&fixture.root)
    );

    let status = fixture.host.status().await.expect("status");
    assert!(
        status
            .tools_left_out
            .iter()
            .all(|note| !note.contains("not checked") && !note.contains("sandbox setup")),
        "{:?}",
        status.tools_left_out
    );
}

/// Supervisor script that records every staged file path inside each `seed`
/// request's staging tree before reporting success.
fn recording_supervisor_script(root: &Path) -> PathBuf {
    let script = root.join("recording-supervisor");
    let log = root.join("staged.txt");
    let body = format!(
        r#"#!/bin/sh
request=$(cat)
case "$request" in
  *'"action":{{"name":"preflight"'*) action=preflight ;;
  *'"action":{{"name":"setup"'*) action=setup ;;
  *'"action":{{"name":"probe_tools"'*) action=probe_tools ;;
  *'"action":{{"name":"probe"'*) action=probe ;;
  *'"action":{{"name":"seed"'*) action=seed ;;
  *'"action":{{"name":"prepare"'*) action=prepare ;;
  *'"action":{{"name":"remove"'*) action=remove ;;
  *) action=other ;;
esac
case "$action" in
  preflight|setup) printf '{{"result":"done"}}' ;;
  probe) printf '{{"result":"ready","version":"1.2.3"}}' ;;
  seed)
    repo=$(printf '%s' "$request" | sed -n 's/.*"repository":"\([^"]*\)".*/\1/p')
    disk=$(printf '%s' "$request" | sed -n 's/.*"disk":"\([^"]*\)".*/\1/p')
    find "$repo" -mindepth 2 \( -type f -o -type l \) | sed "s|^$repo/||" >> '{log}'
    printf 'a disk' > "$disk"
    printf '{{"result":"done"}}'
    ;;
  probe_tools) printf '{{"result":"tools_probed","failed":[]}}' ;;
  prepare) printf '{{"result":"prepared","arguments":["--instance","s-01"]}}' ;;
  remove) printf '{{"result":"gone"}}' ;;
  *) printf '{{"result":"failed","message":"unexpected request"}}' ;;
esac
"#,
        log = log.display()
    );
    pohunek_test_support::fs::write_executable(&script, body).expect("write recording supervisor");
    script
}

/// Builds a [`SandboxHost`] sharing `fixture`'s sandbox dir and fake image
/// downloads, configured with `supervisor` and `[sandbox] read = read`.
fn read_host_for(fixture: &Fixture, supervisor: PathBuf, read: Vec<PathBuf>) -> SandboxHost {
    let mut host = SandboxHost::new(SandboxHostConfig {
        directory: fixture.root.join("sandbox"),
        supervisor,
        guest: fixture.root.join("guest"),
        machine: MachineSize {
            cpus: 1,
            memory_mib: 512,
            disk_mib: 256,
        },
        idle_export_interval: Duration::from_mins(10),
        home: fixture.home.clone(),
        read,
        create_budget: DEFAULT_CREATE_BUDGET,
        part_deadline: Duration::from_secs(10),
        tool_spare_bytes: TOOL_SPARE_BYTES,
        host_root: fixture.root.clone(),
        network: Policy::default(),
        config_error: None,
    });
    let images = fixture.root.join("sandbox/images");
    let downloads = [
        ("firecracker", "monitor"),
        ("cpu-template-helper", "helper"),
        ("kernel-x86_64", "kernel"),
        ("rootfs-x86_64.ext4", "rootfs"),
    ]
    .into_iter()
    .map(|(name, content)| {
        let file = installed(&images, name, content);
        SandboxDownload {
            url: format!("https://example.invalid/{name}"),
            sha256: file.sha256.clone(),
            bytes: file.bytes,
            packing: SandboxPacking::Plain,
            files: vec![file],
        }
    })
    .collect();
    host.set_downloads(downloads);
    host
}

/// Sets up two symlinked `.docker` cases under `root`: one `.docker` symlink
/// inside a read folder, and one `.docker` symlink named directly in
/// `[sandbox] read`.
fn symlinked_docker_read_folders(root: &Path) -> (PathBuf, PathBuf) {
    let linked_inside = root.join("linked-inside");
    write(
        &linked_inside.join("docker-cfg/config.json"),
        "secret-linked-docker",
    );
    write(
        &linked_inside.join("docker-cfg/docker-cfg-ok.txt"),
        "safe-linked-docker",
    );
    std::os::unix::fs::symlink("docker-cfg", linked_inside.join(".docker"))
        .expect("symlink .docker inside read folder");

    let direct_docker_cfg = root.join("direct-docker-cfg");
    write(
        &direct_docker_cfg.join("config.json"),
        "secret-direct-docker",
    );
    write(
        &direct_docker_cfg.join("direct-docker-ok.txt"),
        "safe-direct-docker",
    );
    let direct_parent = root.join("direct-parent");
    fs::create_dir_all(&direct_parent).expect("create direct-parent");
    let direct_docker_link = direct_parent.join(".docker");
    std::os::unix::fs::symlink(&direct_docker_cfg, &direct_docker_link)
        .expect("symlink directly named .docker");
    (linked_inside, direct_docker_link)
}

/// Items 2 & 3 (#2946): common credential files (`.npmrc`, `.netrc`,
/// `.pypirc`, `.git-credentials`, `.docker/config.json`) stay out of
/// `[sandbox] read` folders even outside tool homes (including through
/// symlinked `.docker` directories), while an ordinary top-level
/// `credentials/` directory goes in (and real uv stores or a top-level
/// `credentials` file stay out).
#[tokio::test]
async fn sandbox_read_blocks_credential_files_and_allows_ordinary_credentials_dir() {
    let fixture = Fixture::new(Provider::Answering, Duration::from_secs(10));
    let supervisor = recording_supervisor_script(&fixture.root);
    let app = fixture.root.join("app");
    write(&app.join("keep.txt"), "safe");
    write(&app.join(".npmrc"), "secret-npm");
    write(&app.join(".netrc"), "secret-netrc");
    write(&app.join(".pypirc"), "secret-pypirc");
    write(&app.join(".git-credentials"), "secret-git");
    write(&app.join(".docker/config.json"), "secret-docker");
    write(&app.join(".docker/README"), "safe-docker-readme");
    write(&app.join("credentials/notes.txt"), "ordinary-dir-content");
    write(&app.join("credentials/.npmrc"), "secret-inside-creds-dir");

    let uv_dir = fixture.root.join("uv");
    write(&uv_dir.join("credentials/token.txt"), "secret-uv");

    let with_toml = fixture.root.join("with-toml");
    write(
        &with_toml.join("credentials/credentials.toml"),
        "secret-toml",
    );
    write(&with_toml.join("credentials/other.txt"), "beside-toml");

    let top_file = fixture.root.join("top-file");
    write(&top_file.join("credentials"), "secret-top-file");
    write(&top_file.join("ok.txt"), "beside-top-file");

    let (linked_inside, direct_docker_link) = symlinked_docker_read_folders(&fixture.root);

    let host = read_host_for(
        &fixture,
        supervisor,
        vec![
            app.clone(),
            uv_dir,
            with_toml,
            top_file,
            linked_inside,
            direct_docker_link,
        ],
    );
    let git = host_git(&fixture.root);
    let repository = fixture.root.join("repository");
    repository_with_one_commit(&git, &repository);

    let prepared = host
        .prepare("s-01READ", &work_of(&git, &repository), None)
        .await
        .expect("prepare succeeds");

    let staged = fs::read_to_string(fixture.root.join("staged.txt")).expect("staged list");
    let has = |suffix: &str| staged.lines().any(|line| line.ends_with(suffix));

    for expected in [
        "keep.txt",
        ".docker/README",
        "credentials/notes.txt",
        "ok.txt",
        "docker-cfg/docker-cfg-ok.txt",
        "direct-docker-ok.txt",
    ] {
        assert!(has(expected), "expected {expected} in staged:\n{staged}");
    }
    for blocked in [
        ".npmrc",
        ".netrc",
        ".pypirc",
        ".git-credentials",
        ".docker/config.json",
        "docker-cfg/config.json",
        "/config.json",
        "token.txt",
        "credentials.toml",
        "other.txt",
        "/credentials",
    ] {
        assert!(
            !has(blocked),
            "blocked {blocked} leaked into staged:\n{staged}"
        );
    }
    assert!(
        prepared
            .notes
            .iter()
            .any(|note| note.contains("(a place of credentials)")),
        "{:?}",
        prepared.notes
    );
}

/// Item 4 (#2946): `leads_to_what_stays` resolves symlinks before collapsing
/// `..` so a link like `sym/../secret` is flagged when it truly leaves the
/// tool folder into `$HOME`, and not flagged when it truly resolves outside
/// `$HOME`.
#[tokio::test]
async fn leads_to_what_stays_follows_symlinks_before_collapsing_dotdot() {
    let fixture = Fixture::new(Provider::Answering, Duration::from_secs(10));
    let bin = fixture.home.join(".cargo/bin");
    // `escape` -> `sym/../secret` where `sym` -> `<home>/private/sub`.
    // Lexical collapse gives `<home>/.cargo/bin/secret` (inside tops);
    // real resolution gives `<home>/private/secret` (inside home, outside tops).
    let private_sub = fixture.home.join("private/sub");
    fs::create_dir_all(&private_sub).expect("create private sub");
    write(&fixture.home.join("private/secret"), "secret");
    std::os::unix::fs::symlink(&private_sub, bin.join("sym")).expect("create sym");
    std::os::unix::fs::symlink("sym/../secret", bin.join("escape")).expect("create escape");

    // `stay` -> `ext/../../../outside` where `ext` -> `<root>/outside-root/a/b`.
    // Lexical collapse gives `<home>/outside` (inside home, outside tops);
    // real resolution gives `<root>/outside` (outside home).
    let outside_dir = fixture.root.join("outside-root/a/b");
    fs::create_dir_all(&outside_dir).expect("create outside dir");
    std::os::unix::fs::symlink(&outside_dir, bin.join("ext")).expect("create ext");
    std::os::unix::fs::symlink("ext/../../../outside", bin.join("stay")).expect("create stay");

    let git = host_git(&fixture.root);
    let repository = fixture.root.join("repository");
    repository_with_one_commit(&git, &repository);

    let prepared = fixture
        .host
        .prepare("s-01LINKS", &work_of(&git, &repository), None)
        .await
        .expect("prepare succeeds");

    let joined = prepared.notes.join("\n");
    assert!(
        joined.contains("escape (a link to sym/../secret)"),
        "expected escape note, got:\n{joined}"
    );
    assert!(
        !joined.contains("stay (a link to ext/../../../outside)"),
        "unexpected false-positive stay note:\n{joined}"
    );
}

/// Creates a bare result repository with a base commit and a tip commit holding
/// three ~200 KB paths whose diffs exceed `MAX_SESSION_DIFF_BYTES`, returning
/// `(work_dir, base_commit, tip_commit)`.
fn write_huge_path_result_repo(
    root: &Path,
    git: &Path,
    session_id: &str,
    tails: &[&str],
) -> (PathBuf, String, String) {
    use std::fmt::Write as _;
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    let work = root.join("work");
    let results = root
        .join("sandbox/results")
        .join(format!("{session_id}.git"));
    fs::create_dir_all(&work).expect("create work");
    fs::create_dir_all(results.parent().expect("results parent")).expect("create results parent");
    repository_with_one_commit(git, &work);
    let base_commit = run_git(git, &work, &["rev-parse", "HEAD"]);

    // Three ~200 KB paths: each `diff --git a/<p> b/<p>` header is ~402 KB
    // (under the 512 KiB `split()` header read cap), and the ~150 KB blob pushes
    // each file over `MAX_SESSION_DIFF_BYTES` so all three go into `left_out`.
    // Without shortening, echoing each path twice in the note produces ~1.2 MB.
    let body = "x\n".repeat(75 * 1024);
    let mut hash_cmd = Command::new(git)
        .arg("-C")
        .arg(&work)
        .args(["hash-object", "-w", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn hash-object");
    hash_cmd
        .stdin
        .take()
        .expect("stdin")
        .write_all(body.as_bytes())
        .expect("write blob");
    let hash_out = hash_cmd.wait_with_output().expect("wait hash-object");
    assert!(hash_out.status.success());
    let blob = String::from_utf8_lossy(&hash_out.stdout).trim().to_owned();

    let deep = format!("{}/", "d".repeat(200)).repeat(1000);
    let mut index_entries = String::new();
    for tail in tails {
        writeln!(index_entries, "100644 {blob}\t{deep}{tail}").expect("write index line");
    }
    let mut idx_cmd = Command::new(git)
        .arg("-C")
        .arg(&work)
        .args(["update-index", "--index-info"])
        .stdin(Stdio::piped())
        .spawn()
        .expect("spawn update-index");
    idx_cmd
        .stdin
        .take()
        .expect("stdin")
        .write_all(index_entries.as_bytes())
        .expect("write index info");
    assert!(idx_cmd.wait().expect("wait update-index").success());

    let tree = run_git(git, &work, &["write-tree"]);
    let tip_commit = run_git(
        git,
        &work,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit-tree",
            &tree,
            "-p",
            &base_commit,
            "-m",
            "huge paths",
        ],
    );
    run_git(git, &work, &["update-ref", "HEAD", &tip_commit]);
    let cloned = Command::new(git)
        .args(["clone", "--bare", "-q"])
        .arg(&work)
        .arg(&results)
        .status()
        .expect("clone bare");
    assert!(cloned.success());
    (work, base_commit, tip_commit)
}

/// Persists a stopped sandboxed session pointing at `(base_commit, tip_commit)`
/// and returns the serialized store file content.
#[expect(
    clippy::too_many_lines,
    reason = "one persisted session record literal"
)]
fn write_stopped_sandbox_store(
    root: &Path,
    session_id: &str,
    work: PathBuf,
    base_commit: String,
    tip_commit: String,
) -> String {
    use pohunek_daemon_store::{DesiredState, RuntimeRecord, SessionRecord, Store};
    use protocol::{
        RuntimeRef, RuntimeState, SandboxAttestation, SandboxKind, SandboxNetwork, SandboxProvider,
        SandboxResult, SandboxSnapshotState, SessionCapabilities, SessionId, SessionInfo,
        SessionSandbox, SessionState, StateSource,
    };

    let now = "2026-12-29T00:00:00Z".to_owned();
    let sandbox = SessionSandbox {
        provider: SandboxProvider::Firecracker,
        kind: SandboxKind::Vm,
        network: SandboxNetwork::Public,
        attestation: SandboxAttestation::Channel,
        login: None,
        login_use: None,
        image: "0".repeat(64),
        base_commit,
        branch: "sandbox/diff-notes".to_owned(),
        result: Some(SandboxResult {
            commit: tip_commit,
            commits_failure: None,
            snapshot_state: SandboxSnapshotState::Clean,
            snapshot: None,
            snapshot_failure: None,
            exported_at: now.clone(),
            left_out: Vec::new(),
            left_out_omitted: 0,
        }),
        fully_exported: true,
        only_memory_left: false,
        taken: None,
        refused: Vec::new(),
    };
    let info = SessionInfo {
        blocked_kind: None,
        agent_error: None,
        activity_epoch: None,
        activity_revision: None,
        spawned_by: None,
        attention_isolated_by: None,
        initial_input: None,
        recovery_note: None,
        id: SessionId(session_id.to_owned()),
        external: Some(false),
        name: Some("diff-notes".to_owned()),
        agent: "shell".to_owned(),
        agent_base: RuntimeRef::shell(),
        agent_display_name: None,
        capabilities: SessionCapabilities::default(),
        cwd: work,
        cwd_source: None,
        pid: 0,
        runtime: None,
        cols: 80,
        rows: 24,
        state: SessionState::Done,
        state_source: StateSource::Process,
        activity: None,
        subagents: Vec::new(),
        background: None,
        active_agent: None,
        active_agent_base: None,
        active_agent_pid: None,
        active_agent_session_id: None,
        active_agent_session_path: None,
        native_last_activity_at: None,
        native_session_id: None,
        native_session_path: None,
        project_id: None,
        project_label: None,
        is_linked_worktree: None,
        repo: None,
        branch: None,
        worktree_path: None,
        warnings: Vec::new(),
        capability_refusals: None,
        children: None,
        placement: None,
        output_force_closed: false,
        preparation: None,
        custody: None,
        metadata: std::collections::BTreeMap::new(),
        created_at: now.clone(),
        updated_at: now.clone(),
        ended_at: Some(now),
        exit_code: Some(0),
        agent_options: std::collections::BTreeMap::new(),
        skip_repo_hooks: false,
        attach_ownership: None,
        sandbox: Some(Box::new(sandbox)),
    };
    let store_path = root.join("metadata.jsonl");
    Store::new(store_path.clone())
        .record_session(&SessionRecord {
            create_request: None,
            launch_rights: None,
            worker_process: None,
            custody: None,
            schema_version: 1,
            session_id: session_id.to_owned(),
            desired_state: DesiredState::Stopped,
            transaction: None,
            info,
            recovery: None,
            active_agent_origin: None,
            native_identity_ordering: None,
            runtime: RuntimeRecord {
                state: RuntimeState::Terminal,
                worker_id: None,
                worker_instance_id: None,
                service_id: None,
                generation: None,
                executable: None,
                reason: None,
            },
        })
        .expect("record session");
    fs::read_to_string(&store_path).expect("read store")
}

/// Item 1 (#2946): `session.diff` bounds `not shown for its size` notes when
/// omitted files have huge paths so the JSON-RPC response stays within
/// `MAX_CONTROL_LINE_BYTES`.
#[tokio::test]
async fn session_diff_bounds_notes_for_very_long_omitted_paths() {
    use protocol::{method, SessionDiffResult, MAX_CONTROL_LINE_BYTES};
    use serde_json::json;

    let fixture = pohunek_test_support::tempdir_with_prefix("ph-diff-notes-").expect("tempdir");
    let root = fixture.path();
    let git = host_git(root);
    let session_id = "s-diff-notes";
    let tails = ["tail-alpha", "tail-beta", "tail-gamma"];
    let (work, base_commit, tip_commit) =
        write_huge_path_result_repo(root, &git, session_id, &tails);
    let store_content =
        write_stopped_sandbox_store(root, session_id, work, base_commit, tip_commit);

    let servers = crate::package_methods::spawn_servers_configured(
        "diff-notes",
        Some(&store_content),
        |_| {},
    )
    .await;
    servers
        .registry
        .reconcile_workers()
        .await
        .expect("load persisted session");
    servers.registry.enable_sandbox(SandboxHostConfig {
        directory: root.join("sandbox"),
        supervisor: root.join("missing-supervisor"),
        guest: root.join("missing-guest"),
        machine: MachineSize {
            cpus: 1,
            memory_mib: 512,
            disk_mib: 256,
        },
        idle_export_interval: Duration::from_mins(10),
        home: root.join("home"),
        read: Vec::new(),
        create_budget: DEFAULT_CREATE_BUDGET,
        part_deadline: Duration::from_secs(10),
        tool_spare_bytes: TOOL_SPARE_BYTES,
        host_root: root.to_path_buf(),
        network: Policy::default(),
        config_error: None,
    });
    let mut local = crate::package_methods::connect_unix(&servers.socket).await;
    let diff: SessionDiffResult = crate::package_methods::call(
        &mut local,
        method::SESSION_DIFF,
        json!({"session_id": session_id}),
    )
    .await;

    let serialized = serde_json::to_string(&diff).expect("serialize diff result");
    assert!(
        serialized.len() < MAX_CONTROL_LINE_BYTES,
        "response exceeded line limit: {} bytes",
        serialized.len()
    );
    assert!(diff.truncated, "expected truncated diff");
    let note = diff.note.expect("expected note");
    assert!(note.contains("bytes shortened"), "{note}");
    assert!(!note.contains("git --no-pager"), "{note}");
    for tail in tails {
        assert!(note.contains(tail), "missing {tail} in note: {note}");
    }
}
