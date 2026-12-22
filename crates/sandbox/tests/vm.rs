//! The provider with a real Firecracker and KVM.
//!
//! These scenarios run when the four variables below name the host files, and
//! otherwise say that they were skipped. `POHUNEK_SANDBOX_E2E=1` turns the
//! skip into a failure.
//!
//! - `POHUNEK_SANDBOX_FIRECRACKER`, `POHUNEK_SANDBOX_CPU_HELPER`: the release
//!   binaries of one Firecracker version;
//! - `POHUNEK_SANDBOX_KERNEL`, `POHUNEK_SANDBOX_ROOTFS`: a guest kernel and
//!   root image, in a directory only the owner writes.

use std::path::{Path, PathBuf};

use pohunek_sandbox::firecracker::{run, Firecracker, Images};
use pohunek_sandbox::{Artifact, InstanceId, Plan, Readiness, SandboxError, VsockPort};

use crate::files::digest;

const MONITOR: &str = "POHUNEK_SANDBOX_FIRECRACKER";
const HELPER: &str = "POHUNEK_SANDBOX_CPU_HELPER";
const KERNEL: &str = "POHUNEK_SANDBOX_KERNEL";
const ROOTFS: &str = "POHUNEK_SANDBOX_ROOTFS";
const REQUIRE: &str = "POHUNEK_SANDBOX_E2E";

fn artifact(path: PathBuf) -> Artifact {
    let content = std::fs::read(&path).expect("read the host file");
    Artifact {
        sha256: digest(&content),
        path,
    }
}

/// The host files, or `None` with a message when they are not named.
fn images(initrd: &Path) -> Option<Images> {
    let (Some(monitor), Some(helper), Some(kernel), Some(rootfs)) = (
        std::env::var_os(MONITOR),
        std::env::var_os(HELPER),
        std::env::var_os(KERNEL),
        std::env::var_os(ROOTFS),
    ) else {
        assert!(
            std::env::var_os(REQUIRE).is_none(),
            "this host must run the machine scenarios, but its files are not named"
        );
        eprintln!("SKIPPED, needs KVM and {MONITOR}, {HELPER}, {KERNEL}, {ROOTFS}");
        return None;
    };
    Some(Images {
        monitor: artifact(monitor.into()),
        template_helper: artifact(helper.into()),
        kernel: artifact(kernel.into()),
        initrd: artifact(initrd.to_path_buf()),
        root_disk: artifact(rootfs.into()),
    })
}

#[test]
fn a_machine_whose_guest_reports_nothing_ends_as_not_applied() {
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    // Not an initial ramdisk: the kernel panics and the monitor exits, so no
    // report ever arrives.
    let initrd = directory.path().join("initrd");
    std::fs::write(&initrd, "no helper").expect("write");
    let Some(images) = images(&initrd) else {
        return;
    };
    let provider = Firecracker {
        state_directory: directory.path().join("state"),
        supervisor: pohunek_test_support::bin_exe("pohunek-sandbox"),
        images,
    };
    let id = InstanceId::new("s-gate").expect("instance id");
    let plan = Plan {
        instance: id.clone(),
        kernel: provider.images.kernel.clone(),
        initrd: provider.images.initrd.clone(),
        read_only_disks: vec![provider.images.root_disk.clone()],
        session_disk: directory.path().join("state/instances/s-gate/session.ext4"),
        session_disk_mib: 64,
        vsock: vec![VsockPort::Control],
        cpus: 1,
        memory_mib: 512,
    };

    let missing = provider.probe();
    assert!(
        matches!(&missing, Readiness::Missing { what, .. } if what.contains("not set up")),
        "{missing:?}"
    );
    provider.setup().expect("setup checks the CPU template");
    let ready = provider.probe();
    assert!(matches!(ready, Readiness::Ready { .. }), "{ready:?}");

    provider.prepare(&plan).expect("prepare");
    provider.prepare(&plan).expect("prepare again");
    let other = Plan {
        memory_mib: 768,
        ..plan
    };
    provider
        .prepare(&other)
        .expect_err("another plan under one id");
    let command = provider.launch(&id).expect("launch command");
    assert_eq!(command.program, provider.supervisor);

    let ended = run(&provider.state_directory, &id).expect_err("no report");
    assert!(
        matches!(&ended, SandboxError::NotApplied { reason } if reason.contains("before its report: exit status: 0")),
        "{ended}"
    );
}
