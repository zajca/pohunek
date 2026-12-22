//! `sandbox.status` and `sandbox.setup` through a daemon's control socket.
//!
//! The setup with real files needs KVM and the `POHUNEK_SANDBOX_*` files of the
//! machine scenarios, and says when it was skipped.

// Rust guideline compliant 2026-12-22

use std::path::{Path, PathBuf};

use pohunek_daemon::sandbox_host::{MachineSize, SandboxHost, SandboxHostConfig, Work};
use pohunek_sandbox::Checkout;
use protocol::{method, DaemonDoctorResult, DoctorStatus, SandboxSetupState, SandboxStatus};
use serde_json::json;
use tokio::net::UnixStream;
use tokio_util::codec::{Framed, LinesCodec};

use crate::package_methods::{call, connect_tcp, connect_unix, refused, spawn_servers_over};

/// The outcome of the `sandbox` check of `daemon.doctor`, when it has one.
async fn doctor_sandbox(local: &mut Framed<UnixStream, LinesCodec>) -> Option<DoctorStatus> {
    let result: DaemonDoctorResult = call(local, method::DAEMON_DOCTOR, json!(null)).await;
    result
        .report
        .checks
        .into_iter()
        .find(|check| check.name == "sandbox")
        .map(|check| check.status)
}

fn config(directory: &Path, supervisor: PathBuf, guest: PathBuf) -> SandboxHostConfig {
    SandboxHostConfig {
        directory: directory.join("sandbox"),
        supervisor,
        guest,
        machine: MachineSize {
            cpus: 1,
            memory_mib: 512,
            disk_mib: 256,
        },
    }
}

#[tokio::test]
async fn a_daemon_without_the_sandbox_or_its_programs_installs_nothing() {
    let servers = spawn_servers_over("sandbox-none", None).await;
    let mut local = connect_unix(&servers.socket).await;
    let directory = pohunek_test_support::tempdir().expect("fixture directory");

    let off: SandboxStatus = call(&mut local, method::SANDBOX_STATUS, json!(null)).await;
    assert_eq!(off.state, SandboxSetupState::Off);
    assert!(off.downloads.is_empty(), "{off:?}");
    let refusal = refused(&mut local, method::SANDBOX_SETUP, json!({})).await;
    assert_eq!(refusal.code, "sandbox_unavailable");

    let absent = directory.path().join("pohunek-sandbox");
    servers
        .registry
        .enable_sandbox(config(directory.path(), absent.clone(), absent.clone()));
    let status: SandboxStatus = call(&mut local, method::SANDBOX_STATUS, json!(null)).await;
    assert_eq!(status.state, SandboxSetupState::Unavailable);
    let what = status.what.expect("what is missing");
    assert!(what.contains(&absent.display().to_string()), "{what}");
    assert!(status.remedy.is_some() && status.downloads.is_empty());
    assert!(!directory.path().join("sandbox").exists());
}

/// An instance for a repository: its seed holds the base commit's history and
/// nothing else of the repository.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn instance_for_a_repository(directory: &Path, config: SandboxHostConfig) {
    let repository = directory.join("repository");
    std::fs::create_dir(&repository).expect("create the repository");
    let git = |arguments: &[&str]| {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&repository)
            .args([
                "-c",
                "user.name=Owner",
                "-c",
                "user.email=owner@example.invalid",
            ])
            .args(arguments)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .expect("run git");
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        String::from_utf8(output.stdout)
            .expect("text")
            .trim()
            .to_owned()
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["commit", "-q", "--allow-empty", "-m", "base"]);
    let base = git(&["rev-parse", "HEAD"]);
    git(&["checkout", "-q", "-b", "other"]);
    git(&["commit", "-q", "--allow-empty", "-m", "elsewhere"]);
    let elsewhere = git(&["rev-parse", "HEAD"]);
    let work = Work {
        repository: repository.clone(),
        checkout: Checkout {
            path: "/home/owner/work".to_owned(),
            commit: base.clone(),
            branch: "sandbox/scenario".to_owned(),
            author_name: "Owner".to_owned(),
            author_email: "owner@example.invalid".to_owned(),
        },
    };
    let host = SandboxHost::new(config);
    let prepared = host
        .prepare("s-01PREPARED", &work)
        .await
        .expect("prepare an instance");
    assert_eq!(prepared.launch.instance, "s-01PREPARED");
    assert_eq!(
        prepared.launch.arguments.first().map(String::as_str),
        Some("run")
    );
    let seed = directory.join("sandbox/seeds").join(format!("{base}.git"));
    let has = |object: &str| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(&seed)
            .args(["cat-file", "-e", object])
            .status()
            .expect("run git")
            .success()
    };
    assert!(has(&base), "the base commit is in the seed");
    assert!(!has(&elsewhere), "nothing else is");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
async fn a_setup_installs_only_the_pinned_files_and_makes_the_host_ready() {
    let files = [
        std::env::var_os("POHUNEK_SANDBOX_KERNEL"),
        std::env::var_os("POHUNEK_SANDBOX_ROOTFS"),
        std::env::var_os("POHUNEK_SANDBOX_FIRECRACKER"),
        std::env::var_os("POHUNEK_SANDBOX_CPU_HELPER"),
        std::env::var_os("POHUNEK_SANDBOX_GUEST"),
        std::env::var_os("POHUNEK_SANDBOX_SUPERVISOR"),
    ]
    .map(|value| value.map(PathBuf::from));
    let [Some(kernel), Some(rootfs), Some(monitor), Some(helper), Some(guest), Some(supervisor)] =
        files
    else {
        assert!(
            std::env::var_os("POHUNEK_SANDBOX_E2E").is_none(),
            "this host must run the machine scenarios, but its files are not named"
        );
        eprintln!("SKIPPED, needs KVM and the POHUNEK_SANDBOX_* files");
        return;
    };
    let servers = spawn_servers_over("sandbox-setup", None).await;
    let mut local = connect_unix(&servers.socket).await;
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    servers
        .registry
        .enable_sandbox(config(directory.path(), supervisor.clone(), guest.clone()));

    let fresh: SandboxStatus = call(&mut local, method::SANDBOX_STATUS, json!(null)).await;
    assert_eq!(fresh.state, SandboxSetupState::NotSetUp, "{fresh:?}");
    assert_eq!(fresh.downloads.len(), 3, "{fresh:?}");

    assert_eq!(doctor_sandbox(&mut local).await, None, "never set up");

    // What a client hands over: every file under the name the daemon gave it.
    let source = directory.path().join("source");
    std::fs::create_dir(&source).expect("create the source directory");
    let given = [
        ("firecracker", &monitor),
        ("cpu-template-helper", &helper),
        ("rootfs-x86_64.ext4", &rootfs),
    ];
    for (name, path) in given {
        std::os::unix::fs::symlink(path, source.join(name)).expect("link a file");
    }
    let mut altered = std::fs::read(&kernel).expect("read the kernel");
    altered[0] ^= 1;
    std::fs::write(source.join("kernel-x86_64"), altered).expect("write an altered kernel");
    let params = json!({ "source_directory": source });
    let mut remote = connect_tcp(servers.addr).await;
    let refusal = refused(&mut remote, method::SANDBOX_SETUP, params.clone()).await;
    assert_eq!(refusal.code, "local_only_method");
    let refusal = refused(&mut local, method::SANDBOX_SETUP, params.clone()).await;
    assert_eq!(refusal.code, "sandbox_unavailable");
    assert!(refusal.msg.contains("not the released file"), "{refusal:?}");
    let still: SandboxStatus = call(&mut local, method::SANDBOX_STATUS, json!(null)).await;
    assert_eq!(still.state, SandboxSetupState::NotSetUp);
    let missing: Vec<_> = still
        .downloads
        .iter()
        .flat_map(|download| &download.files)
        .map(|file| file.name.as_str())
        .collect();
    assert!(missing.contains(&"kernel-x86_64"), "{missing:?}");

    std::fs::copy(&kernel, source.join("kernel-x86_64")).expect("copy the kernel");
    let ready: SandboxStatus = call(&mut local, method::SANDBOX_SETUP, params).await;
    assert_eq!(ready.state, SandboxSetupState::Ready, "{ready:?}");
    assert!(ready.version.is_some(), "{ready:?}");
    let again: SandboxStatus = call(&mut local, method::SANDBOX_STATUS, json!(null)).await;
    assert_eq!(again.state, SandboxSetupState::Ready, "{again:?}");
    let repeated: SandboxStatus = call(&mut local, method::SANDBOX_SETUP, json!({})).await;
    assert_eq!(repeated.state, SandboxSetupState::Ready, "{repeated:?}");

    assert_eq!(doctor_sandbox(&mut local).await, Some(DoctorStatus::Ok));

    let files = config(directory.path(), supervisor, guest);
    instance_for_a_repository(directory.path(), files).await;

    // A damaged file is asked for again, and replaced.
    let installed = std::fs::read_dir(directory.path().join("sandbox/images"))
        .expect("the installed files")
        .map(|entry| entry.expect("an entry").path().join("kernel-x86_64"))
        .find(|path| path.is_file())
        .expect("the installed kernel");
    let mut damaged = std::fs::read(&installed).expect("read the installed kernel");
    damaged[0] ^= 1;
    std::fs::remove_file(&installed).expect("remove it");
    std::fs::write(&installed, damaged).expect("damage it");
    let broken: SandboxStatus = call(&mut local, method::SANDBOX_STATUS, json!(null)).await;
    assert_eq!(broken.state, SandboxSetupState::NotSetUp, "{broken:?}");
    let again: Vec<_> = broken
        .downloads
        .iter()
        .flat_map(|download| &download.files)
        .map(|file| file.name.as_str())
        .collect();
    assert_eq!(again, ["kernel-x86_64"]);
    assert_eq!(doctor_sandbox(&mut local).await, Some(DoctorStatus::Warn));
    let params = json!({ "source_directory": source });
    let repaired: SandboxStatus = call(&mut local, method::SANDBOX_SETUP, params).await;
    assert_eq!(repaired.state, SandboxSetupState::Ready, "{repaired:?}");
}
