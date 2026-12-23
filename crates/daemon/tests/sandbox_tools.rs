//! What a sandboxed session sees of the owner's tool folders and of
//! `[sandbox] read`, looked at from inside its machine.
//!
//! The scenarios need KVM and the `POHUNEK_SANDBOX_*` files of the machine
//! scenarios, and say when they were skipped. Every file they read is made up
//! by the scenario itself.

// Rust guideline compliant 2026-12-23

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::path::{Path, PathBuf};

use protocol::{method, SessionNewResult, SessionWarningKind};
use serde_json::json;

use crate::package_methods::{call, connect_unix, spawn_servers_configured};
use crate::sandbox_setup::{config, host_repository, machine_files, read_screen, set_up};

/// What a file holds that must not reach a guest.
const WITHHELD: &str = "withheld-marker";
/// What a file beside it holds, which must arrive.
const ARRIVES: &str = "arriving-marker";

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
];

/// Files of the same folders that are part of the tools.
const TOOL_FILES: &[&str] = &[
    ".cargo/bin/control",
    ".cargo/registry/control",
    ".nvm/versions/node/v1.0.0/etc/control",
    ".nvm/versions/node/v0.9.0/etc/control",
    ".bun/install/global/control",
    ".local/share/uv/tools/ruff/control",
    ".local/share/mise/installs/node/22.0.0/etc/control",
    ".local/share/mise/installs/pipx-black/1.0.0/black/control",
    ".local/share/mise/installs/pipx-black/1.0.0/venvs/black/control",
];

fn write(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().expect("a file has a folder")).expect("create a folder");
    std::fs::write(path, content).expect("write a file");
}

/// A session on a daemon whose `[sandbox] read` is `read`, which ran `script`
/// until it showed every one of `wanted`. Returns the warnings of the create
/// about what was left out.
async fn session_reading(
    name: &str,
    directory: &Path,
    read: Vec<PathBuf>,
    files: &[PathBuf; 6],
    script: &str,
    wanted: &[&str],
) -> Vec<String> {
    let [kernel, rootfs, monitor, helper, guest, supervisor] = files;
    let worktrees = directory.join("worktrees");
    let servers = spawn_servers_configured(name, Some(""), |config| {
        config.worktree_root = Some(worktrees);
    })
    .await;
    let mut local = connect_unix(&servers.socket).await;
    let mut host = config(directory, supervisor.clone(), guest.clone());
    host.read = read;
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
    session
        .warnings
        .iter()
        .filter(|warning| warning.kind == SessionWarningKind::SandboxToolLeftOut)
        .map(|warning| warning.message.clone())
        .collect()
}

/// No file at a place a credential can be reaches the guest, also when
/// `[sandbox] read` names the folder around it and when a tool's folder is a
/// link to another place.
#[tokio::test]
async fn no_credential_place_of_a_tool_folder_reaches_the_guest() {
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
    let read = [
        ".cargo",
        ".nvm",
        ".bun",
        ".local/share/uv",
        ".local/share/mise",
        ".config/mise",
    ]
    .map(|folder| home.join(folder))
    .to_vec();

    let marker = |text: &str| {
        let (first, rest) = text.split_at(4);
        // Split, so that the typed command does not read as its answer.
        format!("{first}\"\"{rest}")
    };
    let script = format!(
        "cd $HOME; echo withheld:$(grep -rl {} $HOME/.. 2>/dev/null | wc -l); \
         for f in {}; do grep -q {} $f || echo missing:$f; done; echo look\"\"ed",
        marker(WITHHELD),
        TOOL_FILES.join(" "),
        marker(ARRIVES),
    );
    let _notes = session_reading(
        "credentials",
        directory.path(),
        read,
        &files,
        &script,
        &["withheld:0\n"],
    )
    .await;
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
    let read = vec![
        home.join(".cargo/registry"),
        shared.join("big"),
        shared.join("locked"),
        shared.join("good"),
    ];
    let script = format!(
        "cat $HOME/.cargo/bin/tool; echo; cat $HOME/.cargo/registry/crate; echo; \
         cat {shared}/good/note; echo; echo look\"\"ed",
        shared = shared.display(),
    );
    let notes = session_reading(
        "added",
        directory.path(),
        read,
        &files,
        &script,
        &["\ntool-arrived", "\nregistry-arrived", "\ngood-arrived"],
    )
    .await;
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
}
