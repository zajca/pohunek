//! Reads host and per-cgroup memory figures for the pressure watcher and `doctor`.
//!
//! A [`MemorySampler`] reads the kernel's text interfaces below two roots:
//! production uses `/proc` and `/sys/fs/cgroup` ([`MemorySampler::host`]), tests
//! point it at a fixture tree in the kernel's own file formats
//! ([`MemorySampler::with_roots`]). Every read is bounded to
//! [`MAX_READ_BYTES`], every cgroup path is a validated [`ControlGroupPath`]
//! joined below the root, and a missing optional source is a value, not an
//! error: a host without pressure stall information has no [`Pressure`], and a
//! session whose cgroup has gone has no [`CgroupUsage`].
//!
//! Only Linux exposes these interfaces. [`MemorySampler::host`] reports
//! [`Error::Unsupported`] on every other target.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use crate::process::ControlGroupPath;

// Rust guideline compliant 2026-12-10

/// Largest file this module reads; `/proc/meminfo` is about 1.5 KiB, so 64 KiB
/// leaves room for a kernel that adds fields and bounds a hostile fixture.
pub const MAX_READ_BYTES: u64 = 64 * 1024;

const MEMINFO_FILE: &str = "meminfo";
const PRESSURE_FILE: &str = "pressure/memory";
const CGROUP_CURRENT_FILE: &str = "memory.current";
const CGROUP_SWAP_CURRENT_FILE: &str = "memory.swap.current";
const CGROUP_CONTROLLERS_FILE: &str = "cgroup.controllers";
const BYTES_PER_KIB: u64 = 1024;

/// Directory of the unified hierarchy.
#[cfg(target_os = "linux")]
const SYSTEM_CGROUP_ROOT: &str = "/sys/fs/cgroup";

/// Directory of the kernel's process information.
#[cfg(target_os = "linux")]
const SYSTEM_PROC_ROOT: &str = "/proc";

/// A failure while reading a memory figure.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The target has no such interface.
    #[error("memory sampling is not supported on this platform")]
    Unsupported,
    /// A file could not be read.
    #[error("failed to read {}: {source}", path.display())]
    Io {
        /// The file.
        path: PathBuf,
        /// The failure.
        #[source]
        source: io::Error,
    },
    /// A required field is absent from a file.
    #[error("{} has no `{field}` field", path.display())]
    MissingField {
        /// The file.
        path: PathBuf,
        /// The absent field.
        field: &'static str,
    },
    /// A field or file is not in the kernel's format.
    #[error("{} holds a malformed `{field}` value", path.display())]
    Malformed {
        /// The file.
        path: PathBuf,
        /// The field that did not parse.
        field: &'static str,
    },
}

/// Memory of the whole host, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostMemory {
    /// `MemTotal`.
    pub total_bytes: u64,
    /// `MemAvailable`: what a new allocation can use without swapping.
    pub available_bytes: u64,
    /// `SwapTotal`; zero without swap.
    pub swap_total_bytes: u64,
    /// `SwapFree`.
    pub swap_free_bytes: u64,
    /// `Shmem`: tmpfs and shared memory, which killing processes does not free;
    /// `None` when the kernel omits the field.
    pub shmem_bytes: Option<u64>,
}

impl HostMemory {
    /// `MemAvailable` as a percentage of `MemTotal` for display, rounded to the
    /// nearest whole percent within `0..=100`.
    #[must_use]
    pub fn available_percent(&self) -> u8 {
        percent_of(self.available_bytes, self.total_bytes)
    }

    /// `SwapFree` as a percentage of `SwapTotal` for display; `None` without swap.
    #[must_use]
    pub fn swap_free_percent(&self) -> Option<u8> {
        (self.swap_total_bytes > 0).then(|| percent_of(self.swap_free_bytes, self.swap_total_bytes))
    }

    /// Whether `MemAvailable` is at most `percent` of `MemTotal`, compared
    /// exactly without rounding.
    #[must_use]
    pub fn available_at_most(&self, percent: u8) -> bool {
        at_most_percent(self.available_bytes, self.total_bytes, percent)
    }

    /// Whether `SwapFree` is at most `percent` of `SwapTotal`, compared exactly;
    /// `None` without swap.
    #[must_use]
    pub fn swap_free_at_most(&self, percent: u8) -> Option<bool> {
        (self.swap_total_bytes > 0)
            .then(|| at_most_percent(self.swap_free_bytes, self.swap_total_bytes, percent))
    }
}

/// `part / whole` as a percentage rounded to the nearest whole number and capped
/// at 100; zero for an empty whole.
fn percent_of(part: u64, whole: u64) -> u8 {
    if whole == 0 {
        return 0;
    }
    let percent = (u128::from(part) * 100 + u128::from(whole) / 2) / u128::from(whole);
    u8::try_from(percent.min(100)).unwrap_or(100)
}

/// Whether `part` is at most `percent` percent of `whole`, without rounding.
fn at_most_percent(part: u64, whole: u64, percent: u8) -> bool {
    u128::from(part) * 100 <= u128::from(whole) * u128::from(percent)
}

/// Pressure stall information of memory: the share of the last 10 and 60
/// seconds tasks stalled, in percent.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pressure {
    /// `some avg10`: some task waited for memory.
    pub some_avg10: f64,
    /// `some avg60`.
    pub some_avg60: f64,
    /// `full avg10`: every task waited for memory.
    pub full_avg10: f64,
    /// `full avg60`.
    pub full_avg60: f64,
}

/// Memory a cgroup holds, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CgroupUsage {
    /// `memory.current`: resident and cache memory charged to the group.
    pub current_bytes: u64,
    /// `memory.swap.current`; zero when the kernel does not account swap.
    pub swap_current_bytes: u64,
}

impl CgroupUsage {
    /// Memory plus swap, the figure sessions are ranked by.
    #[must_use]
    pub fn total_bytes(&self) -> u64 {
        self.current_bytes.saturating_add(self.swap_current_bytes)
    }
}

/// Reads memory figures below a `/proc` root and a cgroup-v2 root.
#[derive(Debug, Clone)]
pub struct MemorySampler {
    proc_root: PathBuf,
    cgroup_root: PathBuf,
}

impl MemorySampler {
    /// A sampler of the running host.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Unsupported`] on every target but Linux.
    pub fn host() -> Result<Self, Error> {
        #[cfg(target_os = "linux")]
        {
            Ok(Self::with_roots(SYSTEM_PROC_ROOT, SYSTEM_CGROUP_ROOT))
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(Error::Unsupported)
        }
    }

    /// A sampler reading `proc_root` (holding `meminfo` and `pressure/memory`)
    /// and `cgroup_root` (a cgroup-v2 mount).
    #[must_use]
    pub fn with_roots(proc_root: impl Into<PathBuf>, cgroup_root: impl Into<PathBuf>) -> Self {
        Self {
            proc_root: proc_root.into(),
            cgroup_root: cgroup_root.into(),
        }
    }

    /// Reads `meminfo`.
    ///
    /// # Errors
    ///
    /// Returns an error when the file is unreadable, a required field
    /// (`MemTotal`, `MemAvailable`, `SwapTotal`, `SwapFree`) is absent, or a
    /// value is not a number of kibibytes.
    pub fn host_memory(&self) -> Result<HostMemory, Error> {
        let path = self.proc_root.join(MEMINFO_FILE);
        let text = read_bounded(&path)?;
        parse_meminfo(&path, &text)
    }

    /// Reads memory pressure stall information; `None` when the host has none
    /// (an old kernel, or one booted with `psi=0`).
    ///
    /// # Errors
    ///
    /// Returns an error when the file exists but is unreadable or malformed.
    pub fn pressure(&self) -> Result<Option<Pressure>, Error> {
        let path = self.proc_root.join(PRESSURE_FILE);
        match read_bounded(&path) {
            Ok(text) => parse_pressure(&path, &text).map(Some),
            Err(Error::Io { source, .. })
                if matches!(
                    source.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::Unsupported
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Reads the memory a cgroup holds; `None` when the group is gone.
    ///
    /// The group is a validated absolute path with no `.` or `..` segment, so
    /// the read cannot leave the cgroup root.
    ///
    /// # Errors
    ///
    /// Returns an error when `memory.current` exists but is unreadable or
    /// malformed.
    pub fn cgroup_usage(&self, group: &ControlGroupPath) -> Result<Option<CgroupUsage>, Error> {
        let directory = self
            .cgroup_root
            .join(group.as_str().trim_start_matches('/'));
        let current_path = directory.join(CGROUP_CURRENT_FILE);
        let current = match read_bounded(&current_path) {
            Ok(text) => parse_single_number(&current_path, "memory.current", &text)?,
            Err(Error::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                return Ok(None)
            }
            Err(error) => return Err(error),
        };
        let swap_path = directory.join(CGROUP_SWAP_CURRENT_FILE);
        let swap = match read_bounded(&swap_path) {
            Ok(text) => parse_single_number(&swap_path, "memory.swap.current", &text)?,
            Err(Error::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => 0,
            Err(error) => return Err(error),
        };
        Ok(Some(CgroupUsage {
            current_bytes: current,
            swap_current_bytes: swap,
        }))
    }

    /// Names the controllers delegated to the user manager of `uid`
    /// (`user@<uid>.service`), the group every worker lives under.
    ///
    /// A memory bound on a worker or the sessions slice is enforced only when
    /// `memory` is among them.
    ///
    /// # Errors
    ///
    /// Returns an error when `cgroup.controllers` is unreadable.
    pub fn user_manager_controllers(&self, uid: u32) -> Result<Vec<String>, Error> {
        let path = self
            .cgroup_root
            .join("user.slice")
            .join(format!("user-{uid}.slice"))
            .join(format!("user@{uid}.service"))
            .join(CGROUP_CONTROLLERS_FILE);
        let text = read_bounded(&path)?;
        Ok(text.split_whitespace().map(str::to_owned).collect())
    }
}

/// Reads at most [`MAX_READ_BYTES`] of `path` as UTF-8.
fn read_bounded(path: &Path) -> Result<String, Error> {
    let io_error = |source| Error::Io {
        path: path.to_path_buf(),
        source,
    };
    let mut text = String::new();
    File::open(path)
        .map_err(io_error)?
        .take(MAX_READ_BYTES)
        .read_to_string(&mut text)
        .map_err(io_error)?;
    Ok(text)
}

fn parse_single_number(path: &Path, field: &'static str, text: &str) -> Result<u64, Error> {
    text.trim().parse().map_err(|_error| Error::Malformed {
        path: path.to_path_buf(),
        field,
    })
}

/// Returns the value of `field` in kibibytes as bytes; `None` when absent.
fn meminfo_field(path: &Path, text: &str, field: &'static str) -> Result<Option<u64>, Error> {
    let malformed = || Error::Malformed {
        path: path.to_path_buf(),
        field,
    };
    for line in text.lines() {
        let Some((name, rest)) = line.split_once(':') else {
            continue;
        };
        if name != field {
            continue;
        }
        let mut words = rest.split_whitespace();
        let count: u64 = words
            .next()
            .and_then(|word| word.parse().ok())
            .ok_or_else(malformed)?;
        return match words.next() {
            Some("kB") => count
                .checked_mul(BYTES_PER_KIB)
                .map(Some)
                .ok_or_else(malformed),
            _ => Err(malformed()),
        };
    }
    Ok(None)
}

fn parse_meminfo(path: &Path, text: &str) -> Result<HostMemory, Error> {
    let required = |field: &'static str| {
        meminfo_field(path, text, field)?.ok_or_else(|| Error::MissingField {
            path: path.to_path_buf(),
            field,
        })
    };
    Ok(HostMemory {
        total_bytes: required("MemTotal")?,
        available_bytes: required("MemAvailable")?,
        swap_total_bytes: required("SwapTotal")?,
        swap_free_bytes: required("SwapFree")?,
        shmem_bytes: meminfo_field(path, text, "Shmem")?,
    })
}

fn parse_pressure(path: &Path, text: &str) -> Result<Pressure, Error> {
    let line_averages = |kind: &str| -> Option<(f64, f64)> {
        let line = text.lines().find(|line| line.starts_with(kind))?;
        let mut avg10 = None;
        let mut avg60 = None;
        for word in line.split_whitespace().skip(1) {
            let (name, value) = word.split_once('=')?;
            let parsed = || {
                value
                    .parse::<f64>()
                    .ok()
                    .filter(|number| number.is_finite() && (0.0..=100.0).contains(number))
            };
            match name {
                "avg10" => avg10 = Some(parsed()?),
                "avg60" => avg60 = Some(parsed()?),
                _ => {}
            }
        }
        Some((avg10?, avg60?))
    };
    let malformed = |field| Error::Malformed {
        path: path.to_path_buf(),
        field,
    };
    let (some_avg10, some_avg60) = line_averages("some ").ok_or_else(|| malformed("some"))?;
    let (full_avg10, full_avg60) = line_averages("full ").ok_or_else(|| malformed("full"))?;
    Ok(Pressure {
        some_avg10,
        some_avg60,
        full_avg10,
        full_avg60,
    })
}
