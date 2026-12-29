//! The cache of what probing the tool disks found.
//!
//! A probe boots a machine over the root image and the tool disks and starts
//! every program of the tool folders once. The result is kept in
//! `tools/probe.json`, keyed by the image digest and each disk's digest, so
//! that `setup` skips the machine while nothing changed and `status` names the
//! programs that do not start without booting or writing anything.

// Rust guideline compliant 2026-12-25

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::time::SystemTime;

use pohunek_sandbox::firecracker::Images;
use pohunek_sandbox::host_command::{Action, Reply};
use pohunek_sandbox::probe::ToolProbeFailure;
use pohunek_sandbox::tools::ToolDisk;
use serde::{Deserialize, Serialize};

use super::tools::{NOTES, TOOLS};
use super::{write_checked, SandboxHost, DATA_MODE};

/// The cache file, in the tool directory.
pub(super) const PROBE: &str = "probe.json";
/// The shape of the cache this daemon reads and writes.
const FORMAT: u32 = 1;

/// What the last probe found, for the disks it probed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cache {
    format: u32,
    image_digest: String,
    disks: Vec<ProbedDisk>,
}

/// What the probe found on one tool disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProbedDisk {
    /// The name of the tool, as its disk file names it.
    tool: String,
    /// The digest of the disk, as its file name carries it.
    digest: String,
    failed: Vec<ToolProbeFailure>,
}

/// A tool disk, as its file name names it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DiskName {
    tool: String,
    digest: String,
    /// The file name of the disk, as the guest names it in a failure.
    name: String,
}

impl DiskName {
    fn of(path: &Path) -> Option<Self> {
        let name = path.file_name()?.to_str()?.to_owned();
        let stem = name.strip_suffix(".ext4")?;
        let (tool, digest) = stem.rsplit_once('-')?;
        let (tool, digest) = (tool.to_owned(), digest.to_owned());
        (!tool.is_empty() && !digest.is_empty()).then_some(Self { tool, digest, name })
    }
}

impl SandboxHost {
    /// Probes `disks` for the root image of `images`, unless the cache already
    /// holds them, and writes what it found to `tools/probe.json`. A failed
    /// probe is logged and leaves `setup` untouched.
    pub(super) async fn probe_tools(&self, images: &Images, disks: &[ToolDisk]) {
        let directory = self.config.directory.join(TOOLS);
        let image_digest = images.root_disk.sha256.as_str().to_owned();
        let named: Vec<DiskName> = disks
            .iter()
            .filter_map(|disk| DiskName::of(&disk.path))
            .collect();
        let existing = read_cache(&directory);
        if covered(existing.as_ref(), &image_digest, &named) {
            return;
        }
        let failed = if disks.is_empty() {
            Vec::new()
        } else {
            match self
                .ask(
                    images,
                    Action::ProbeTools {
                        disks: disks.to_vec(),
                    },
                    None,
                )
                .await
            {
                Ok(Reply::ToolsProbed { failed }) => failed,
                Ok(reply) => {
                    tracing::warn!(reply = %format!("{reply:?}"), "the tool probe did not run");
                    return;
                }
                Err(error) => {
                    tracing::warn!(error = %error.msg, "the tool probe did not run");
                    return;
                }
            }
        };
        let disks = named
            .iter()
            .map(|disk| ProbedDisk {
                tool: disk.tool.clone(),
                digest: disk.digest.clone(),
                failed: failed
                    .iter()
                    .filter(|failure| matches_disk(failure, disk))
                    .cloned()
                    .collect(),
            })
            .collect();
        let cache = Cache {
            format: FORMAT,
            image_digest,
            disks,
        };
        if let Err(error) = write_cache(&directory, &cache) {
            tracing::warn!(error = %error, "the tool probe result is not kept");
        }
    }

    /// What of the owner's tools the last build left out and what probing
    /// found, as `status` and `setup` report it. Reads files only.
    pub(super) fn left_out_tools(&self, images: &Images) -> Vec<String> {
        let directory = self.config.directory.join(TOOLS);
        let mut notes = notes(&directory);
        notes.extend(probe_notes(&directory, images));
        notes
    }
}

/// What the probe cache says of the tool disks that are there now.
fn probe_notes(directory: &Path, images: &Images) -> Vec<String> {
    let cache = read_cache(directory);
    let image_digest = images.root_disk.sha256.as_str();
    let current = cache
        .as_ref()
        .filter(|cache| cache.image_digest == image_digest);
    let mut notes = Vec::new();
    for disk in current_disks(directory) {
        if is_pinned_disk(&disk) {
            continue;
        }
        let entry = current.and_then(|cache| {
            cache
                .disks
                .iter()
                .find(|probed| probed.tool == disk.tool && probed.digest == disk.digest)
        });
        let Some(entry) = entry else {
            notes.push(format!(
                "{} is not checked since it changed; run `pohunek sandbox setup`",
                disk.tool
            ));
            continue;
        };
        for failure in &entry.failed {
            notes.push(failure_note(&disk.tool, failure));
        }
    }
    notes
}

/// Whether `disk` is a project-pinned toolchain disk that `setup` never builds
/// or probes.
fn is_pinned_disk(disk: &DiskName) -> bool {
    disk.tool.ends_with("-pinned")
}

/// Whether `failure` is about the programs of `disk`.
fn matches_disk(failure: &ToolProbeFailure, disk: &DiskName) -> bool {
    failure.tool == disk.name || failure.tool == disk.tool
}

/// The sentence about a program of `tool` that did not start.
fn failure_note(tool: &str, failure: &ToolProbeFailure) -> String {
    let missing = failure
        .library
        .as_deref()
        .filter(|library| !failure.reason.contains(library));
    match missing {
        Some(library) => format!(
            "{tool}: {} did not start in the sandbox ({}; missing {library})",
            failure.program, failure.reason
        ),
        None => format!(
            "{tool}: {} did not start in the sandbox ({})",
            failure.program, failure.reason
        ),
    }
}

/// Whether `cache` already holds what a probe of `current` for `image_digest`
/// would find.
fn covered(cache: Option<&Cache>, image_digest: &str, current: &[DiskName]) -> bool {
    let Some(cache) = cache else {
        return false;
    };
    if cache.image_digest != image_digest {
        return false;
    }
    let known: HashSet<(&str, &str)> = cache
        .disks
        .iter()
        .map(|disk| (disk.tool.as_str(), disk.digest.as_str()))
        .collect();
    current
        .iter()
        .all(|disk| known.contains(&(disk.tool.as_str(), disk.digest.as_str())))
}

/// The cache file of `directory`, when it holds one of this format.
fn read_cache(directory: &Path) -> Option<Cache> {
    let bytes = fs::read(directory.join(PROBE)).ok()?;
    let cache: Cache = serde_json::from_slice(&bytes).ok()?;
    (cache.format == FORMAT).then_some(cache)
}

/// Writes `cache` to `directory/probe.json` in one step, owner-only.
fn write_cache(directory: &Path, cache: &Cache) -> Result<(), String> {
    let bytes = serde_json::to_vec(cache).map_err(|error| error.to_string())?;
    write_checked(&directory.join(PROBE), DATA_MODE, |output| {
        output.write_all(&bytes)
    })
    .map_err(|error| error.to_string())
}

/// What the last build of the tool disks left out.
fn notes(directory: &Path) -> Vec<String> {
    fs::read(directory.join(NOTES))
        .ok()
        .and_then(|notes| serde_json::from_slice(&notes).ok())
        .unwrap_or_default()
}

/// The tool disk of each tool that is in `directory` now: the newest one, as
/// the pruning of unused disks takes it.
fn current_disks(directory: &Path) -> Vec<DiskName> {
    let mut newest: HashMap<String, (SystemTime, DiskName)> = HashMap::new();
    for entry in fs::read_dir(directory).into_iter().flatten().flatten() {
        let path = entry.path();
        let Some(disk) = DiskName::of(&path) else {
            continue;
        };
        let Ok(written) = entry.metadata().and_then(|metadata| metadata.modified()) else {
            continue;
        };
        let newer = newest.get(&disk.tool).is_none_or(|(at, _)| written > *at);
        if newer {
            newest.insert(disk.tool.clone(), (written, disk));
        }
    }
    let mut disks: Vec<DiskName> = newest.into_values().map(|(_, disk)| disk).collect();
    disks.sort_by(|left, right| left.tool.cmp(&right.tool));
    disks
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod tests {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    use std::path::PathBuf;
    use std::time::Duration;

    use pohunek_sandbox::egress::Policy;
    use protocol::{SandboxDownload, SandboxFile, SandboxPacking, SandboxSetupState};
    use sha2::{Digest as _, Sha256};

    use super::*;
    use crate::sandbox_host::{
        MachineSize, SandboxHostConfig, DEFAULT_CREATE_BUDGET, DEFAULT_PART_DEADLINE,
        TOOL_SPARE_BYTES,
    };

    /// The reply of the fake provider for a probe with no failures.
    const NO_FAILURES: &str = r#"{"result":"tools_probed","failed":[]}"#;
    /// A program that did not start because a shared library is missing.
    const MISSING_LIBRARY: &str = r#"{"result":"tools_probed","failed":[{"tool":"__DISK__","program":"/home/.cargo/bin/broken-tool","reason":"the shared library libfoo.so.1 is missing","library":"libfoo.so.1"}]}"#;

    fn write(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().expect("a folder")).expect("create a folder");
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

    /// The fake provider: answers every request the setup makes and records
    /// the action it was asked for.
    fn supervisor_script(log: &Path, reply: &Path) -> String {
        format!(
            "#!/bin/sh\n\
             request=$(cat)\n\
             case \"$request\" in\n\
               *'\"action\":{{\"name\":\"preflight\"'*) action=preflight ;;\n\
               *'\"action\":{{\"name\":\"setup\"'*) action=setup ;;\n\
               *'\"action\":{{\"name\":\"probe\"'*) action=probe ;;\n\
               *'\"action\":{{\"name\":\"seed\"'*) action=seed ;;\n\
               *'\"action\":{{\"name\":\"probe_tools\"'*) action=probe_tools ;;\n\
               *) action=other ;;\n\
             esac\n\
             printf '%s\\n' \"$action\" >> '{log}'\n\
             case \"$action\" in\n\
               preflight|setup) printf '{{\"result\":\"done\"}}' ;;\n\
               probe) printf '{{\"result\":\"ready\",\"version\":\"1.2.3\"}}' ;;\n\
               seed)\n\
                 disk=$(printf '%s' \"$request\" | sed -n 's/.*\"disk\":\"\\([^\"]*\\)\".*/\\1/p')\n\
                 [ -n \"$disk\" ] && printf 'disk' > \"$disk\"\n\
                 printf '{{\"result\":\"done\"}}' ;;\n\
               probe_tools)\n\
                 first=$(printf '%s' \"$request\" | sed -n 's/.*\"disks\":\\[{{\"path\":\"\\([^\"]*\\)\".*/\\1/p')\n\
                 name=${{first##*/}}\n\
                 sed \"s|__DISK__|$name|g\" '{reply}' ;;\n\
               *) printf '{{\"result\":\"failed\",\"message\":\"unexpected request\"}}' ;;\n\
             esac\n",
            log = log.display(),
            reply = reply.display(),
        )
    }

    /// A host whose installed files are synthetic, with one tool program in
    /// the home and a provider that answers `probe_reply`.
    fn fixture(probe_reply: &str) -> (tempfile::TempDir, SandboxHost, PathBuf) {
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
        let log = root.join("actions.log");
        let reply = root.join("probe-reply.json");
        fs::write(&reply, probe_reply).expect("write the probe reply");
        let supervisor = root.join("supervisor");
        pohunek_test_support::fs::write_executable(&supervisor, supervisor_script(&log, &reply))
            .expect("write the supervisor");
        let home = root.join("home");
        write(&home.join(".cargo/bin/broken-tool"), "#!/bin/sh\nexit 0\n");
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
            home,
            read: Vec::new(),
            create_budget: DEFAULT_CREATE_BUDGET,
            part_deadline: DEFAULT_PART_DEADLINE,
            tool_spare_bytes: TOOL_SPARE_BYTES,
            host_root: root.clone(),
            network: Policy::default(),
            config_error: None,
        });
        host.downloads = downloads;
        (directory, host, root)
    }

    fn actions(root: &Path) -> Vec<String> {
        fs::read_to_string(root.join("actions.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// Every path below `root` with its bytes and modification time.
    fn snapshot(root: &Path) -> Vec<(PathBuf, Vec<u8>, i64, i64)> {
        let mut seen = Vec::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(folder) = pending.pop() {
            let Ok(entries) = fs::read_dir(&folder) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let metadata = fs::symlink_metadata(&path).expect("metadata");
                if metadata.is_dir() {
                    pending.push(path);
                } else {
                    seen.push((
                        path.strip_prefix(root).unwrap_or(&path).to_path_buf(),
                        fs::read(&path).unwrap_or_default(),
                        metadata.mtime(),
                        metadata.mtime_nsec(),
                    ));
                }
            }
        }
        seen.sort();
        seen
    }

    fn probe_tools_calls(root: &Path) -> usize {
        actions(root)
            .iter()
            .filter(|action| action.as_str() == "probe_tools")
            .count()
    }

    /// T9: the setup probes the tool disks, keeps what it found, and both the
    /// setup and a later status name the tool, the program and the library.
    #[tokio::test]
    async fn t9_setup_and_status_name_a_program_that_did_not_start() {
        let (_directory, host, root) = fixture(MISSING_LIBRARY);
        let ready = host.setup(None).await.expect("setup");
        assert_eq!(ready.state, SandboxSetupState::Ready, "{ready:?}");
        assert_eq!(probe_tools_calls(&root), 1, "{:?}", actions(&root));
        assert!(
            ready.tools_left_out.iter().any(|note| note.contains("rust")
                && note.contains("/home/.cargo/bin/broken-tool")
                && note.contains("libfoo.so.1")),
            "{:?}",
            ready.tools_left_out
        );

        let path = root.join("sandbox/tools/probe.json");
        let bytes = fs::read(&path).expect("probe.json is written");
        let cache: serde_json::Value = serde_json::from_slice(&bytes).expect("probe.json is JSON");
        assert_eq!(cache["format"], 1, "{cache}");
        assert_eq!(
            cache["image_digest"].as_str(),
            ready.image.as_deref(),
            "{cache}"
        );
        let disk = &cache["disks"][0];
        assert_eq!(disk["tool"], "rust", "{cache}");
        assert_eq!(
            disk["failed"][0]["library"].as_str(),
            Some("libfoo.so.1"),
            "{cache}"
        );
        assert_eq!(
            disk["failed"][0]["program"].as_str(),
            Some("/home/.cargo/bin/broken-tool"),
            "{cache}"
        );
        let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode, DATA_MODE, "{mode:o}");

        let status = host.status().await.expect("status");
        assert_eq!(status.state, SandboxSetupState::Ready, "{status:?}");
        assert!(
            status
                .tools_left_out
                .iter()
                .any(|note| note.contains("rust")
                    && note.contains("/home/.cargo/bin/broken-tool")
                    && note.contains("libfoo.so.1")),
            "{:?}",
            status.tools_left_out
        );
    }

    /// T10: a program that ran and refused its version is no failure and is
    /// named by neither the setup nor the status.
    #[tokio::test]
    async fn t10_a_program_that_exited_non_zero_is_not_named() {
        let (_directory, host, root) = fixture(NO_FAILURES);
        let ready = host.setup(None).await.expect("setup");
        assert_eq!(ready.state, SandboxSetupState::Ready, "{ready:?}");
        assert_eq!(probe_tools_calls(&root), 1, "{:?}", actions(&root));
        assert!(
            ready
                .tools_left_out
                .iter()
                .all(|note| !note.contains("did not start") && !note.contains("not checked")),
            "{:?}",
            ready.tools_left_out
        );
        let cache: serde_json::Value = serde_json::from_slice(
            &fs::read(root.join("sandbox/tools/probe.json")).expect("probe.json"),
        )
        .expect("JSON");
        assert_eq!(
            cache["disks"][0]["failed"],
            serde_json::json!([]),
            "{cache}"
        );

        let status = host.status().await.expect("status");
        assert!(
            status
                .tools_left_out
                .iter()
                .all(|note| !note.contains("did not start") && !note.contains("not checked")),
            "{:?}",
            status.tools_left_out
        );
    }

    /// T11: status boots no probe and writes nothing.
    #[tokio::test]
    async fn t11_status_boots_nothing_and_writes_nothing() {
        let (_directory, host, root) = fixture(NO_FAILURES);
        let ready = host.setup(None).await.expect("setup");
        assert_eq!(ready.state, SandboxSetupState::Ready, "{ready:?}");
        let before_snapshot = snapshot(&root.join("sandbox"));

        let status = host.status().await.expect("status");
        assert_eq!(status.state, SandboxSetupState::Ready, "{status:?}");
        assert_eq!(probe_tools_calls(&root), 1, "{:?}", actions(&root));
        assert_eq!(before_snapshot, snapshot(&root.join("sandbox")));
    }

    /// A tool disk added or replaced after the setup is named as not checked,
    /// without booting or writing anything.
    #[tokio::test]
    async fn a_changed_tool_disk_is_named_not_checked() {
        let (_directory, host, root) = fixture(NO_FAILURES);
        let ready = host.setup(None).await.expect("setup");
        assert_eq!(ready.state, SandboxSetupState::Ready, "{ready:?}");
        let tools = root.join("sandbox/tools");
        let rust = fs::read_dir(&tools)
            .expect("the tool directory")
            .filter_map(std::result::Result::ok)
            .map(|entry| entry.path())
            .find(|path| DiskName::of(path).is_some_and(|disk| disk.tool == "rust"))
            .expect("the rust disk");
        let calls = probe_tools_calls(&root);

        // A disk built later, as a session create would build it.
        fs::write(tools.join("node-0123456789abcdef.ext4"), "node disk").expect("write a disk");
        let before = snapshot(&root.join("sandbox"));
        let status = host.status().await.expect("status");
        assert_eq!(probe_tools_calls(&root), calls, "{:?}", actions(&root));
        assert_eq!(before, snapshot(&root.join("sandbox")));
        assert!(
            status
                .tools_left_out
                .iter()
                .any(|note| note.contains("node")
                    && note.contains("not checked since it changed; run `pohunek sandbox setup`")),
            "{:?}",
            status.tools_left_out
        );

        // A disk replaced by another build of the same tool.
        let replaced = tools.join("rust-fedcba9876543210.ext4");
        fs::rename(&rust, &replaced).expect("replace the rust disk");
        let before = snapshot(&root.join("sandbox"));
        let status = host.status().await.expect("status");
        assert_eq!(probe_tools_calls(&root), calls, "{:?}", actions(&root));
        assert_eq!(before, snapshot(&root.join("sandbox")));
        assert!(
            status
                .tools_left_out
                .iter()
                .any(|note| note.contains("rust")
                    && note.contains("not checked since it changed; run `pohunek sandbox setup`")),
            "{:?}",
            status.tools_left_out
        );
    }

    /// A project-pinned toolchain disk (`rust-pinned-<digest>.ext4`) cannot be
    /// cleared by `pohunek sandbox setup`, so `status` must not ask for `setup`
    /// while still checking the default `rust` disk normally.
    #[tokio::test]
    async fn a_pinned_toolchain_disk_does_not_ask_for_setup() {
        let (_directory, host, root) = fixture(NO_FAILURES);
        let ready = host.setup(None).await.expect("setup");
        assert_eq!(ready.state, SandboxSetupState::Ready, "{ready:?}");
        let tools = root.join("sandbox/tools");
        let calls = probe_tools_calls(&root);

        // Newer pinned toolchain disk built by a session create.
        fs::write(
            tools.join("rust-pinned-0123456789abcdef.ext4"),
            "pinned rust disk",
        )
        .expect("write a pinned disk");
        let status = host.status().await.expect("status");
        assert_eq!(probe_tools_calls(&root), calls, "{:?}", actions(&root));
        assert!(
            status
                .tools_left_out
                .iter()
                .all(|note| !note.contains("not checked") && !note.contains("sandbox setup")),
            "{:?}",
            status.tools_left_out
        );
    }
}
