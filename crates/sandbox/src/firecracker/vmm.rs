//! The jail of the virtual machine monitor and the configuration it reads.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Value};

use crate::jail::{Access, Jail, Mount, Network, OpenedFile, Source};
use crate::Plan;

/// The monitor inside its jail.
const MONITOR: &str = "/d/firecracker";
/// Guest kernel inside the jail.
const KERNEL: &str = "/d/vmlinux";
/// Guest helper inside the jail.
const INITRD: &str = "/d/initrd";
/// Machine configuration inside the jail.
pub(super) const CONFIG: &str = "/d/config.json";
/// CPU template inside the jail.
pub(super) const TEMPLATE: &str = "/d/cpu.json";
/// Socket directory inside the jail.
const SOCKETS: &str = "/s";
/// The vsock socket of the machine; a guest connection to port `N` goes to the
/// host socket `<this>_N`.
const VSOCK: &str = "/s/v";
/// The device the monitor runs virtual processors with.
const KVM: &str = "/dev/kvm";
/// Context id of the guest; 0 to 2 are reserved by vsock.
const GUEST_CID: u32 = 3;
/// Kernel command line. The serial console is kept quiet, a panic reboots so
/// that the monitor exits, and the processor's random source is trusted so
/// that boot does not wait for entropy.
const BOOT_ARGUMENTS: &str = "console=ttyS0 reboot=k panic=-1 quiet loglevel=1 random.trust_cpu=on";

/// The opened, checked files of a machine.
#[derive(Debug)]
pub(super) struct MachineFiles {
    pub(super) kernel: Arc<OpenedFile>,
    pub(super) initrd: Arc<OpenedFile>,
    pub(super) read_only_disks: Vec<Arc<OpenedFile>>,
    /// Absent for the setup check, which gives the machine no writable disk.
    pub(super) session_disk: Option<Arc<OpenedFile>>,
}

fn disk_path(index: usize) -> String {
    format!("/d/disk{index}")
}

/// The configuration of the machine `plan` describes: its disks in the plan's
/// order, the writable one last, a vsock device, the CPU template and no
/// network card.
pub(super) fn configuration(plan: &Plan) -> Value {
    machine_configuration(
        plan.read_only_disks.len() + plan.tool_disks.len(),
        plan.cpus,
        plan.memory_mib,
    )
}

/// The configuration of a probe machine: the root image and the tool disks,
/// read-only, and one writable disk for the overlay the guest builds on the
/// root image.
///
/// The machine has no network card, no seed and no login: it reads the disks
/// and starts the programs of their folders.
pub(super) fn probe_configuration(tool_disks: usize, cpus: u8, memory_mib: u32) -> Value {
    // The root image comes first, the tool disks follow it.
    machine_configuration(tool_disks + 1, cpus, memory_mib)
}

/// The configuration of a machine with `read_only` read-only disks and one
/// writable disk: the disks in that order, a vsock device, the CPU template
/// and no network card.
fn machine_configuration(read_only: usize, cpus: u8, memory_mib: u32) -> Value {
    let drives: Vec<Value> = (0..=read_only)
        .map(|index| {
            let writable = index == read_only;
            let mut drive = json!({
                "drive_id": format!("disk{index}"),
                "path_on_host": disk_path(index),
                "is_root_device": false,
                "is_read_only": !writable,
            });
            // The default, `Unsafe`, offers the guest no flush, so what it
            // synced stays in the host's page cache and a power loss of the
            // host loses it. `Writeback` makes a flush an `fsync` of the disk.
            if writable {
                drive["cache_type"] = json!("Writeback");
            }
            drive
        })
        .collect();
    json!({
        "boot-source": {
            "kernel_image_path": KERNEL,
            "initrd_path": INITRD,
            "boot_args": BOOT_ARGUMENTS,
        },
        "drives": drives,
        "machine-config": {"vcpu_count": cpus, "mem_size_mib": memory_mib},
        "vsock": {"guest_cid": GUEST_CID, "uds_path": VSOCK},
        "cpu-config": TEMPLATE,
    })
}

fn opened(file: &Arc<OpenedFile>, inside: impl Into<PathBuf>, access: Access) -> Mount {
    Mount {
        source: Source::Opened(Arc::clone(file)),
        inside: inside.into(),
        access,
    }
}

fn plain(host: &Path, inside: &str, access: Access) -> Mount {
    Mount {
        source: Source::Path(host.to_path_buf()),
        inside: inside.into(),
        access,
    }
}

/// A jail that sees the machine's files and `/dev/kvm`, and runs `program`
/// with `args`.
pub(super) fn jail(
    program: &Arc<OpenedFile>,
    files: &MachineFiles,
    mounts: Vec<(&Path, &str, Access)>,
    args: &[&str],
) -> Jail {
    let mut all = vec![
        opened(program, MONITOR, Access::ReadOnly),
        opened(&files.kernel, KERNEL, Access::ReadOnly),
        opened(&files.initrd, INITRD, Access::ReadOnly),
    ];
    for (index, disk) in files.read_only_disks.iter().enumerate() {
        all.push(opened(disk, disk_path(index), Access::ReadOnly));
    }
    if let Some(disk) = &files.session_disk {
        all.push(opened(
            disk,
            disk_path(files.read_only_disks.len()),
            Access::ReadWrite,
        ));
    }
    all.extend(
        mounts
            .into_iter()
            .map(|(host, inside, access)| plain(host, inside, access)),
    );
    all.push(plain(Path::new(KVM), KVM, Access::Device));
    Jail {
        network: Network::Isolated,
        mounts: all,
        program: MONITOR.into(),
        args: args.iter().map(Into::into).collect(),
        keep_open: None,
        env: Vec::new(),
    }
}

/// The mount of the socket directory.
pub(super) fn sockets(host: &Path) -> (&Path, &'static str, Access) {
    (host, SOCKETS, Access::ReadWrite)
}
