//! The probe of the tool folders: which programs of a tool disk do not start.

// Rust guideline compliant 2026-12-29

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{symlink, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use pohunek_sandbox::firecracker::Images;
use pohunek_sandbox::host_command::{Action, Reply, Request};
use pohunek_sandbox::probe::{
    probe_folders, probe_folders_within, probe_program, ToolProbeDisk, ToolProbeFailure,
};
use pohunek_sandbox::tools::{ToolDisk, ToolFolders};
use pohunek_sandbox::{Artifact, Digest};

/// The name of the tool disk the programs are on.
const TOOL: &str = "rust-0123abcd.ext4";

/// Writes a program with the given mode without keeping a write descriptor
/// open in this process.
fn program(path: &Path, content: &str, mode: u32) {
    if mode == 0o755 {
        pohunek_test_support::fs::write_executable(path, content).expect("the program is written");
    } else {
        pohunek_test_support::fs::write_file(path, content).expect("the program is written");
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
            .expect("the mode of the program");
    }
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
         cannot open shared object file: No such file or directory' >&2\nexit 127\n",
        0o755,
    );
    // A program built against another C library.
    program(
        &bins.join("wrong-c-library"),
        "#!/bin/sh\ncat <<'EOF' >&2\ntool: /lib/x86_64-linux-gnu/libc.so.6: version `GLIBC_2.34' not \
         found (required by ./tool)\nEOF\nexit 127\n",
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
    probe_folders(disks).expect("the probe completes within its deadline")
}

/// A tool disk whose one folder of programs is `bins`.
fn disk_of(root: &Path, bins: &Path) -> ToolProbeDisk {
    ToolProbeDisk {
        tool: TOOL.to_owned(),
        folders: ToolFolders {
            folders: vec![root.display().to_string()],
            bins: vec![bins.display().to_string()],
        },
    }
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

/// A link is what a tool folder holds as often as a file: the program behind
/// it is the program.
#[test]
fn a_program_behind_a_link_is_probed() {
    let directory = pohunek_test_support::tempdir().expect("a temporary directory");
    let bins = directory.path().join("bin");
    let real = directory.path().join("real");
    fs::create_dir_all(&bins).expect("the folder of programs");
    fs::create_dir_all(&real).expect("the folder the link leads to");
    program(
        &real.join("no-interpreter"),
        "#!/nonexistent/interpreter\nexit 0\n",
        0o755,
    );
    symlink(real.join("no-interpreter"), bins.join("linked")).expect("the link to the program");

    let failed = probe(&[disk_of(directory.path(), &bins)]);
    let linked = find(&failed, "linked");
    assert!(
        linked.reason.contains("interpreter"),
        "the program behind the link did not start: {linked:?}"
    );
}

/// A link that leads nowhere is a program the owner cannot run, so the probe
/// names it instead of passing it over.
#[test]
fn a_link_that_leads_nowhere_is_named_missing() {
    let directory = pohunek_test_support::tempdir().expect("a temporary directory");
    let bins = directory.path().join("bin");
    fs::create_dir_all(&bins).expect("the folder of programs");
    symlink(directory.path().join("absent"), bins.join("dangling")).expect("the dangling link");

    let failed = probe(&[disk_of(directory.path(), &bins)]);
    let dangling = find(&failed, "dangling");
    assert!(
        dangling.reason.contains("missing"),
        "a link that leads nowhere is missing: {dangling:?}"
    );
    assert_eq!(dangling.library, None);
}

/// A program may leave a child behind that holds its error output open. The
/// probe kills what the program started, so the answer comes in time.
#[test]
fn a_program_that_leaves_a_child_holding_its_output_does_not_hold_the_probe() {
    let directory = pohunek_test_support::tempdir().expect("a temporary directory");
    let bins = directory.path().join("bin");
    fs::create_dir_all(&bins).expect("the folder of programs");
    // The child outlives the probe by far, so waiting for the output to end
    // would wait for it.
    program(
        &bins.join("holds-output"),
        "#!/bin/sh\nsleep 120 &\nexit 0\n",
        0o755,
    );
    let path = bins.join("holds-output");

    let (sender, receiver) = mpsc::channel();
    let probing = thread::spawn(move || {
        let _sent = sender.send(probe_program(TOOL, &path, Duration::from_secs(5)));
    });
    let outcome = receiver
        .recv_timeout(Duration::from_secs(60))
        .expect("the probe ends while a child of the program still holds its output");
    probing.join().expect("the probe thread ends");
    // The program itself answered and ended, so it started.
    assert_eq!(outcome, None);
}

/// Program stderr text must not trigger false loader failures when the program
/// exited 0, was killed by a signal, or printed generic OS error prose.
#[test]
fn stderr_text_is_not_a_loader_failure_when_program_starts() {
    let directory = pohunek_test_support::tempdir().expect("a temporary directory");
    let bins = directory.path().join("bin");
    fs::create_dir_all(&bins).expect("the folder of programs");
    let cases = [
        (
            "exit-zero-loader-text",
            "#!/bin/sh\necho 'tool: error while loading shared libraries: libmissing.so.1: \
             cannot open shared object file: No such file or directory' >&2\nexit 0\n",
        ),
        (
            "signaled-loader-text",
            "#!/bin/sh\necho 'tool: error while loading shared libraries: libmissing.so.1: \
             cannot open shared object file: No such file or directory' >&2\nkill -9 $$\n",
        ),
        (
            "permission-denied-text",
            "#!/bin/sh\necho 'tool: /etc/secret: Permission denied' >&2\nexit 1\n",
        ),
        (
            "exec-format-error-text",
            "#!/bin/sh\necho 'tool: helper: exec format error' >&2\nexit 1\n",
        ),
        (
            "elf-interpreter-text",
            "#!/bin/sh\necho 'tool: note about ELF interpreter paths' >&2\nexit 1\n",
        ),
        (
            "glibc-prose-not-found",
            "#!/bin/sh\necho 'tool: GLIBC_2.34 docs not found' >&2\nexit 1\n",
        ),
        (
            "shared-object-prose-without-library",
            "#!/bin/sh\necho 'tool: hint: cannot open shared object file' >&2\nexit 1\n",
        ),
    ];
    for (name, script) in cases {
        let path = bins.join(name);
        program(&path, script, 0o755);
        assert_eq!(
            probe_program(TOOL, &path, Duration::from_secs(5)),
            None,
            "{name} started and must not be reported as a loader failure"
        );
    }
}

/// Stopping at the overall probe deadline must return an error so callers
/// never cache unprobed binaries as clean.
#[test]
fn probe_past_deadline_reports_incomplete() {
    let directory = pohunek_test_support::tempdir().expect("a temporary directory");
    let bins = directory.path().join("bin");
    fs::create_dir_all(&bins).expect("the folder of programs");
    let disk = disk_of(directory.path(), &bins);

    // Zero programs still complete cleanly even with no time left.
    assert_eq!(
        probe_folders_within(std::slice::from_ref(&disk), Duration::ZERO),
        Ok(Vec::new())
    );

    // A slow program followed by an unprobed program exceeds the deadline.
    program(&bins.join("a-slow"), "#!/bin/sh\nsleep 30\n", 0o755);
    program(
        &bins.join("b-unprobed"),
        "#!/nonexistent/interpreter\nexit 0\n",
        0o755,
    );
    let incomplete = probe_folders_within(&[disk], Duration::from_millis(100))
        .expect_err("an expired probe deadline must not read as clean");
    assert_eq!(incomplete.tool, TOOL);
    assert!(
        incomplete.program.ends_with("a-slow") || incomplete.program.ends_with("b-unprobed"),
        "{incomplete:?}"
    );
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
