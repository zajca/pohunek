//! The probe of the tool folders: which programs of a tool disk do not start.

// Rust guideline compliant 2026-12-25

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use pohunek_sandbox::firecracker::Images;
use pohunek_sandbox::host_command::{Action, Reply, Request};
use pohunek_sandbox::probe::{probe_folders, ToolProbeDisk, ToolProbeFailure};
use pohunek_sandbox::tools::{ToolDisk, ToolFolders};
use pohunek_sandbox::{Artifact, Digest};

/// The name of the tool disk the programs are on.
const TOOL: &str = "rust-0123abcd.ext4";

/// Writes a program with the given mode.
fn program(path: &Path, content: &str, mode: u32) {
    fs::write(path, content).expect("the program is written");
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("the mode of the program");
}

/// A folder of programs, with a program of every kind of failure and a
/// program that starts but answers with a nonzero status.
fn folders(root: &Path) -> ToolProbeDisk {
    let bins = root.join("bin");
    fs::create_dir_all(&bins).expect("the folder of programs");
    // A program that starts and refuses its version: it started.
    program(&bins.join("refuses"), "#!/bin/sh\nexit 1\n", 0o755);
    // A program that is not executable.
    program(&bins.join("not-executable"), "#!/bin/sh\nexit 0\n", 0o644);
    // A program whose interpreter is missing.
    program(
        &bins.join("no-interpreter"),
        "#!/nonexistent/interpreter\nexit 0\n",
        0o755,
    );
    // A program whose shared library is missing.
    program(
        &bins.join("no-library"),
        "#!/bin/sh\necho 'tool: error while loading shared libraries: libmissing.so.1: \
         cannot open shared object file: No such file or directory' >&2\nexit 1\n",
        0o755,
    );
    // A program built against another C library.
    program(
        &bins.join("wrong-c-library"),
        "#!/bin/sh\necho 'tool: /lib/x86_64-linux-gnu/libc.so.6: version `GLIBC_2.34' not \
         found (required by ./tool)' >&2\nexit 1\n",
        0o755,
    );
    ToolProbeDisk {
        tool: TOOL.to_owned(),
        folders: ToolFolders {
            folders: vec![root.display().to_string()],
            bins: vec![bins.display().to_string()],
        },
    }
}

/// The failures the probe names for `disks`.
fn probe(disks: &[ToolProbeDisk]) -> Vec<ToolProbeFailure> {
    probe_folders(disks)
}

/// The failure the probe names for `name`.
fn find<'a>(failed: &'a [ToolProbeFailure], name: &str) -> &'a ToolProbeFailure {
    failed
        .iter()
        .find(|failure| failure.program.ends_with(name))
        .unwrap_or_else(|| panic!("{name} is not named among {failed:?}"))
}

#[test]
fn only_the_programs_the_loader_refuses_are_failures() {
    let directory = pohunek_test_support::tempdir().expect("a temporary directory");
    let disk = folders(directory.path());
    let failed = probe(std::slice::from_ref(&disk));

    // A program that starts and exits with a nonzero status started: only a
    // program the loader refuses is a failure.
    assert!(
        failed
            .iter()
            .all(|failure| !failure.program.ends_with("refuses")),
        "{failed:?}"
    );

    let not_executable = find(&failed, "not-executable");
    assert_eq!(not_executable.tool, TOOL);
    assert!(
        not_executable.reason.contains("not executable"),
        "{not_executable:?}"
    );
    assert_eq!(not_executable.library, None);

    let no_interpreter = find(&failed, "no-interpreter");
    assert!(
        no_interpreter.reason.contains("interpreter"),
        "{no_interpreter:?}"
    );

    let no_library = find(&failed, "no-library");
    assert_eq!(no_library.library.as_deref(), Some("libmissing.so.1"));
    assert!(
        no_library.reason.contains("libmissing.so.1"),
        "{no_library:?}"
    );

    let wrong_c_library = find(&failed, "wrong-c-library");
    assert_eq!(wrong_c_library.library.as_deref(), Some("GLIBC_2.34"));
    assert!(
        wrong_c_library.reason.contains("GLIBC_2.34"),
        "{wrong_c_library:?}"
    );

    // Every program that did not start is named, and no other.
    assert_eq!(failed.len(), 4, "{failed:?}");
}

/// An artifact that is named, without being there.
fn artifact(path: &str) -> Artifact {
    Artifact {
        path: PathBuf::from(path),
        sha256: Digest::new("0".repeat(64)).expect("a digest"),
    }
}

#[test]
fn the_host_command_answers_the_probe_with_the_failures() {
    let request = Request {
        state_directory: PathBuf::from("/nonexistent/sandbox"),
        images: Images {
            monitor: artifact("/nonexistent/firecracker"),
            template_helper: artifact("/nonexistent/cpu-template-helper"),
            kernel: artifact("/nonexistent/vmlinux"),
            initrd: artifact("/nonexistent/initrd"),
            root_disk: artifact("/nonexistent/root.ext4"),
        },
        action: Action::ProbeTools {
            disks: Vec::<ToolDisk>::new(),
        },
    };
    let mut input = Vec::new();
    serde_json::to_writer(&mut input, &request).expect("the request is written");

    let mut child = Command::new(pohunek_test_support::bin_exe("pohunek-sandbox"))
        .arg("host")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("the host command starts");
    child
        .stdin
        .take()
        .expect("the standard input of the host command")
        .write_all(&input)
        .expect("the request is written");
    let output = child.wait_with_output().expect("the host command ends");
    assert!(
        output.status.success(),
        "the host command fails: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let line = output
        .stdout
        .strip_suffix(b"\n")
        .expect("the reply is one line");
    let reply: Reply = serde_json::from_slice(line).expect("the reply of the host command");
    let Reply::ToolsProbed { failed } = reply else {
        panic!("the reply names the failures");
    };
    // No tool disk, nothing to probe, and no machine for it.
    assert!(failed.is_empty(), "{failed:?}");
}
