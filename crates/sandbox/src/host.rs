//! What of this host the provider depends on: processor vendor, kernel and the
//! restrictions on user namespaces.

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Switch with which Ubuntu 23.10 and later restrict user namespaces to
/// programs that an `AppArmor` profile allows.
const APPARMOR_RESTRICTION: &str = "proc/sys/kernel/apparmor_restrict_unprivileged_userns";
/// The profile the remedy names, which the CI scenario loads as it is.
const APPARMOR_PROFILE: &str = include_str!("../apparmor/bwrap");
/// Release string of the running kernel.
const KERNEL_RELEASE: &str = "proc/sys/kernel/osrelease";

/// A processor vendor that has a CPU template.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Vendor {
    /// AMD; the guest must not see SVM.
    Amd,
    /// Intel; the guest must not see VMX.
    Intel,
}

impl Vendor {
    /// The vendor of this processor, or `None` for one without a template.
    #[cfg(target_arch = "x86_64")]
    #[must_use]
    pub fn of_this_processor() -> Option<Self> {
        let leaf = std::arch::x86_64::__cpuid(0);
        // The vendor string lies in EBX, EDX, ECX in this order.
        let name: Vec<u8> = [leaf.ebx, leaf.edx, leaf.ecx]
            .iter()
            .flat_map(|word| word.to_le_bytes())
            .collect();
        match name.as_slice() {
            b"AuthenticAMD" => Some(Self::Amd),
            b"GenuineIntel" => Some(Self::Intel),
            _ => None,
        }
    }

    /// Processors of this architecture have no template.
    #[cfg(not(target_arch = "x86_64"))]
    #[must_use]
    pub fn of_this_processor() -> Option<Self> {
        None
    }

    /// The Firecracker CPU template that hides virtualization from the guest.
    ///
    /// A template naming an entry the processor lacks makes the launch fail, so
    /// there is one per vendor.
    #[must_use]
    pub const fn template(self) -> &'static str {
        match self {
            Self::Amd => include_str!("templates/amd.json"),
            Self::Intel => include_str!("templates/intel.json"),
        }
    }
}

/// The release of the running kernel.
///
/// # Errors
///
/// Returns the error of the read.
pub(crate) fn kernel_release(root: &Path) -> std::io::Result<String> {
    Ok(fs::read_to_string(root.join(KERNEL_RELEASE))?
        .trim()
        .to_owned())
}

/// Whether `said`, what a jail wrote to its error pipe, is bubblewrap's own
/// report that it could not set the jail up. A program it cannot start inside
/// (`execvp`) is a matter of that program.
pub(crate) fn bubblewrap_could_not_jail(said: &str) -> bool {
    let said = said.trim_start();
    said.starts_with("bwrap: ") && !said.contains("execvp")
}

/// What to tell the owner when bubblewrap could not make a jail with
/// `failure`: the reason and one step that fixes it.
///
/// `root` is the host's file system root.
#[must_use]
pub fn jail_refusal(root: &Path, failure: &str) -> (String, String) {
    let restricted =
        fs::read_to_string(root.join(APPARMOR_RESTRICTION)).is_ok_and(|value| value.trim() == "1");
    if restricted {
        (
            format!(
                "AppArmor restricts unprivileged user namespaces \
                 (kernel.apparmor_restrict_unprivileged_userns=1) and bubblewrap could not make \
                 a jail: {failure}"
            ),
            format!(
                "Allow bubblewrap alone: save '{APPARMOR_PROFILE}' as /etc/apparmor.d/bwrap \
                 and run: sudo apparmor_parser -r /etc/apparmor.d/bwrap"
            ),
        )
    } else {
        (
            format!("bubblewrap could not make a jail: {failure}"),
            "Enable unprivileged user namespaces for your account".to_owned(),
        )
    }
}
