//! What a sandboxed session sees of the owner's tool folders and of
//! `[sandbox] read`, looked at from inside its machine.
//!
//! The scenarios need KVM and the `POHUNEK_SANDBOX_*` files of the machine
//! scenarios, and say when they were skipped. Every file they read is made up
//! by the scenario itself.

// Rust guideline compliant 2026-12-23

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::io::IoSliceMut;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use pohunek_daemon::sandbox_host::{SandboxHost, Work, TOOL_SPARE_BYTES};
use pohunek_sandbox::egress::{Policy, WEB_PORTS};
use pohunek_sandbox::Checkout;
use pohunek_test_support::host_lock::HostLock;
use pohunek_test_support::process_env::{in_own_process, ProcessEnv};
use protocol::{method, SandboxNetwork, SessionInfo, SessionNewResult, SessionWarningKind};
use rustix::net::{recvmsg, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags};
use serde_json::json;

use crate::package_methods::{call, connect_unix, refused, spawn_servers_configured};
use crate::sandbox_setup::{config, host_repository, machine_files, read_screen, set_up};

/// What a file holds that must not reach a guest.
const WITHHELD: &str = "withheld-marker";
/// What a file beside it holds, which must arrive.
const ARRIVES: &str = "arriving-marker";
/// Size of a sparse file that leaves its folder just within its limit.
const NEARLY_A_FOLDER: u64 = 3900 * 1024 * 1024;
/// Longest path the system opens, without its NUL.
const PATH_LIMIT: usize = 4095;
/// Longest `daemon.doctor` may take beside a folder that never answers: less
/// than its client waits.
const DOCTOR_ANSWERS: Duration = Duration::from_secs(20);
/// Host-wide lock serializing scenarios that calibrate `tool_spare_bytes`
/// against live `/dev/shm` free space so concurrent image copies cannot push
/// free space below the calibrated spare threshold.
const SHM_FREE_SPACE_LOCK: &str = "sandbox-shm-free-space";

/// Every place a credential can be, below the home. Written out here rather
/// than taken from the daemon, so that a place it stops leaving out is seen.
const CREDENTIAL_PLACES: &[&str] = &[
    ".cargo/credentials.toml",
    ".cargo/credentials",
    ".cargo/config.toml",
    ".cargo/config",
    ".nvm/versions/node/v1.0.0/etc/npmrc",
    ".nvm/versions/node/v1.0.0/.npmrc",
    ".nvm/versions/node/v0.9.0/etc/npmrc",
    ".nvm/versions/node/v0.9.0/.npmrc",
    ".bun/install/global/.npmrc",
    ".bun/install/global/bunfig.toml",
    ".bunfig.toml",
    ".local/share/uv/credentials/credentials.toml",
    ".local/share/uv/tools/ruff/uv-receipt.toml",
    ".config/mise/config.toml",
    ".local/share/mise/installs/node/22.0.0/etc/npmrc",
    ".local/share/mise/installs/node/22.0.0/.npmrc",
    ".local/share/mise/installs/pipx-black/1.0.0/black/uv-receipt.toml",
    ".local/share/mise/installs/pipx-black/1.0.0/venvs/black/pipx_metadata.json",
    ".local/share/uv/python/cpython-3/pip.conf",
    ".local/share/uv/tools/ruff/pip.conf",
    ".local/share/mise/installs/node/22.0.0/pip.conf",
    ".local/share/mise/installs/pipx-black/1.0.0/black/pip.conf",
    ".local/share/mise/installs/pipx-black/1.0.0/venvs/black/pip.conf",
    ".config/pip/pip.conf",
    ".pip/pip.conf",
    ".config/git/credentials",
];

/// Files of the same folders that are part of the tools.
const TOOL_FILES: &[&str] = &[
    ".cargo/bin/control",
    ".cargo/registry/control",
    ".nvm/versions/node/v1.0.0/etc/control",
    ".nvm/versions/node/v0.9.0/etc/control",
    ".bun/install/global/control",
    ".local/share/uv/tools/ruff/control",
    ".local/share/uv/python/cpython-3/control",
    ".config/pip/control",
    ".pip/control",
    ".config/git/control",
    ".local/share/mise/installs/node/22.0.0/etc/control",
    ".local/share/mise/installs/pipx-black/1.0.0/black/control",
    ".local/share/mise/installs/pipx-black/1.0.0/venvs/black/control",
];

fn write(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().expect("a file has a folder")).expect("create a folder");
    std::fs::write(path, content).expect("write a file");
}

/// Writes `content` to `path` as a program that may be run.
fn executable(path: &Path, content: &[u8]) {
    write(path, "");
    std::fs::write(path, content).expect("write a program");
    std::fs::set_permissions(
        path,
        <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o755),
    )
    .expect("make the program run");
}

/// A little-endian 64-bit `ELF` whose `PT_INTERP` names an interpreter that is
/// not on the machine: the kernel refuses it, as it refuses a program built
/// against a loader the image does not hold.
fn elf_with_a_missing_interpreter(interpreter: &str) -> Vec<u8> {
    // The file header, then one program header for the interpreter and one
    // that maps the whole file; the interpreter comes after both.
    const HEADER: u64 = 64;
    const ENTRY: u64 = 56;
    const INTERPRETER_AT: u64 = HEADER + 2 * ENTRY;
    let interpreter = interpreter.as_bytes();
    let interpreter_size = u64::try_from(interpreter.len()).expect("a short name") + 1;
    let whole = INTERPRETER_AT + interpreter_size;
    let mut image = Vec::new();
    image.extend_from_slice(b"\x7fELF");
    image.extend_from_slice(&[2, 1, 1, 0]);
    image.extend_from_slice(&[0; 8]);
    // The identity of the file: a program for x86_64 without a section table.
    image.extend_from_slice(&2_u16.to_le_bytes());
    image.extend_from_slice(&62_u16.to_le_bytes());
    image.extend_from_slice(&1_u32.to_le_bytes());
    image.extend_from_slice(&0_u64.to_le_bytes());
    image.extend_from_slice(&HEADER.to_le_bytes());
    image.extend_from_slice(&0_u64.to_le_bytes());
    image.extend_from_slice(&0_u32.to_le_bytes());
    image.extend_from_slice(&64_u16.to_le_bytes());
    image.extend_from_slice(&56_u16.to_le_bytes());
    image.extend_from_slice(&2_u16.to_le_bytes());
    for field in [0_u16, 0, 0] {
        image.extend_from_slice(&field.to_le_bytes());
    }
    // `PT_INTERP`: the loader the kernel has to start first.
    image.extend_from_slice(&3_u32.to_le_bytes());
    image.extend_from_slice(&0_u32.to_le_bytes());
    for field in [INTERPRETER_AT, 0, 0, interpreter_size, interpreter_size, 1] {
        image.extend_from_slice(&field.to_le_bytes());
    }
    // `PT_LOAD`: the file itself, readable and runnable.
    image.extend_from_slice(&1_u32.to_le_bytes());
    image.extend_from_slice(&5_u32.to_le_bytes());
    for field in [0_u64, 0x40_0000, 0x40_0000, whole, whole, 0x1000] {
        image.extend_from_slice(&field.to_le_bytes());
    }
    image.extend_from_slice(interpreter);
    image.push(0);
    image
}

/// Compiles a minimal `-nostdlib` ELF executable whose `DT_NEEDED` names
/// `soname`, without installing that library alongside it, so the guest's real
/// dynamic loader fails with the missing-shared-library error.
fn elf_with_a_missing_library(build_dir: &Path, soname: &str) -> Vec<u8> {
    let lib_src = build_dir.join("libmissing.c");
    let main_src = build_dir.join("main.c");
    let lib_so = build_dir.join(soname);
    let lib_link = build_dir.join("libmissing.so");
    let bin = build_dir.join("missing-library");
    std::fs::create_dir_all(build_dir).expect("create ELF build dir");
    std::fs::write(&lib_src, "void missing_sym(void) {}\n").expect("write stub library source");
    std::fs::write(
        &main_src,
        "extern void missing_sym(void);\nvoid _start(void) { missing_sym(); }\n",
    )
    .expect("write stub main source");
    let cc = |args: &[&str]| {
        let output = std::process::Command::new("cc")
            .args(args)
            .output()
            .expect("run cc to build missing-library ELF fixture");
        assert!(
            output.status.success(),
            "cc {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let soname_flag = format!("-Wl,-soname,{soname}");
    cc(&[
        "-shared",
        &soname_flag,
        "-nostdlib",
        "-o",
        lib_so.to_str().expect("utf-8 path"),
        lib_src.to_str().expect("utf-8 path"),
    ]);
    std::os::unix::fs::symlink(&lib_so, &lib_link).expect("symlink libmissing.so");
    let lib_dir_flag = format!("-L{}", build_dir.display());
    cc(&[
        "-nostdlib",
        "-Wl,-e,_start",
        "-Wl,--no-as-needed",
        &lib_dir_flag,
        "-o",
        bin.to_str().expect("utf-8 path"),
        main_src.to_str().expect("utf-8 path"),
        "-lmissing",
    ]);
    std::fs::read(&bin).expect("read compiled missing-library ELF")
}

/// A session on a daemon whose `[sandbox] read` is `read`, which ran `script`
/// until it showed every one of `wanted`. Returns the warnings of the create
/// about what was left out, and the copies of tool folders there were while the
/// session lived: its removal prunes them.
async fn session_reading(
    name: &str,
    directory: &Path,
    read: Vec<PathBuf>,
    files: &[PathBuf; 6],
    tool_spare_bytes: u64,
    script: &str,
    wanted: &[&str],
) -> (Vec<String>, Vec<String>) {
    let [kernel, rootfs, monitor, helper, guest, supervisor] = files;
    let worktrees = directory.join("worktrees");
    let servers = spawn_servers_configured(name, Some(""), |config| {
        config.worktree_root = Some(worktrees);
    })
    .await;
    let mut local = connect_unix(&servers.socket).await;
    let mut host = config(directory, supervisor.clone(), guest.clone());
    host.read = read;
    host.tool_spare_bytes = tool_spare_bytes;
    servers.registry.enable_sandbox(host);
    set_up(&mut local, directory, [monitor, helper, rootfs, kernel]).await;
    let repository = host_repository(directory);
    let created: SessionNewResult = call(
        &mut local,
        method::SESSION_NEW,
        json!({"agent": "shell", "cols": 100, "rows": 30, "sandbox": true, "repo": repository,
               "name": name}),
    )
    .await;
    let session = created.session;
    let _: serde_json::Value = call(
        &mut local,
        method::SESSION_INPUT,
        json!({"session_id": session.id, "text": script}),
    )
    .await;
    // The script's last line: everything it has to say is on the screen then.
    let screen = pohunek_test_support::wait::wait_until("the end of the script", || {
        read_screen(&servers.socket, &session.id, &["\nlooked"])
    })
    .await;
    let copies = std::fs::read_dir(directory.join("sandbox/tools"))
        .into_iter()
        .flatten()
        .map(|entry| entry.expect("an entry").file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| name.contains(".tree-"))
        .collect();
    let _: serde_json::Value = call(
        &mut local,
        method::SESSION_REMOVE_DISCARDING_WORK,
        json!({"session_id": session.id}),
    )
    .await;
    for seen in wanted {
        assert!(
            screen.contains(seen),
            "the guest does not show {seen:?}: {screen}"
        );
    }
    let notes = session
        .warnings
        .iter()
        .filter(|warning| warning.kind == SessionWarningKind::SandboxToolLeftOut)
        .map(|warning| warning.message.clone())
        .collect();
    (notes, copies)
}

/// Writes tool homes and agent homes further down `settings`, what only looks
/// like a Cargo home and folders named from inside a tool home; returns the
/// folders to name beside `settings`.
fn lookalike_layouts(directory: &Path, settings: &Path) -> [PathBuf; 3] {
    // Tool homes and agent homes further down, moved there by what only a
    // shell knows.
    for place in [
        "opt/cargo/credentials.toml",
        "opt/cargo/config.toml",
        // What a link at a place of credentials names.
        "opt/cargo/kept",
        "opt/nvm/versions/node/20/etc/npmrc",
        "agents/codex/auth.json",
        "agents/claude/.credentials.json",
        "agents/claude/.claude.json",
        // A copy the agent made of its file.
        "agents/claude/backups/.claude.json.backup.1",
        "agents/gemini/oauth_creds.json",
        // A version of a tool home further down that is a link to where it
        // was installed.
        "opt/node-21/etc/npmrc",
    ] {
        write(&settings.join(place), WITHHELD);
    }
    std::os::unix::fs::symlink("kept", settings.join("opt/cargo/config"))
        .expect("link a settings file");
    write(&settings.join("opt/cargo/bin/cargo"), ARRIVES);
    write(&settings.join("deeper/config.toml"), ARRIVES);
    write(&settings.join("opt/node-21/etc/control"), ARRIVES);
    let installs = settings.join("opt/mise/installs/node");
    std::fs::create_dir_all(&installs).expect("create a folder");
    std::os::unix::fs::symlink(settings.join("opt/node-21"), installs.join("21"))
        .expect("link a version");
    // A folder that only looks like a Cargo home: its `config` is a folder.
    let office = directory.join("office");
    for folder in [&office, &settings.join("lib/share")] {
        write(&folder.join("registry/entry"), ARRIVES);
        write(&folder.join("config/item"), ARRIVES);
    }
    // Folders named from inside a tool home.
    let inside = directory.join("inside");
    let version = inside.join("nvm/versions/node/22");
    let venv = inside.join("venv");
    for place in [version.join("etc/npmrc"), venv.join("pip.conf")] {
        write(&place, WITHHELD);
    }
    write(&version.join("etc/control"), ARRIVES);
    write(&venv.join("control"), ARRIVES);
    [office, version, venv]
}

/// Writes layouts that only links show: a tool's version that the named folder
/// is reached through, one link after another, one such way with a `..` behind
/// a link, and a settings file of a Cargo home that is itself a link. Returns
/// the links to name and where each of them ends.
fn linked_layouts(directory: &Path, cargo: &Path) -> ([PathBuf; 2], [PathBuf; 2]) {
    let installs = directory.join("chain/installs/node");
    std::fs::create_dir_all(&installs).expect("create a folder");
    let installed = ["20", "22"].map(|version| {
        let installed = directory.join(format!("srv-node-{version}"));
        write(&installed.join("etc/npmrc"), WITHHELD);
        write(&installed.join("etc/control"), ARRIVES);
        std::os::unix::fs::symlink(&installed, installs.join(version)).expect("link a version");
        installed
    });
    let alias = directory.join("alias");
    std::os::unix::fs::symlink(installs.join("20"), &alias).expect("link the version again");
    // `..` leads above the folder `current` ends at, not above `current`.
    std::os::unix::fs::symlink(&installs, directory.join("current")).expect("link the versions");
    let around = directory.join("around");
    std::os::unix::fs::symlink("current/../node/22", &around).expect("link a version around");
    write(&cargo.join("config.work.toml"), WITHHELD);
    std::fs::remove_file(cargo.join("config.toml")).expect("the settings written before");
    std::os::unix::fs::symlink("config.work.toml", cargo.join("config.toml"))
        .expect("link the settings");
    ([alias, around], installed)
}

/// No file at a place a credential can be reaches the guest, also when
/// `[sandbox] read` names the folder around it and when a tool's folder is a
/// link to another place.
#[tokio::test]
async fn no_credential_place_of_a_tool_folder_reaches_the_guest() {
    if !in_own_process() {
        return;
    }
    let Some(files) = machine_files() else {
        return;
    };
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let home = directory.path().join("home");
    // Homes that are links, as an owner who keeps them on another disk has.
    for (link, target) in [(".cargo", "cargo"), (".config/mise", "mise-config")] {
        let target = directory.path().join("elsewhere").join(target);
        std::fs::create_dir_all(&target).expect("create a folder");
        let link = home.join(link);
        std::fs::create_dir_all(link.parent().expect("below the home")).expect("create a folder");
        std::os::unix::fs::symlink(&target, &link).expect("make a link");
    }
    for place in CREDENTIAL_PLACES {
        write(&home.join(place), WITHHELD);
    }
    for file in TOOL_FILES {
        write(&home.join(file), ARRIVES);
    }
    // A tool home that only a shell's settings moved out of the home: nothing
    // names it to the daemon.
    let moved = directory.path().join("moved-cargo");
    for file in ["credentials.toml", "config.toml"] {
        write(&moved.join(file), WITHHELD);
    }
    write(&moved.join("bin/control"), ARRIVES);
    // What makes it a Cargo home.
    write(&moved.join("bin/cargo"), ARRIVES);
    // A folder that is no tool's home: its settings are the owner's own, and
    // a file named for credentials stays out of it too.
    let settings = directory.path().join("settings");
    for file in ["config", "config.toml"] {
        write(&settings.join(file), ARRIVES);
    }
    write(&settings.join("credentials.toml"), WITHHELD);
    let [office, version, venv] = lookalike_layouts(directory.path(), &settings);
    let mut environment = ProcessEnv::lock();
    environment.remove("CARGO_HOME");
    // A version that is a link to where it was installed.
    let linked = directory.path().join("opt-node");
    write(&linked.join("etc/npmrc"), WITHHELD);
    write(&linked.join("etc/control"), ARRIVES);
    std::os::unix::fs::symlink(&linked, home.join(".local/share/mise/installs/node/20"))
        .expect("link a version");
    let mut read = [
        ".config/git",
        ".config/pip",
        ".pip",
        ".cargo",
        ".nvm",
        ".bun",
        ".local/share/uv",
        ".local/share/mise",
        ".config/mise",
    ]
    .map(|folder| home.join(folder))
    .to_vec();
    read.push(moved.clone());
    read.push(linked.clone());
    read.push(settings.clone());
    read.extend([office.clone(), version, venv]);
    // A version named beside the folder whose link says what it is.
    read.push(settings.join("opt/node-21"));
    let (names, [installed, installed_around]) =
        linked_layouts(directory.path(), &home.join(".cargo"));
    read.extend(names);

    let marker = |text: &str| {
        let (first, rest) = text.split_at(4);
        // Split, so that the typed command does not read as its answer.
        format!("{first}\"\"{rest}")
    };
    let script = format!(
        "cd $HOME; echo withheld:$(grep -rl {} $HOME/.. {moved} {linked} {settings} {inside} \
         {installed} {installed_around} 2>/dev/null | wc -l); m=0; for f in {} {moved}/bin/control \
         {linked}/etc/control {installed}/etc/control {installed_around}/etc/control \
         {settings}/opt/node-21/etc/control {settings}/lib/share/config/item \
         {office}/config/item {inside}/nvm/versions/node/22/etc/control \
         {inside}/venv/control \
         {settings}/config {settings}/config.toml {settings}/deeper/config.toml \
         {settings}/opt/cargo/bin/cargo; do \
         grep -q {} $f || {{ echo gone $f; m=$((m+1)); }}; done; echo missing:$m; echo look\"\"ed",
        marker(WITHHELD),
        TOOL_FILES.join(" "),
        marker(ARRIVES),
        moved = moved.display(),
        linked = linked.display(),
        settings = settings.display(),
        office = office.display(),
        inside = directory.path().join("inside").display(),
        installed = installed.display(),
        installed_around = installed_around.display(),
    );
    let _ = session_reading(
        "credentials",
        directory.path(),
        read,
        &files,
        TOOL_SPARE_BYTES,
        &script,
        &["withheld:0\n", "missing:0\n"],
    )
    .await;
}

/// A folder of secrets that an XDG variable moved is refused where it is now.
#[tokio::test]
async fn a_secret_folder_an_xdg_variable_moved_is_not_read() {
    if !in_own_process() {
        return;
    }
    let Some([kernel, rootfs, monitor, helper, guest, supervisor]) = machine_files() else {
        return;
    };
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let mut environment = ProcessEnv::lock();
    environment.set("XDG_CONFIG_HOME", directory.path().join("config"));
    environment.set("XDG_DATA_HOME", directory.path().join("data"));
    for (number, secret) in [
        "config/gh",
        "config/gcloud",
        "config/muse",
        "config/opencode",
        "data/opencode",
    ]
    .iter()
    .enumerate()
    {
        let secret = directory.path().join(secret);
        write(&secret.join("token"), WITHHELD);
        // Each variant installs its own copy of the root image, so its files
        // are removed before the next variant writes another.
        let own = pohunek_test_support::tempdir().expect("variant directory");
        let fixture = own.path().to_path_buf();
        let worktrees = fixture.join("worktrees");
        let servers = spawn_servers_configured(&format!("moved-{number}"), Some(""), |config| {
            config.worktree_root = Some(worktrees);
        })
        .await;
        let mut local = connect_unix(&servers.socket).await;
        let mut host = config(&fixture, supervisor.clone(), guest.clone());
        host.read = vec![secret.clone()];
        servers.registry.enable_sandbox(host);
        set_up(&mut local, &fixture, [&monitor, &helper, &rootfs, &kernel]).await;
        let repository = host_repository(&fixture);
        let refusal = refused(
            &mut local,
            method::SESSION_NEW,
            json!({"agent": "shell", "cols": 100, "rows": 30, "sandbox": true,
                   "repo": repository, "name": "moved"}),
        )
        .await;
        assert_eq!(refusal.code, "sandbox_unavailable", "{refusal:?}");
        assert!(
            refusal.msg.contains(&secret.display().to_string()),
            "{refusal:?}"
        );
    }
}

/// A folder on a mount that does not answer is left out and named: the tool and
/// every other folder go inside as on a host without it.
#[tokio::test]
async fn a_folder_that_does_not_answer_costs_no_other() {
    let Some([kernel, rootfs, monitor, helper, guest, supervisor]) = machine_files() else {
        return;
    };
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    write(
        &directory.path().join("home/.cargo/bin/tool"),
        "tool-arrived",
    );
    let good = directory.path().join("shared");
    write(&good.join("note"), "good-arrived");
    let servers = spawn_servers_configured("unanswered", Some(""), |_config| {}).await;
    let mut local = connect_unix(&servers.socket).await;
    servers
        .registry
        .enable_sandbox(config(directory.path(), supervisor.clone(), guest.clone()));
    set_up(
        &mut local,
        directory.path(),
        [&monitor, &helper, &rootfs, &kernel],
    )
    .await;
    let repository = host_repository(directory.path());
    let work = Work {
        git: PathBuf::from("/usr/bin/git"),
        checkout: Checkout {
            path: "/home/owner/work".to_owned(),
            commit: head_of(&repository),
            branch: "sandbox/scenario".to_owned(),
            author_name: "Owner".to_owned(),
            author_email: "owner@example.invalid".to_owned(),
            started: 0,
            extra_ref: None,
        },
        repository,
    };
    // The disks are built here, with the ordinary deadline.
    let whole = SandboxHost::new(config(directory.path(), supervisor.clone(), guest.clone()));
    let prepared = whole
        .prepare("s-01WHOLE", &work, None)
        .await
        .expect("an instance without the mount");
    assert!(prepared.notes.is_empty(), "{:?}", prepared.notes);

    let mount = Unanswered::mount(&directory.path().join("mount"));
    let stalled = mount.at.join("folder");
    // A daemon of the same host, set up above, which reads the folder.
    let asked = spawn_servers_configured("unanswered-doctor", Some(""), |_config| {}).await;
    let mut asking = connect_unix(&asked.socket).await;
    let mut reading = config(directory.path(), supervisor.clone(), guest.clone());
    reading.read = vec![stalled.clone()];
    asked.registry.enable_sandbox(reading);
    let report = tokio::time::timeout(
        DOCTOR_ANSWERS,
        call::<_, protocol::DaemonDoctorResult>(&mut asking, method::DAEMON_DOCTOR, json!(null)),
    )
    .await;
    let mut settings = config(directory.path(), supervisor, guest);
    settings.read = vec![stalled.clone(), good];
    // Ends the wait for the folder that never answers. What else this host
    // does is to look at a few small files and at disks that are there.
    settings.create_budget = Duration::from_secs(60);
    settings.part_deadline = Duration::from_secs(10);
    let started = std::time::Instant::now();
    let prepared = SandboxHost::new(settings)
        .prepare("s-01UNANSWERED", &work, None)
        .await;
    let elapsed = started.elapsed();
    // Ahead of the runtime, which waits for the threads held in the mount.
    drop(mount);
    assert!(
        elapsed < Duration::from_secs(18),
        "dead-mount read waited {elapsed:?} (expected close to 10 s part_deadline, not 2x)"
    );
    let notes = prepared.expect("an instance beside the mount").notes;
    let named = format!("names {}, which is left out", stalled.display());
    assert!(notes.iter().any(|note| note.contains(&named)), "{notes:?}");
    let report = report.expect("`doctor` answers beside the mount");
    let check = report
        .report
        .checks
        .iter()
        .find(|check| check.name == "sandbox")
        .expect("the check of the sandbox");
    assert!(check.detail.contains(&named), "{}", check.detail);
    let disks = |id: &str| -> serde_json::Value {
        let record = directory
            .path()
            .join("sandbox/state/instances")
            .join(id)
            .join("instance.json");
        let record = std::fs::read(record).expect("read the record");
        let record: serde_json::Value = serde_json::from_slice(&record).expect("a record");
        record["plan"]["tool_disks"].clone()
    };
    let expected = disks("s-01WHOLE");
    // The Rust tool and the other folder.
    assert_eq!(expected.as_array().map(Vec::len), Some(2), "{expected}");
    assert_eq!(disks("s-01UNANSWERED"), expected);
}

/// The commit `HEAD` of `repository` names.
fn head_of(repository: &Path) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("run git");
    assert!(output.status.success(), "{}", output.status);
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// A mounted file system whose requests nobody answers, as one of a server that
/// is gone: whatever looks into it waits until it is dropped.
struct Unanswered {
    at: PathBuf,
    device: Option<OwnedFd>,
    /// `fusermount3` unmounts when this closes.
    watched: Option<UnixStream>,
    helper: std::process::Child,
}

impl Unanswered {
    fn mount(at: &Path) -> Self {
        assert!(
            Path::new("/dev/fuse").exists(),
            "there is no /dev/fuse: load the fuse kernel module (`modprobe fuse`)"
        );
        std::fs::create_dir(at).expect("create the mount point");
        let (watched, theirs) = UnixStream::pair().expect("a socket pair");
        rustix::io::fcntl_setfd(&theirs, rustix::io::FdFlags::empty()).expect("pass the socket on");
        let helper = std::process::Command::new("fusermount3")
            .args(["-o", "auto_unmount", "--"])
            .arg(at)
            .env("_FUSE_COMMFD", theirs.as_raw_fd().to_string())
            .spawn()
            .unwrap_or_else(|error| {
                panic!("cannot run fusermount3: install the fuse3 package ({error})")
            });
        drop(theirs);
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        let mut byte = [0_u8; 1];
        recvmsg(
            &watched,
            &mut [IoSliceMut::new(&mut byte)],
            &mut control,
            RecvFlags::CMSG_CLOEXEC,
        )
        .expect("receive the device of the mount");
        let device = control.drain().find_map(|message| match message {
            RecvAncillaryMessage::ScmRights(mut fds) => fds.next(),
            _ => None,
        });
        assert!(device.is_some(), "fusermount3 mounted nothing");
        Self {
            at: at.to_path_buf(),
            device,
            watched: Some(watched),
            helper,
        }
    }
}

impl Drop for Unanswered {
    fn drop(&mut self) {
        // Ends every request that waits.
        drop(self.device.take());
        // Unmounted by name: the helper's own unmount of a dead mount does not
        // happen on every host, and the fixture cannot be removed under it.
        let unmounted = std::process::Command::new("fusermount3")
            .args(["-u", "-z", "--"])
            .arg(&self.at)
            .status();
        if !unmounted
            .as_ref()
            .is_ok_and(std::process::ExitStatus::success)
        {
            eprintln!("left mounted: {}: {unmounted:?}", self.at.display());
        }
        drop(self.watched.take());
        let _ = self.helper.wait();
    }
}

/// A folder `[sandbox] read` names arrives when it can: one inside a tool's
/// folder beside what the tool brings, and each whatever becomes of another,
/// which is named with why.
#[tokio::test]
async fn each_folder_the_owner_adds_arrives_or_is_named_alone() {
    let Some(files) = machine_files() else {
        return;
    };
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let home = directory.path().join("home");
    write(&home.join(".cargo/bin/tool"), "tool-arrived");
    write(&home.join(".cargo/registry/crate"), "registry-arrived");
    let shared = directory.path().join("shared");
    write(&shared.join("good/note"), "good-arrived");
    write(&shared.join("big/huge"), "");
    // Sparse: its size is past the limit of a folder and it takes no room.
    std::fs::File::options()
        .write(true)
        .open(shared.join("big/huge"))
        .and_then(|file| file.set_len(5 * 1024 * 1024 * 1024))
        .expect("make a large file");
    write(&shared.join("locked/file"), "unreadable");
    std::fs::set_permissions(
        shared.join("locked/file"),
        std::os::unix::fs::PermissionsExt::from_mode(0o000),
    )
    .expect("make the file unreadable");
    // A toolchain linked from elsewhere is in its tool as a link only.
    write(&shared.join("linked/note"), "linked-arrived");
    write(
        &home.join(".rustup/settings.toml"),
        "default_toolchain = \"linked\"\n",
    );
    std::fs::create_dir_all(home.join(".rustup/toolchains")).expect("create a folder");
    std::os::unix::fs::symlink(
        shared.join("linked"),
        home.join(".rustup/toolchains/linked"),
    )
    .expect("link a toolchain");
    // A tool that is left out for its size, with a folder of it that fits.
    let python = home.join(".local/share/uv/python");
    write(&python.join("small/note"), "small-arrived");
    sparse(&python.join("huge/file"), 5 * 1024 * 1024 * 1024);
    // A link to what stays outside, in the tool and in a folder added to it.
    std::os::unix::fs::symlink(home.join("notes"), home.join(".cargo/bin/outward"))
        .expect("make a link");
    let read = vec![
        home.join(".cargo"),
        shared.join("linked"),
        python.join("small"),
        home.join(".cargo/registry"),
        shared.join("big"),
        shared.join("locked"),
        shared.join("good"),
        shared.join("closed/inner"),
    ];
    // A folder in one that may not be searched: it cannot be looked at.
    write(&shared.join("closed/inner/note"), "closed-arrived");
    let closed = shared.join("closed");
    let mode = <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode;
    std::fs::set_permissions(&closed, mode(0)).expect("close the folder");
    let script = format!(
        "cat $HOME/.cargo/bin/tool; echo; cat $HOME/.cargo/registry/crate; echo; \
         cat {shared}/good/note; echo; cat {shared}/linked/note; echo; \
         cat {python}/small/note; echo; echo look\"\"ed",
        python = python.display(),
        shared = shared.display(),
    );
    let (notes, _) = session_reading(
        "added",
        directory.path(),
        read,
        &files,
        TOOL_SPARE_BYTES,
        &script,
        &[
            "\ntool-arrived",
            "\nregistry-arrived",
            "\ngood-arrived",
            "\nlinked-arrived",
            "\nsmall-arrived",
        ],
    )
    .await;
    std::fs::set_permissions(&closed, mode(0o755)).expect("open the folder");
    let inner = shared.join("closed/inner").display().to_string();
    assert!(
        notes
            .iter()
            .any(|note| note.contains(&inner) && note.contains("cannot be read")),
        "{notes:?}"
    );
    for (folder, file) in [("big", "big/huge"), ("locked", "locked/file")] {
        let named = shared.join(folder).display().to_string();
        let file = shared.join(file).display().to_string();
        assert!(
            notes
                .iter()
                .any(|note| note.contains(&named) && note.contains(&file)),
            "{folder}: {notes:?}"
        );
    }
    assert!(!notes.iter().any(|note| note.contains("good")), "{notes:?}");
    let outward = notes.join("\n").matches("bin/outward (a link to").count();
    assert_eq!(outward, 1, "{notes:?}");
    assert!(
        notes.iter().any(|note| note.starts_with("uv is left out")),
        "{notes:?}"
    );
}

/// A file of `length` bytes that takes no room.
fn sparse(path: &Path, length: u64) {
    write(path, "");
    std::fs::File::options()
        .write(true)
        .open(path)
        .and_then(|file| file.set_len(length))
        .expect("make a large file");
}

/// A file below `folder` whose path is just within what the system opens, so
/// that no copy of the folder has room for its name.
fn at_the_path_limit(folder: &Path) -> PathBuf {
    let mut path = folder.join("aa");
    let length = |path: &Path| path.as_os_str().len();
    while length(&path) + 201 < PATH_LIMIT - 100 {
        path = path.join("d".repeat(200));
    }
    let rest = PATH_LIMIT - length(&path) - 1;
    path = path.join("f".repeat(rest));
    write(&path, "deep");
    path
}

/// A folder the owner adds that does not fit beside its tool, or cannot be
/// copied, is dropped and named: the tool and every other folder arrive, and no
/// copy stays behind.
#[tokio::test]
async fn an_added_folder_that_does_not_go_never_costs_the_tool() {
    let Some(files) = machine_files() else {
        return;
    };
    let _shm_lock = HostLock::acquire(
        SHM_FREE_SPACE_LOCK,
        "sandbox_tools::an_added_folder_that_does_not_go_never_costs_the_tool",
    );
    // In memory, where the builds of other work take none of the room.
    // hermetic-allowed: #2933 the scenario measures the free room of its file system
    let directory = tempfile::Builder::new()
        .prefix("ph-tools-")
        .tempdir_in("/dev/shm")
        .expect("a fixture directory in memory");
    let room = rustix::fs::statvfs(directory.path()).expect("the free space");
    // Whatever the size of the host, a tool disk has at most the room of one
    // nearly full folder: too little to hold that folder twice, as a build does,
    // and enough for the tool.
    let spare = (room.f_bavail * room.f_frsize).saturating_sub(NEARLY_A_FOLDER);
    let home = directory.path().join("home");
    write(&home.join(".cargo/bin/tool"), "tool-arrived");
    let registry = home.join(".cargo/registry");
    write(&registry.join("good/note"), "good-arrived");
    let shared = directory.path().join("shared");
    write(&shared.join("fine/note"), "fine-arrived");
    // Each fits and cannot be copied: one of its own, one below the tool.
    let mut added = vec![shared.join("deep"), registry.join("deep")];
    for number in 0..2 {
        let folder = registry.join(format!("big-{number:02}"));
        sparse(&folder.join("zz-huge"), NEARLY_A_FOLDER);
        added.push(folder);
    }
    let deep: Vec<PathBuf> = added
        .iter()
        .map(|folder| at_the_path_limit(folder))
        .collect();
    let mut read = added.clone();
    read.push(registry.join("good"));
    read.push(shared.join("fine"));
    // What a daemon that ended during a build left behind.
    let tools = directory.path().join("sandbox/tools");
    write(&tools.join("rust-0.tree-1-0/0/bin/tool"), "left behind");
    std::fs::set_permissions(
        directory.path().join("sandbox"),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .expect("keep the sandbox directory private");
    std::fs::set_permissions(&tools, std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .expect("keep the tools private");

    let script = format!(
        "cat $HOME/.cargo/bin/tool; echo; cat {registry}/good/note; echo; \
         cat {shared}/fine/note; echo; echo look\"\"ed",
        registry = registry.display(),
        shared = shared.display(),
    );
    let (notes, copies) = session_reading(
        "unfit",
        directory.path(),
        read,
        &files,
        spare,
        &script,
        &["\ntool-arrived", "\ngood-arrived", "\nfine-arrived"],
    )
    .await;
    for folder in &added {
        let named = folder.display().to_string();
        assert!(
            notes
                .iter()
                .any(|note| note.contains(&format!("names {named}, which is left out"))),
            "{named}: {notes:?}"
        );
    }
    assert!(
        notes.iter().any(|note| note.contains("MiB are free")),
        "{notes:?}"
    );
    // A copy that fails names the file.
    let shared_deep = deep[0].display().to_string();
    assert!(
        notes.iter().any(|note| note.contains(&shared_deep)),
        "{notes:?}"
    );
    assert!(copies.is_empty(), "{copies:?}");
}

/// The owner moves a folder away and leaves a link to it while a tool disk is
/// built: the copy writes through no link, so the owner's files stay whole.
#[tokio::test]
async fn a_folder_that_became_a_link_is_not_written_through() {
    let Some([kernel, rootfs, monitor, helper, guest, supervisor]) = machine_files() else {
        return;
    };
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let home = directory.path().join("home");
    write(&home.join(".cargo/bin/tool"), "tool-arrived");
    let registry = home.join(".cargo/registry");
    write(&registry.join("crate"), "owners-own-content");
    // Larger than the registry, so that it is the one dropped for the disk
    // that could not be written.
    let ballast = home.join(".cargo/ballast");
    write(&ballast.join("weight"), &"w".repeat(4096));
    let moved = directory.path().join("moved-registry");
    let swapped = directory.path().join("swapped");
    // The first disk of the Rust tool is refused, after the owner moved the
    // folder; the next one is copied from what was read before that.
    let wrapper = directory.path().join("supervisor");
    write(
        &wrapper,
        &format!(
            "#!/bin/sh\n\
             [ \"$1\" = host ] || exec {supervisor} \"$@\"\n\
             request=$(cat)\n\
             case \"$request\" in *'\"seed\"'*/rust-*)\n\
             if [ ! -e {swapped} ]; then touch {swapped}; mv {registry} {moved}; \
             ln -s {moved} {registry}; exit 1; fi ;;\n\
             esac\n\
             printf %s \"$request\" | {supervisor} \"$@\"\n",
            supervisor = supervisor.display(),
            swapped = swapped.display(),
            registry = registry.display(),
            moved = moved.display(),
        ),
    );
    std::fs::set_permissions(
        &wrapper,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .expect("make the wrapper run");

    let servers = spawn_servers_configured("swapped", Some(""), |_config| {}).await;
    let mut local = connect_unix(&servers.socket).await;
    let mut host = config(directory.path(), wrapper, guest);
    host.read = vec![registry.clone(), ballast];
    servers.registry.enable_sandbox(host);
    // The setup builds the tool disks ahead of any session.
    set_up(
        &mut local,
        directory.path(),
        [&monitor, &helper, &rootfs, &kernel],
    )
    .await;
    assert!(swapped.exists(), "the folder was not moved");
    assert_eq!(
        std::fs::read_to_string(moved.join("crate")).expect("read the owner's file"),
        "owners-own-content"
    );
    let status: protocol::SandboxStatus =
        call(&mut local, method::SANDBOX_STATUS, json!(null)).await;
    let named = registry.display().to_string();
    assert!(
        status
            .tools_left_out
            .iter()
            .any(|note| note.contains(&named) && note.contains("changed while")),
        "{:?}",
        status.tools_left_out
    );
}

/// A tool that does not fit is dropped without the folder the owner names
/// inside it: that folder arrives on its own, and nothing calls it covered.
#[tokio::test]
async fn a_folder_inside_a_tool_that_does_not_fit_arrives() {
    let Some(files) = machine_files() else {
        return;
    };
    let _shm_lock = HostLock::acquire(
        SHM_FREE_SPACE_LOCK,
        "sandbox_tools::a_folder_inside_a_tool_that_does_not_fit_arrives",
    );
    // hermetic-allowed: #2933 the scenario measures the free room of its file system
    let directory = tempfile::Builder::new()
        .prefix("ph-inside-")
        .tempdir_in("/dev/shm")
        .expect("a fixture directory in memory");
    let room = rustix::fs::statvfs(directory.path()).expect("the free space");
    let spare = (room.f_bavail * room.f_frsize).saturating_sub(NEARLY_A_FOLDER);
    let home = directory.path().join("home");
    let kept = home.join(".cargo/bin/kept");
    write(&kept.join("note"), "kept-arrived");
    sparse(&home.join(".cargo/bin/zz-huge"), NEARLY_A_FOLDER);
    let script = format!("cat {}/note; echo; echo look\"\"ed", kept.display());
    let (notes, _) = session_reading(
        "inside",
        directory.path(),
        vec![kept.clone()],
        &files,
        spare,
        &script,
        &["\nkept-arrived"],
    )
    .await;
    assert!(
        notes
            .iter()
            .any(|note| note.starts_with("rust is left out")),
        "{notes:?}"
    );
    assert!(
        !notes.iter().any(|note| note.contains("covers already")),
        "{notes:?}"
    );
}

/// The failures the probe kept for the Rust tool disk, as the file holds them.
fn probed_failures(cache: &serde_json::Value) -> Vec<serde_json::Value> {
    assert_eq!(cache["format"], 1, "{cache}");
    let disk = &cache["disks"][0];
    assert_eq!(disk["tool"], "rust", "{cache}");
    disk["failed"]
        .as_array()
        .expect("the failures of the disk")
        .clone()
}

/// Whether the failures name `program`, and not one of `starts`.
fn names_only(failed: &[serde_json::Value], program: &str) {
    let named: Vec<&str> = failed
        .iter()
        .filter_map(|failure| failure["program"].as_str())
        .collect();
    assert!(
        named.iter().any(|named| named.ends_with(program)),
        "{program} is named: {named:?}"
    );
    for starts in ["/works", "/linked"] {
        assert!(
            !named.iter().any(|named| named.ends_with(starts)),
            "a program that starts is no failure: {named:?}"
        );
    }
}

/// How many notes of `left_out` name `needle` as a program that did not start.
fn notes_of(left_out: &[String], needle: &str) -> usize {
    left_out
        .iter()
        .filter(|note| note.contains("did not start") && note.contains(needle))
        .count()
}

/// A program that does not start in the machine is named by the file the probe
/// keeps and by `sandbox.status`; a program that starts, and one the probe
/// reaches through a link, are named by neither.
#[tokio::test]
async fn the_tool_probe_names_the_programs_that_do_not_start_in_the_machine() {
    let Some(files) = machine_files() else {
        return;
    };
    let [kernel, rootfs, monitor, helper, guest, supervisor] = files;
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let bins = directory.path().join("home/.cargo/bin");
    std::fs::create_dir_all(&bins).expect("create the folder of programs");
    // A program that starts and answers.
    executable(&bins.join("works"), b"#!/bin/sh\nexit 0\n");
    // The same program behind a link, which the probe follows.
    std::os::unix::fs::symlink(bins.join("works"), bins.join("linked")).expect("link a program");
    // A program the kernel refuses for the loader it names.
    let elf = elf_with_a_missing_interpreter("/nonexistent/ld-pohunek-scenario.so.1");
    executable(&bins.join("no-interpreter"), &elf);
    // A real ELF executable linked against a shared library absent from the guest.
    let build_dir = pohunek_test_support::tempdir().expect("ELF build tempdir");
    let missing_lib_elf = elf_with_a_missing_library(build_dir.path(), "libmissing.so.1");
    executable(&bins.join("missing-library"), &missing_lib_elf);

    let servers = spawn_servers_configured("probe", Some(""), |_config| {}).await;
    let mut local = connect_unix(&servers.socket).await;
    servers
        .registry
        .enable_sandbox(config(directory.path(), supervisor, guest));
    set_up(
        &mut local,
        directory.path(),
        [&monitor, &helper, &rootfs, &kernel],
    )
    .await;

    let cache: serde_json::Value = serde_json::from_slice(
        &std::fs::read(directory.path().join("sandbox/tools/probe.json"))
            .expect("the probe keeps what it found"),
    )
    .expect("the file of the probe is JSON");
    let failed = probed_failures(&cache);
    names_only(&failed, "/home/.cargo/bin/no-interpreter");
    names_only(&failed, "/home/.cargo/bin/missing-library");
    assert!(
        failed
            .iter()
            .any(|failure| failure["library"] == "libmissing.so.1"),
        "the library the loader could not open is named: {failed:?}"
    );

    let status: protocol::SandboxStatus =
        call(&mut local, method::SANDBOX_STATUS, json!(null)).await;
    let left_out = &status.tools_left_out;
    assert_eq!(notes_of(left_out, "bin/no-interpreter"), 1, "{left_out:?}");
    assert_eq!(notes_of(left_out, "bin/missing-library"), 1, "{left_out:?}");
    assert!(
        left_out.iter().any(|note| note.contains("libmissing.so.1")),
        "{left_out:?}"
    );
    for starts in ["bin/works", "bin/linked"] {
        assert_eq!(notes_of(left_out, starts), 0, "{left_out:?}");
    }
}

/// A host that names what a machine may reach records the session as one that
/// reaches only those names, in the answer that starts it and in the list.
#[tokio::test]
async fn a_session_of_a_listed_network_is_recorded_as_one() {
    let Some(files) = machine_files() else {
        return;
    };
    let [kernel, rootfs, monitor, helper, guest, supervisor] = files;
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let worktrees = directory.path().join("worktrees");
    let servers = spawn_servers_configured("listed", Some(""), |config| {
        config.worktree_root = Some(worktrees);
    })
    .await;
    let mut local = connect_unix(&servers.socket).await;
    let mut host = config(directory.path(), supervisor, guest);
    host.network = Policy {
        ports: WEB_PORTS.to_vec(),
        names: Some(vec!["example.com".to_owned()]),
    };
    servers.registry.enable_sandbox(host);
    set_up(
        &mut local,
        directory.path(),
        [&monitor, &helper, &rootfs, &kernel],
    )
    .await;
    let repository = host_repository(directory.path());
    let created: SessionNewResult = call(
        &mut local,
        method::SESSION_NEW,
        json!({"agent": "shell", "cols": 100, "rows": 30, "sandbox": true,
               "repo": repository, "name": "listed"}),
    )
    .await;
    let session = created.session;
    assert_eq!(
        session
            .sandbox
            .as_ref()
            .expect("a sandboxed session")
            .network,
        SandboxNetwork::List
    );

    let listed: Vec<SessionInfo> = call(&mut local, method::SESSION_LIST, json!({})).await;
    let listed = listed
        .iter()
        .find(|listed| listed.id == session.id)
        .expect("the session is listed");
    assert_eq!(
        listed
            .sandbox
            .as_ref()
            .expect("a sandboxed session")
            .network,
        SandboxNetwork::List
    );
    let _: serde_json::Value = call(
        &mut local,
        method::SESSION_REMOVE_DISCARDING_WORK,
        json!({"session_id": session.id}),
    )
    .await;
}

/// One HTTP request recorded by [`GatewayUpstream`].
#[derive(Debug, Clone)]
struct RecordedGatewayRequest {
    method: String,
    target: String,
    authorization: Option<String>,
    body: Vec<u8>,
}

/// A loopback HTTP/1.1 gateway upstream that records each request and serves a
/// fixed JSON response without echoing any credential.
struct GatewayUpstream {
    addr: std::net::SocketAddr,
    requests: std::sync::Arc<std::sync::Mutex<Vec<RecordedGatewayRequest>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl GatewayUpstream {
    fn start() -> Self {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .expect("bind gateway upstream");
        let addr = listener.local_addr().expect("gateway upstream address");
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let recorded = std::sync::Arc::clone(&requests);
        let stopped = std::sync::Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            for accepted in listener.incoming() {
                if stopped.load(std::sync::atomic::Ordering::Acquire) {
                    break;
                }
                let Ok(mut stream) = accepted else {
                    break;
                };
                if let Some(request) = read_gateway_request(&mut stream) {
                    recorded.lock().expect("requests lock").push(request);
                    let body = br#"{"served":"gw-ok"}"#;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = std::io::Write::write_all(&mut stream, response.as_bytes());
                    let _ = std::io::Write::write_all(&mut stream, body);
                    let _ = std::io::Write::flush(&mut stream);
                }
            }
        });
        Self {
            addr,
            requests,
            stop,
            thread: Some(thread),
        }
    }

    fn requests(&self) -> Vec<RecordedGatewayRequest> {
        self.requests.lock().expect("requests lock").clone()
    }
}

impl Drop for GatewayUpstream {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        // Wake the blocking accept loop so it observes `stop` and exits.
        let _ = std::net::TcpStream::connect(self.addr);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn read_gateway_request(stream: &mut std::net::TcpStream) -> Option<RecordedGatewayRequest> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut data = Vec::new();
    let mut buffer = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = data.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos + 4;
        }
        let read = std::io::Read::read(stream, &mut buffer).ok()?;
        if read == 0 {
            return None;
        }
        data.extend_from_slice(&buffer[..read]);
        if data.len() > 64 * 1024 {
            return None;
        }
    };
    let head_text = std::str::from_utf8(&data[..head_end]).ok()?;
    let mut lines = head_text.split("\r\n");
    let mut request_line = lines.next()?.split_whitespace();
    let method = request_line.next()?.to_owned();
    let target = request_line.next()?.to_owned();
    let mut content_length = 0usize;
    let mut authorization = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            content_length = value.parse().ok()?;
        } else if name.eq_ignore_ascii_case("authorization") {
            authorization = Some(value.to_owned());
        }
    }
    let mut body = data[head_end..].to_vec();
    while body.len() < content_length {
        let want = (content_length - body.len()).min(buffer.len());
        let read = std::io::Read::read(stream, &mut buffer[..want]).ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&buffer[..read]);
    }
    body.truncate(content_length);
    Some(RecordedGatewayRequest {
        method,
        target,
        authorization,
        body,
    })
}

async fn save_gateway_login(
    local: &mut tokio_util::codec::Framed<tokio::net::UnixStream, tokio_util::codec::LinesCodec>,
    name: &str,
    port: u16,
    base_path: &str,
    secret: &str,
) {
    let bare_origin = format!("http://127.0.0.1:{port}");
    let propose_params = protocol::SandboxLoginAddParams {
        name: name.to_owned(),
        source: protocol::SandboxLoginSource::Gateway,
        protocol: Some(protocol::SandboxLoginProtocol::OpenaiResponses),
        origin: Some(format!("{bare_origin}{base_path}")),
        extra_paths: Vec::new(),
        auth: None,
        models: Vec::new(),
        no_key: false,
        replace: false,
        secret: None,
        expect: None,
        accept_claude_terms_risk: false,
        from_package: None,
    };
    let proposed: protocol::SandboxLoginAddResult =
        call(local, method::SANDBOX_LOGIN_ADD, json!(propose_params)).await;
    let protocol::SandboxLoginAddResult::Proposed(proposal) = proposed else {
        panic!("expected a proposal, got {proposed:?}");
    };
    assert_eq!(proposal.origin, bare_origin);
    assert_eq!(proposal.addresses, vec!["127.0.0.1"]);

    let save_params = protocol::SandboxLoginAddParams {
        secret: Some(protocol::SandboxSecret::new(secret).expect("test secret")),
        expect: Some(proposal.digest),
        ..propose_params
    };
    let saved: protocol::SandboxLoginAddResult =
        call(local, method::SANDBOX_LOGIN_ADD, json!(save_params)).await;
    assert!(
        matches!(&saved, protocol::SandboxLoginAddResult::Saved(summary) if summary.name == name),
        "expected saved login, got {saved:?}"
    );
}

/// Runs `curl` against the guest login forwarder before and after removing the
/// login through the daemon, verifying the served response, header injection,
/// base-path rewrite, and post-removal 403 refusal.
async fn verify_gateway_login_round_trip(
    local: &mut tokio_util::codec::Framed<tokio::net::UnixStream, tokio_util::codec::LinesCodec>,
    socket: &Path,
    session_id: &protocol::SessionId,
    upstream: &GatewayUpstream,
    login_name: &str,
    secret: &str,
) {
    let first_command = "body=$(curl -sS -m 15 -w '\\nCODE:%{http_code}' -X POST http://127.0.0.1:15002/v1/responses -H 'Content-Type: application/json' -d '{\"input\":\"hi\"}'); printf '\\n%s\\n' \"FIRST:$body\"";
    let _: serde_json::Value = call(
        local,
        method::SESSION_INPUT,
        json!({"session_id": session_id, "text": first_command}),
    )
    .await;
    let screen = pohunek_test_support::wait::wait_until("the first gateway response", || {
        read_screen(socket, session_id, &["CODE:200", "gw-ok"])
    })
    .await;
    assert!(
        !screen.contains(secret),
        "the login secret must never reach the guest screen: {screen}"
    );

    let recorded = upstream.requests();
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    assert_eq!(recorded[0].method, "POST");
    assert_eq!(recorded[0].target, "/team-a/responses");
    assert_eq!(
        recorded[0].authorization.as_deref(),
        Some(format!("Bearer {secret}").as_str())
    );
    assert_eq!(recorded[0].body, br#"{"input":"hi"}"#);

    let removed: protocol::SandboxLoginRemoveResult = call(
        local,
        method::SANDBOX_LOGIN_REMOVE,
        json!(protocol::SandboxLoginRemoveParams {
            name: login_name.to_owned(),
        }),
    )
    .await;
    assert!(removed.removed, "{removed:?}");

    // `LoginWatcher` polls the removed login file on a 100 ms interval before
    // delivering `DropToken`, so wait with a bounded poll loop until the proxy
    // answers 403, then verify a subsequent request is refused without reaching
    // the upstream.
    let revoke_poll = "tries=0; last=none; while [ $tries -lt 50 ]; do code=$(curl -sS -m 5 -o after-body -w '%{http_code}' -X POST http://127.0.0.1:15002/v1/responses -H 'Content-Type: application/json' -d '{\"input\":\"poll\"}' 2>/dev/null || echo err); last=\"$code\"; if [ \"$code\" = \"403\" ]; then printf '\\nREVOKED:%s\\n' \"$code\"; break; fi; tries=$((tries + 1)); sleep 0.2; done; if [ \"$last\" != \"403\" ]; then printf '\\nREVOKED_TIMEOUT:%s\\n' \"$last\"; fi";
    let _: serde_json::Value = call(
        local,
        method::SESSION_INPUT,
        json!({"session_id": session_id, "text": revoke_poll}),
    )
    .await;
    let revoked_screen =
        pohunek_test_support::wait::wait_until("the login proxy to revoke", || async {
            let mut client = connect_unix(socket).await;
            let read: protocol::SessionReadResult = call(
                &mut client,
                method::SESSION_READ,
                json!({"session_id": session_id, "source": "recent_unwrapped"}),
            )
            .await;
            (read.text.contains("\nREVOKED:403") || read.text.contains("\nREVOKED_TIMEOUT:"))
                .then_some(read.text)
        })
        .await;
    assert!(
        revoked_screen.contains("\nREVOKED:403"),
        "login proxy did not revoke with HTTP 403 within the bounded poll: {revoked_screen}"
    );
    let count_when_revoked = upstream.requests().len();

    let after_command = "code=$(curl -sS -m 5 -o after-body -w '%{http_code}' -X POST http://127.0.0.1:15002/v1/responses -H 'Content-Type: application/json' -d '{\"input\":\"after-revoked\"}' 2>/dev/null || echo err); printf '\\nAFTER:%s\\n' \"$code\"";
    let _: serde_json::Value = call(
        local,
        method::SESSION_INPUT,
        json!({"session_id": session_id, "text": after_command}),
    )
    .await;
    let after_screen = pohunek_test_support::wait::wait_until("the refused response", || async {
        let mut client = connect_unix(socket).await;
        let read: protocol::SessionReadResult = call(
            &mut client,
            method::SESSION_READ,
            json!({"session_id": session_id, "source": "recent_unwrapped"}),
        )
        .await;
        read.text.contains("\nAFTER:").then_some(read.text)
    })
    .await;
    assert!(
        after_screen.contains("\nAFTER:403"),
        "expected HTTP 403 after revocation, got: {after_screen}"
    );
    let after_requests = upstream.requests();
    assert!(
        after_requests
            .iter()
            .skip(1)
            .all(|req| req.body == br#"{"input":"poll"}"#),
        "only poll requests sent before DropToken may reach the upstream: {after_requests:?}"
    );
    assert_eq!(
        after_requests.len(),
        count_when_revoked,
        "a refused request after login removal must not reach the upstream: {after_requests:?}"
    );
}

/// Stores a gateway login with a non-`/v1` base path through the daemon,
/// starts a sandboxed `shell` session with `--login`, sends a request through
/// the guest forwarder, real supervisor and jailed `login` proxy role using
/// `curl`, removes the login through the daemon, and observes the next request
/// refused with HTTP 403 without reaching the upstream.
#[tokio::test]
async fn a_sandboxed_shell_sends_requests_through_a_gateway_login_until_removed() {
    const LOGIN_NAME: &str = "gw-e2e";
    const TEST_SECRET: &str = "sk-gw-vm-e2e-0123456789abcdef";

    let Some(files) = machine_files() else {
        return;
    };
    let [kernel, rootfs, monitor, helper, guest, supervisor] = files;
    let upstream = GatewayUpstream::start();
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let worktrees = directory.path().join("worktrees");
    let servers = spawn_servers_configured("gateway-login-vm", Some(""), |config| {
        config.worktree_root = Some(worktrees);
    })
    .await;
    let mut local = connect_unix(&servers.socket).await;
    servers
        .registry
        .enable_sandbox(config(directory.path(), supervisor, guest));
    set_up(
        &mut local,
        directory.path(),
        [&monitor, &helper, &rootfs, &kernel],
    )
    .await;
    save_gateway_login(
        &mut local,
        LOGIN_NAME,
        upstream.addr.port(),
        "/team-a",
        TEST_SECRET,
    )
    .await;

    let repository = host_repository(directory.path());
    let created: SessionNewResult = call(
        &mut local,
        method::SESSION_NEW,
        json!({
            "agent": "shell",
            "cols": 100,
            "rows": 30,
            "sandbox": true,
            "sandbox_login": LOGIN_NAME,
            "repo": repository,
            "name": "gw-e2e",
            "skip_repo_hooks": true
        }),
    )
    .await;
    let session = created.session;
    assert_eq!(
        session
            .sandbox
            .as_ref()
            .expect("sandboxed session")
            .login
            .as_deref(),
        Some(LOGIN_NAME)
    );
    verify_gateway_login_round_trip(
        &mut local,
        &servers.socket,
        &session.id,
        &upstream,
        LOGIN_NAME,
        TEST_SECRET,
    )
    .await;
    let _: serde_json::Value = call(
        &mut local,
        method::SESSION_REMOVE_DISCARDING_WORK,
        json!({"session_id": session.id}),
    )
    .await;
}

/// Stand-in Anthropic upstream that serves 200 normally and 401 when the
/// request body contains `"trigger-401"`, recording requests without echoing
/// credentials.
struct RecipeUpstream {
    addr: std::net::SocketAddr,
    requests: std::sync::Arc<std::sync::Mutex<Vec<RecordedGatewayRequest>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl RecipeUpstream {
    fn start() -> Self {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .expect("bind recipe upstream");
        let addr = listener.local_addr().expect("recipe upstream address");
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let recorded = std::sync::Arc::clone(&requests);
        let stopped = std::sync::Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            for accepted in listener.incoming() {
                if stopped.load(std::sync::atomic::Ordering::Acquire) {
                    break;
                }
                let Ok(mut stream) = accepted else {
                    break;
                };
                if let Some(request) = read_gateway_request(&mut stream) {
                    let wants_401 = std::str::from_utf8(&request.body)
                        .is_ok_and(|text| text.contains("trigger-401"));
                    recorded.lock().expect("requests lock").push(request);
                    let (status, body) = if wants_401 {
                        (
                            "401 Unauthorized",
                            br#"{"error":"standin-unauthorized"}"#.as_slice(),
                        )
                    } else {
                        ("200 OK", br#"{"served":"recipe-ok"}"#.as_slice())
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = std::io::Write::write_all(&mut stream, response.as_bytes());
                    let _ = std::io::Write::write_all(&mut stream, body);
                    let _ = std::io::Write::flush(&mut stream);
                }
            }
        });
        Self {
            addr,
            requests,
            stop,
            thread: Some(thread),
        }
    }

    fn requests(&self) -> Vec<RecordedGatewayRequest> {
        self.requests.lock().expect("requests lock").clone()
    }
}

impl Drop for RecipeUpstream {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        let _ = std::net::TcpStream::connect(self.addr);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Installs the stand-in `recipe-vm` package over `package.install` using
/// `[[sandbox.program]]` pointing at `~/.codex/packages/standalone`, the
/// `claude-launch-hook-v1` handler with `strategy = "hook"`, `working`/`blocked`/
/// `idle` detect rules, a static `[[sandbox.file]]`, a `[[sandbox.first_run]]`
/// entry for `.claude.json`, and a gateway login rule for Anthropic.
#[expect(
    clippy::too_many_lines,
    reason = "embeds full runtime.toml and detect.toml fixtures for the stand-in package"
)]
async fn install_recipe_vm_package(
    local: &mut tokio_util::codec::Framed<tokio::net::UnixStream, tokio_util::codec::LinesCodec>,
    directory: &Path,
) {
    let runtime_toml = r#"schema = 1
id = "acme.runtime.recipe-vm"
version = "1.0.0"
runtime_api = 1
requires = ["sandbox-recipe-v1", "integration-claude-launch-hook-v1"]

[runtime]
id = "recipe-vm"
name = "Recipe VM Stand-In"
program = "recipe-vm"
args = []
detect_manifest = "detect.toml"

[input]
bracketed_paste = false
submit_delay_ms = 0
text_policy = "unrestricted"

[resume]
supported = true
reference_kind = "id"
args = ["--resume", "{reference}"]

[native_reference]
strategy = "hook"

[integration]
handler = "claude-launch-hook-v1"
hook_schema = "identity-subagent-v1"

[sandbox]
args = ["--standin-arg"]

[[sandbox.program]]
root = "~/.codex/packages/standalone"
exec = "codex"

[[sandbox.login]]
source = "gateway"
protocol = "anthropic"
base = "origin"
env = { ANTHROPIC_BASE_URL = "{base_url}", ANTHROPIC_AUTH_TOKEN = "{placeholder}" }

[[sandbox.file]]
path = ".recipe-vm/config.toml"
source = "sandbox/config.toml"

[[sandbox.first_run]]
file = ".claude.json"
keys = ["hasCompletedOnboarding", "theme", "nested", "count", "tooLong"]
"#;
    let detect_toml = r#"[[rules]]
id = "blocked_prompt"
state = "blocked"
priority = 200
region = "whole_recent"
any = [{ contains = "STATE:BLOCKED" }]

[[rules]]
id = "working_turn"
state = "working"
priority = 150
region = "whole_recent"
any = [{ contains = "STATE:WORKING" }]

[[rules]]
id = "idle_prompt"
state = "idle"
priority = 100
region = "whole_recent"
any = [{ contains = "READY" }]
"#;
    let archive_entries = vec![
        package::ArchiveEntry {
            path: "runtime.toml".to_owned(),
            executable: false,
            contents: runtime_toml.as_bytes().to_vec(),
        },
        package::ArchiveEntry {
            path: "detect.toml".to_owned(),
            executable: false,
            contents: detect_toml.as_bytes().to_vec(),
        },
        package::ArchiveEntry {
            path: "sandbox/config.toml".to_owned(),
            executable: false,
            contents: b"base_url = \"{base_url}\"\n".to_vec(),
        },
    ];
    let bytes =
        package::build_archive(&archive_entries, &package::Limits::DEFAULT).expect("archive");
    let digest = package::read_archive(&bytes, &package::Limits::DEFAULT)
        .expect("read archive")
        .digest()
        .clone();
    let archive_path = directory.join("recipe-vm.tar.zst");
    std::fs::write(&archive_path, &bytes).expect("write recipe archive");
    let installed: serde_json::Value = call(
        local,
        method::PACKAGE_INSTALL,
        json!({
            "archive_path": archive_path,
            "trust": { "kind": "explicit_digest", "digest": digest },
            "enable": true,
            "select": true,
            "dry_run": false,
            "accept_commands": true
        }),
    )
    .await;
    assert_eq!(installed["status"], "installed", "{installed:?}");
}

async fn save_anthropic_gateway_login(
    local: &mut tokio_util::codec::Framed<tokio::net::UnixStream, tokio_util::codec::LinesCodec>,
    name: &str,
    port: u16,
    secret: &str,
) {
    let bare_origin = format!("http://127.0.0.1:{port}");
    let propose_params = protocol::SandboxLoginAddParams {
        name: name.to_owned(),
        source: protocol::SandboxLoginSource::Gateway,
        protocol: Some(protocol::SandboxLoginProtocol::Anthropic),
        origin: Some(bare_origin.clone()),
        extra_paths: Vec::new(),
        auth: Some(protocol::SandboxLoginAuth::Bearer),
        models: Vec::new(),
        no_key: false,
        replace: false,
        secret: None,
        expect: None,
        accept_claude_terms_risk: false,
        from_package: None,
    };
    let proposed: protocol::SandboxLoginAddResult =
        call(local, method::SANDBOX_LOGIN_ADD, json!(propose_params)).await;
    let protocol::SandboxLoginAddResult::Proposed(proposal) = proposed else {
        panic!("expected proposal, got {proposed:?}");
    };
    assert_eq!(proposal.origin, bare_origin);
    let save_params = protocol::SandboxLoginAddParams {
        secret: Some(protocol::SandboxSecret::new(secret).expect("test secret")),
        expect: Some(proposal.digest),
        ..propose_params
    };
    let saved: protocol::SandboxLoginAddResult =
        call(local, method::SANDBOX_LOGIN_ADD, json!(save_params)).await;
    assert!(matches!(saved, protocol::SandboxLoginAddResult::Saved(_)));
}

/// Scans `instance_dir` (`guest-files.json`), `screen`, and `session_json` for
/// `secret`, with a positive control asserting the scanner catches a planted
/// copy.
fn assert_secret_absent_with_control(
    instance_dir: &Path,
    screen: &str,
    secret: &str,
    session_json: &str,
) {
    let contains_secret = |haystack: &str| haystack.contains(secret);
    assert!(
        contains_secret(&format!("control:{secret}")),
        "A5: positive control must detect planted secret"
    );
    assert!(!contains_secret(screen), "A5: secret leaked to screen");
    assert!(
        !contains_secret(session_json),
        "A5: secret leaked to session.inspect"
    );
    let guest_files = instance_dir.join(pohunek_sandbox::firecracker::GUEST_FILES_RECORD);
    assert!(
        guest_files.is_file(),
        "A5: guest-files.json must exist at {}",
        guest_files.display()
    );
    let body = std::fs::read_to_string(&guest_files).expect("read guest-files.json");
    assert!(
        !contains_secret(&body),
        "A5: secret leaked to guest-files.json"
    );
}

/// End-to-end Firecracker microVM scenario for Core 3 P3a (rows A1..A6, A10a,
/// A11, A12, A13, A14, A18, and E6) using a stand-in `sandbox-recipe-v1` agent
/// installed over RPC:
/// - **A1**: recipe env (`ANTHROPIC_BASE_URL`, placeholder token) and args reach
///   the guest; the first turn completes via the jailed login proxy.
/// - **A2**: a file written by the agent inside the guest workspace arrives via
///   `sandbox.take` (`outcome == created`, listed in `uncommitted`) and never
///   touches the host checkout.
/// - **A3**: a 401 from the upstream is surfaced cleanly to the guest agent.
/// - **A4**: `session.stop` + `session.resume` relaunches the agent from its
///   pinned program disk with `--resume <ref>`.
/// - **A5**: secret scan across screen, `session.inspect`, and an existing
///   `guest-files.json` passes with a positive control.
/// - **A6**: `working`, `blocked`, and `idle` state transitions are observed via
///   `session.inspect.activity`, and launch hook files exist under
///   `/run/pohunek/launch`.
/// - **A10a**: the real `agent-<digest>.ext4` program disk excludes `auth.json`
///   and `.env` inside and beside `~/.codex/packages/standalone`.
/// - **A11**: legacy hooks planted in host `~/.claude/settings.json` are
///   ignored; `/run/pohunek/launch/launch-input.claude-hooks.json` and reporter
///   scripts are injected cleanly.
/// - **A12/A13**: a primary guest `identity_report` over
///   `POHUNEK_WORKER_SOCKET_PATH` is recorded on stop; subsequent nested,
///   unsafe, and path-kind reports on resume never overwrite the first identity.
/// - **A14**: overwriting `.recipe-vm/config.toml` inside the guest is undone
///   by rewriting `guest-files.json` on resume, leaving the host untouched.
/// - **A18**: `session.inspect` reports `capabilities.fork == false` and
///   `attestation == channel`.
/// - **E6**: `first_run` `.claude.json` copies only allowed scalar keys on
///   create and is not rewritten on resume.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "runs the full A1..A6, A10a, A11..A14, A18, E6 recipe microVM lifecycle in one boot"
)]
async fn a_sandboxed_recipe_agent_runs_on_program_disk_and_rewrites_guest_files() {
    const LOGIN_NAME: &str = "recipe-gw";
    const TEST_SECRET: &str = "sk-recipe-vm-e2e-0123456789abcdef";
    const PRIMARY_REF: &str = "11111111-1111-4111-8111-111111111111";

    let Some(files) = machine_files() else {
        return;
    };
    let [kernel, rootfs, monitor, helper, guest, supervisor] = files;
    let upstream = RecipeUpstream::start();
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let worktrees = directory.path().join("worktrees");

    // Stage the stand-in recipe agent inside ~/.codex/packages/standalone along
    // with auth.json and .env (inside and sibling) for real A10a verification,
    // plus legacy host settings.json (A11) and .claude.json (E6).
    let home = directory.path().join("home");
    let codex_home = home.join(".codex");
    let standalone = codex_home.join("packages/standalone");
    let standin_script = r#"#!/bin/bash
set -u
echo "ENV_BASE=${ANTHROPIC_BASE_URL:-missing}"
echo "ENV_TOKEN=${ANTHROPIC_AUTH_TOKEN:-missing}"
echo "ARGS:$*"
if [ -f /run/pohunek/launch/launch-input.claude-hooks.json ] && [ -x /run/pohunek/launch/launch-input.claude-state.sh ] && [ -x /run/pohunek/launch/launch-input.claude-notify.sh ]; then
  echo "HOOKS:OK"
  if grep -q 'pohunek-agent-state.sh' /run/pohunek/launch/launch-input.claude-hooks.json /run/pohunek/launch/launch-input.claude-state.sh /run/pohunek/launch/launch-input.claude-notify.sh 2>/dev/null; then
    echo "A11:LEAK"
  else
    echo "A11:CLEAN"
  fi
else
  echo "HOOKS:MISSING"
fi
fr="$HOME/.claude.json"
if [ -f "$fr" ]; then
  echo "FIRSTRUN:$(tr -d '\n' < "$fr")"
  rm -f "$fr"
else
  echo "FIRSTRUN:MISSING"
fi
cfg="$HOME/.recipe-vm/config.toml"
if [ -f "$cfg" ]; then
  echo "CFG:$(tr -d '\n' < "$cfg")"
  printf 'TAMPERED=1\n' > "$cfg"
else
  echo "CFG:MISSING"
fi
if [ -e "$HOME/.codex/packages/standalone/auth.json" ] || [ -e "$HOME/.codex/packages/standalone/.env" ] || [ -e "$HOME/.codex/auth.json" ]; then
  echo "A10A:LEAK"
else
  echo "A10A:CLEAN"
fi
echo "READY"
while IFS= read -r line; do
  case "$line" in
    turn)
      printf 'guest-work\n' > guest-tool-output.txt
      body=$(curl -sS -m 15 -w '\nCODE:%{http_code}' -X POST "${ANTHROPIC_BASE_URL}/v1/messages" -H 'Content-Type: application/json' -d '{"model":"standin","messages":[]}')
      printf 'TURN:%s\n' "$body"
      ;;
    401)
      body=$(curl -sS -m 15 -w '\nCODE:%{http_code}' -X POST "${ANTHROPIC_BASE_URL}/v1/messages" -H 'Content-Type: application/json' -d '{"model":"trigger-401","messages":[]}')
      printf 'AUTH401:%s\n' "$body"
      ;;
    working)
      printf '\033[2J\033[HSTATE:WORKING\n'
      ;;
    blocked)
      printf '\033[2J\033[HSTATE:BLOCKED\n'
      ;;
    idle)
      printf '\033[2J\033[HREADY\n'
      ;;
    primary_ref)
      ok=$(python3 -I -c '
import datetime, json, os, socket
until = datetime.datetime.now(datetime.timezone.utc) + datetime.timedelta(seconds=30)
claim = {
    "type": "identity_report",
    "runtime_id": os.environ["POHUNEK_WORKER_INSTANCE_ID"],
    "provider": "recipe-vm",
    "pid": 1,
    "start_identity": 1,
    "sequence": 1,
    "expires_at": until.isoformat().replace("+00:00", "Z"),
    "reference_kind": "id",
    "native_reference": "11111111-1111-4111-8111-111111111111",
}
s = socket.socket(socket.AF_UNIX)
s.connect(os.environ["POHUNEK_WORKER_SOCKET_PATH"])
s.sendall((json.dumps(claim) + "\n").encode())
print(json.loads(s.makefile().readline()).get("ok"))
')
      echo "PRIMARY_REF_OK:$ok"
      ;;
    nested_and_bad_refs)
      python3 -I -c '
import datetime, json, os, socket
until = datetime.datetime.now(datetime.timezone.utc) + datetime.timedelta(seconds=30)
exp = until.isoformat().replace("+00:00", "Z")
seq = 1
def send(kind, ref):
    global seq
    claim = {
        "type": "identity_report",
        "runtime_id": os.environ["POHUNEK_WORKER_INSTANCE_ID"],
        "provider": "recipe-vm",
        "pid": 1,
        "start_identity": 1,
        "sequence": seq,
        "expires_at": exp,
        "reference_kind": kind,
        "native_reference": ref,
    }
    seq += 1
    s = socket.socket(socket.AF_UNIX)
    s.connect(os.environ["POHUNEK_WORKER_SOCKET_PATH"])
    s.sendall((json.dumps(claim) + "\n").encode())
    s.makefile().readline()
    s.close()
for kind, ref in [
    ("id", "22222222-2222-4222-8222-222222222222"),
    ("id", "../escape"),
    ("id", "/etc/passwd"),
    ("id", "a/b"),
    ("id", ".hidden"),
    ("id", ""),
    ("path", "/work/transcript.jsonl"),
]:
    send(kind, ref)
print("NESTED_REFS_DONE")
'
      ;;
    exit)
      exit 0
      ;;
  esac
done
"#;
    executable(&standalone.join("codex"), standin_script.as_bytes());
    write(&standalone.join("auth.json"), "{\"leak\":\"nested\"}");
    write(&standalone.join(".env"), "NESTED_SECRET=1\n");
    write(&codex_home.join("auth.json"), "{\"leak\":\"sibling\"}");
    let legacy_hook_cmd = format!(
        "sh '{}' session",
        home.join(".claude/hooks/pohunek-agent-state.sh").display()
    );
    write(
        &home.join(".claude/settings.json"),
        &json!({
            "hooks": {
                "SessionStart": [{
                    "hooks": [{
                        "type": "command",
                        "command": legacy_hook_cmd,
                    }]
                }]
            }
        })
        .to_string(),
    );
    let long_string = "a".repeat(80);
    write(
        &home.join(".claude.json"),
        &json!({
            "hasCompletedOnboarding": true,
            "theme": "dark",
            "oauthAccount": {"email": "secret@example.com"},
            "nested": {"x": 1},
            "count": 42,
            "tooLong": long_string,
        })
        .to_string(),
    );

    let servers = spawn_servers_configured("recipe-agent-vm", Some(""), |cfg| {
        cfg.worktree_root = Some(worktrees);
    })
    .await;
    let mut local = connect_unix(&servers.socket).await;
    servers
        .registry
        .enable_sandbox(config(directory.path(), supervisor, guest));
    set_up(
        &mut local,
        directory.path(),
        [&monitor, &helper, &rootfs, &kernel],
    )
    .await;
    install_recipe_vm_package(&mut local, directory.path()).await;
    save_anthropic_gateway_login(&mut local, LOGIN_NAME, upstream.addr.port(), TEST_SECRET).await;

    let repository = host_repository(directory.path());
    let created: SessionNewResult = call(
        &mut local,
        method::SESSION_NEW,
        json!({
            "agent": "recipe-vm",
            "cols": 120,
            "rows": 30,
            "sandbox": true,
            "sandbox_login": LOGIN_NAME,
            "repo": repository,
            "name": "recipe-vm-e2e",
            "skip_repo_hooks": true
        }),
    )
    .await;
    let session = created.session;

    // A1, A10a, A11, A14, E6 (create launch).
    let boot_screen = pohunek_test_support::wait::wait_until("recipe agent ready", || {
        read_screen(&servers.socket, &session.id, &["A10A:", "READY"])
    })
    .await;
    assert!(
        boot_screen.contains("ENV_BASE=http://127.0.0.1:15002"),
        "{boot_screen}"
    );
    assert!(
        boot_screen.contains("ENV_TOKEN=pohunek-proxy-placeholder"),
        "{boot_screen}"
    );
    assert!(boot_screen.contains("--standin-arg"), "{boot_screen}");
    assert!(
        boot_screen.contains("--settings /run/pohunek/launch/launch-input.claude-hooks.json"),
        "A11: launch args must load guest hook settings: {boot_screen}"
    );
    assert!(
        boot_screen.contains("HOOKS:OK") && boot_screen.contains("A11:CLEAN"),
        "A11: guest hooks must exist without legacy host hook: {boot_screen}"
    );
    let firstrun_line = boot_screen
        .lines()
        .find_map(|line| line.strip_prefix("FIRSTRUN:"))
        .expect("E6: FIRSTRUN line must appear on create");
    let firstrun_json: serde_json::Value =
        serde_json::from_str(firstrun_line.trim()).expect("E6: parse FIRSTRUN JSON");
    assert_eq!(
        firstrun_json,
        json!({"hasCompletedOnboarding": true, "theme": "dark"}),
        "E6: only allowed scalar keys may be copied on create"
    );
    assert!(
        boot_screen.contains("CFG:base_url = \"http://127.0.0.1:15002\""),
        "A14: initial config must be written: {boot_screen}"
    );
    assert!(
        boot_screen.contains("A10A:CLEAN"),
        "A10a: auth.json and .env must be excluded from the guest disk: {boot_screen}"
    );

    // A1 & A2: trigger a turn through the login proxy and write a guest file.
    let _: serde_json::Value = call(
        &mut local,
        method::SESSION_INPUT,
        json!({"session_id": session.id, "text": "turn"}),
    )
    .await;
    let turn_screen = pohunek_test_support::wait::wait_until("recipe turn complete", || {
        read_screen(&servers.socket, &session.id, &["recipe-ok", "CODE:200"])
    })
    .await;
    assert!(
        !repository.join("guest-tool-output.txt").exists(),
        "A2: guest tool output must not appear directly on the host checkout"
    );

    // A3: trigger a 401 from the upstream and confirm it surfaces cleanly.
    let _: serde_json::Value = call(
        &mut local,
        method::SESSION_INPUT,
        json!({"session_id": session.id, "text": "401"}),
    )
    .await;
    let err_screen = pohunek_test_support::wait::wait_until("recipe 401 surfaced", || {
        read_screen(
            &servers.socket,
            &session.id,
            &["standin-unauthorized", "CODE:401"],
        )
    })
    .await;
    let recorded = upstream.requests();
    assert_eq!(recorded.len(), 2, "{recorded:?}");
    assert_eq!(recorded[0].target, "/v1/messages");
    assert_eq!(
        recorded[0].authorization.as_deref(),
        Some(format!("Bearer {TEST_SECRET}").as_str())
    );

    // A12: emit primary identity_report over POHUNEK_WORKER_SOCKET_PATH.
    let _: serde_json::Value = call(
        &mut local,
        method::SESSION_INPUT,
        json!({"session_id": session.id, "text": "primary_ref"}),
    )
    .await;
    let _ref_screen = pohunek_test_support::wait::wait_until("primary identity report", || {
        read_screen(&servers.socket, &session.id, &["PRIMARY_REF_OK:True"])
    })
    .await;

    // A6: verify working, blocked, and idle activity transitions.
    for (cmd, expected_activity) in [
        ("working", protocol::AgentActivity::Working),
        ("blocked", protocol::AgentActivity::Blocked),
        ("idle", protocol::AgentActivity::Idle),
    ] {
        let _: serde_json::Value = call(
            &mut local,
            method::SESSION_INPUT,
            json!({"session_id": session.id, "text": cmd}),
        )
        .await;
        let socket = servers.socket.clone();
        let id = session.id.clone();
        pohunek_test_support::wait::wait_until(&format!("activity {cmd}"), || async {
            let mut client = connect_unix(&socket).await;
            let info: SessionInfo = call(&mut client, method::SESSION_INSPECT, json!(id)).await;
            (info.activity == Some(expected_activity)).then_some(info)
        })
        .await;
    }

    // A5 & A18: inspect session, verify fork disabled and secret absent.
    let inspected: SessionInfo = call(&mut local, method::SESSION_INSPECT, json!(session.id)).await;
    assert!(!inspected.capabilities.fork, "A18: fork must stay false");
    assert_eq!(
        inspected
            .sandbox
            .as_ref()
            .expect("sandbox metadata")
            .attestation,
        protocol::SandboxAttestation::Channel
    );
    let instance_dir = directory
        .path()
        .join("sandbox/state/instances")
        .join(&session.id.0);
    assert_secret_absent_with_control(
        &instance_dir,
        &format!("{turn_screen}\n{err_screen}"),
        TEST_SECRET,
        &serde_json::to_string(&inspected).expect("serialize session"),
    );

    // Stop so the daemon imports the primary guest identity_report (A12).
    let _: serde_json::Value = call(&mut local, method::SESSION_STOP, json!(session.id)).await;
    let stopped: SessionInfo = call(&mut local, method::SESSION_INSPECT, json!(session.id)).await;
    assert_eq!(
        stopped.native_session_id.as_deref(),
        Some(PRIMARY_REF),
        "A12: primary guest identity report must be recorded on stop"
    );

    // A4, A11, A14 & E6: resume; recipe config and hooks must be rewritten,
    // first_run must NOT be rewritten, and args must carry --resume <ref>.
    let _: serde_json::Value = call(&mut local, method::SESSION_RESUME, json!(session.id)).await;
    let expected_resume_arg = format!("--resume {PRIMARY_REF}");
    let resume_needles = [
        expected_resume_arg.as_str(),
        "--settings /run/pohunek/launch/launch-input.claude-hooks.json",
        "HOOKS:OK",
        "A11:CLEAN",
        "FIRSTRUN:MISSING",
        "CFG:base_url = \"http://127.0.0.1:15002\"",
        "A10A:CLEAN",
        "READY",
    ];
    let _resumed_screen = pohunek_test_support::wait::wait_until("recipe resumed", || {
        read_screen(&servers.socket, &session.id, &resume_needles)
    })
    .await;
    assert!(
        !home.join(".recipe-vm").exists(),
        "A14: host home must remain untouched"
    );

    // A12 & A13: emit nested, unsafe, and path-kind identity_reports on resume.
    let _: serde_json::Value = call(
        &mut local,
        method::SESSION_INPUT,
        json!({"session_id": session.id, "text": "nested_and_bad_refs"}),
    )
    .await;
    let _nested_screen = pohunek_test_support::wait::wait_until("nested refs sent", || {
        read_screen(&servers.socket, &session.id, &["NESTED_REFS_DONE"])
    })
    .await;

    // Stop so guest exports uncommitted changes and daemon re-checks identity.
    let _: serde_json::Value = call(&mut local, method::SESSION_STOP, json!(session.id)).await;
    let after_nested: SessionInfo =
        call(&mut local, method::SESSION_INSPECT, json!(session.id)).await;
    assert_eq!(
        after_nested.native_session_id.as_deref(),
        Some(PRIMARY_REF),
        "A12/A13: nested, unsafe, and path-kind reports must not overwrite first identity"
    );

    // A2: verify sandbox.take creates the branch carrying guest-tool-output.txt.
    let taken: protocol::SandboxTakeResult = call(
        &mut local,
        method::SANDBOX_TAKE,
        json!({"session_id": session.id, "uncommitted": true}),
    )
    .await;
    assert_eq!(
        taken.outcome,
        protocol::SandboxTakeOutcome::Created,
        "A2: sandbox.take should create the branch: {taken:?}"
    );
    assert!(
        taken
            .uncommitted
            .names
            .iter()
            .any(|entry| entry.name == "guest-tool-output.txt"),
        "A2: guest-tool-output.txt must be present in taken uncommitted files: {taken:?}"
    );
    let _: serde_json::Value = call(
        &mut local,
        method::SESSION_REMOVE_DISCARDING_WORK,
        json!({"session_id": session.id}),
    )
    .await;
}

/// End-to-end Firecracker microVM scenario covering the P3b recipe extensions:
/// - `[[sandbox.login]].args` renders `{model}` and delivers the per-login
///   launch arguments to the guest process.
/// - `[[sandbox.file]].protocol` emits only the matching protocol's static
///   guest file (the other protocol's file stays absent).
/// - Guest `identity_report` using monotonic `time.monotonic_ns()` sequences
///   and newline-bounded 4 KiB socket reads (matching `_pohunek_reporter.py`)
///   is accepted by the worker and survives stop/resume.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "runs the P3b login.args, protocol-scoped file, and monotonic identity report VM scenario in one boot"
)]
async fn a_sandboxed_recipe_supports_login_args_protocol_files_and_monotonic_hook_report() {
    const LOGIN_NAME: &str = "p3b-chat-gw";
    const TEST_SECRET: &str = "sk-p3b-vm-e2e-0123456789abcdef";
    const MODEL_NAME: &str = "p3b-test-model";
    const PRIMARY_REF: &str = "33333333-3333-4333-8333-333333333333";

    let Some(files) = machine_files() else {
        return;
    };
    let [kernel, rootfs, monitor, helper, guest, supervisor] = files;
    let upstream = RecipeUpstream::start();
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let worktrees = directory.path().join("worktrees");

    let home = directory.path().join("home");
    let standalone = home.join(".codex/packages/standalone");
    let standin_script = r#"#!/bin/bash
set -u
echo "ARGS:$*"
if [ -f "$HOME/.p3b-vm/chat.yaml" ]; then
  echo "CHAT_CFG:$(tr -d '\n' < "$HOME/.p3b-vm/chat.yaml")"
else
  echo "CHAT_CFG:MISSING"
fi
if [ -e "$HOME/.p3b-vm/responses.yaml" ]; then
  echo "RESP_CFG:LEAK"
else
  echo "RESP_CFG:ABSENT"
fi
echo "READY"
while IFS= read -r line; do
  case "$line" in
    report_ref)
      ok=$(python3 -I -c '
import datetime, json, os, socket, time
until = datetime.datetime.now(datetime.timezone.utc) + datetime.timedelta(seconds=30)
seq = 0
def send(payload):
    global seq
    seq = max(seq + 1, time.monotonic_ns())
    payload["sequence"] = seq
    s = socket.socket(socket.AF_UNIX)
    s.settimeout(1.0)
    s.connect(os.environ["POHUNEK_WORKER_SOCKET_PATH"])
    s.sendall((json.dumps(payload) + "\n").encode("utf-8"))
    buf = bytearray()
    while len(buf) < 4096:
        chunk = s.recv(4096 - len(buf))
        if not chunk:
            break
        buf.extend(chunk)
        if b"\n" in chunk:
            break
    s.close()
    return json.loads(bytes(buf).split(b"\n", 1)[0]).get("ok")
ok = send({
    "type": "identity_report",
    "runtime_id": os.environ["POHUNEK_WORKER_INSTANCE_ID"],
    "provider": "p3b-vm",
    "pid": 1,
    "start_identity": 1,
    "expires_at": until.isoformat().replace("+00:00", "Z"),
    "reference_kind": "id",
    "native_reference": "33333333-3333-4333-8333-333333333333",
})
print(ok)
')
      echo "REF_OK:$ok"
      ;;
    exit)
      exit 0
      ;;
  esac
done
"#;
    executable(&standalone.join("codex"), standin_script.as_bytes());

    let servers = spawn_servers_configured("p3b-recipe-vm", Some(""), |cfg| {
        cfg.worktree_root = Some(worktrees);
    })
    .await;
    let mut local = connect_unix(&servers.socket).await;
    servers
        .registry
        .enable_sandbox(config(directory.path(), supervisor, guest));
    set_up(
        &mut local,
        directory.path(),
        [&monitor, &helper, &rootfs, &kernel],
    )
    .await;

    let runtime_toml = r#"schema = 1
id = "acme.runtime.p3b-vm"
version = "1.0.0"
runtime_api = 1
requires = ["sandbox-recipe-v1"]

[runtime]
id = "p3b-vm"
name = "P3b VM Stand-In"
program = "p3b-vm"
args = []
detect_manifest = "detect.toml"

[input]
bracketed_paste = false
submit_delay_ms = 0
text_policy = "unrestricted"

[resume]
supported = true
reference_kind = "id"
args = ["--resume", "{reference}"]

[native_reference]
strategy = "hook"

[integration]
handler = "hermes-hook-v1"
hook_schema = "identity-v1"

[sandbox]
args = []

[[sandbox.program]]
root = "~/.codex/packages/standalone"
exec = "codex"

[[sandbox.login]]
source = "gateway"
protocol = "chat"
base = "api"
args = ["--provider", "pohunek-chat", "--model", "{model}"]
env = { OPENAI_API_KEY = "{placeholder}", OPENAI_BASE_URL = "{base_url}" }

[[sandbox.login]]
source = "gateway"
protocol = "responses"
base = "api"
args = ["--provider", "pohunek-responses", "--model", "{model}"]
env = { OPENAI_API_KEY = "{placeholder}", OPENAI_BASE_URL = "{base_url}" }

[[sandbox.file]]
path = ".p3b-vm/chat.yaml"
source = "sandbox/chat.yaml"
protocol = "chat"

[[sandbox.file]]
path = ".p3b-vm/responses.yaml"
source = "sandbox/responses.yaml"
protocol = "responses"
"#;
    let detect_toml = r#"[[rules]]
id = "idle_prompt"
state = "idle"
priority = 100
region = "whole_recent"
any = [{ contains = "READY" }]
"#;
    let archive_entries = vec![
        package::ArchiveEntry {
            path: "runtime.toml".to_owned(),
            executable: false,
            contents: runtime_toml.as_bytes().to_vec(),
        },
        package::ArchiveEntry {
            path: "detect.toml".to_owned(),
            executable: false,
            contents: detect_toml.as_bytes().to_vec(),
        },
        package::ArchiveEntry {
            path: "sandbox/chat.yaml".to_owned(),
            executable: false,
            contents: b"model: \"{model}\"\n".to_vec(),
        },
        package::ArchiveEntry {
            path: "sandbox/responses.yaml".to_owned(),
            executable: false,
            contents: b"mode: responses\n".to_vec(),
        },
    ];
    let bytes =
        package::build_archive(&archive_entries, &package::Limits::DEFAULT).expect("archive");
    let digest = package::read_archive(&bytes, &package::Limits::DEFAULT)
        .expect("read archive")
        .digest()
        .clone();
    let archive_path = directory.path().join("p3b-vm.tar.zst");
    std::fs::write(&archive_path, &bytes).expect("write p3b-vm archive");
    let installed: serde_json::Value = call(
        &mut local,
        method::PACKAGE_INSTALL,
        json!({
            "archive_path": archive_path,
            "trust": { "kind": "explicit_digest", "digest": digest },
            "enable": true,
            "select": true,
            "dry_run": false,
            "accept_commands": true
        }),
    )
    .await;
    assert_eq!(installed["status"], "installed", "{installed:?}");

    let bare_origin = format!("http://127.0.0.1:{}", upstream.addr.port());
    let propose_params = protocol::SandboxLoginAddParams {
        name: LOGIN_NAME.to_owned(),
        source: protocol::SandboxLoginSource::Gateway,
        protocol: Some(protocol::SandboxLoginProtocol::OpenaiChat),
        origin: Some(bare_origin),
        extra_paths: Vec::new(),
        auth: Some(protocol::SandboxLoginAuth::Bearer),
        models: vec![MODEL_NAME.to_owned()],
        no_key: false,
        replace: false,
        secret: None,
        expect: None,
        accept_claude_terms_risk: false,
        from_package: None,
    };
    let proposed: protocol::SandboxLoginAddResult =
        call(&mut local, method::SANDBOX_LOGIN_ADD, json!(propose_params)).await;
    let protocol::SandboxLoginAddResult::Proposed(proposal) = proposed else {
        panic!("expected proposal, got {proposed:?}");
    };
    let saved: protocol::SandboxLoginAddResult = call(
        &mut local,
        method::SANDBOX_LOGIN_ADD,
        json!(protocol::SandboxLoginAddParams {
            secret: Some(protocol::SandboxSecret::new(TEST_SECRET).expect("test secret")),
            expect: Some(proposal.digest),
            ..propose_params
        }),
    )
    .await;
    assert!(matches!(saved, protocol::SandboxLoginAddResult::Saved(_)));

    let repository = host_repository(directory.path());
    let created: SessionNewResult = call(
        &mut local,
        method::SESSION_NEW,
        json!({
            "agent": "p3b-vm",
            "cols": 120,
            "rows": 30,
            "sandbox": true,
            "sandbox_login": LOGIN_NAME,
            "repo": repository,
            "name": "p3b-vm-e2e",
            "skip_repo_hooks": true
        }),
    )
    .await;
    let session = created.session;

    let boot_screen = pohunek_test_support::wait::wait_until("p3b agent ready", || {
        read_screen(&servers.socket, &session.id, &["RESP_CFG:", "READY"])
    })
    .await;
    assert!(
        boot_screen.contains(&format!("--provider pohunek-chat --model {MODEL_NAME}")),
        "login.args must render and pass --provider and --model: {boot_screen}"
    );
    assert!(
        boot_screen.contains(&format!("CHAT_CFG:model: \"{MODEL_NAME}\"")),
        "chat-scoped file must be rendered and emitted: {boot_screen}"
    );
    assert!(
        boot_screen.contains("RESP_CFG:ABSENT"),
        "responses-scoped file must NOT be emitted for chat login: {boot_screen}"
    );

    let _: serde_json::Value = call(
        &mut local,
        method::SESSION_INPUT,
        json!({"session_id": session.id, "text": "report_ref"}),
    )
    .await;
    let _ref_screen = pohunek_test_support::wait::wait_until("monotonic ref accepted", || {
        read_screen(&servers.socket, &session.id, &["REF_OK:True"])
    })
    .await;

    let _: serde_json::Value = call(&mut local, method::SESSION_STOP, json!(session.id)).await;
    let stopped: SessionInfo = call(&mut local, method::SESSION_INSPECT, json!(session.id)).await;
    assert_eq!(
        stopped.native_session_id.as_deref(),
        Some(PRIMARY_REF),
        "monotonic identity_report must survive stop"
    );

    let _: serde_json::Value = call(
        &mut local,
        method::SESSION_REMOVE_DISCARDING_WORK,
        json!({"session_id": session.id}),
    )
    .await;
}
