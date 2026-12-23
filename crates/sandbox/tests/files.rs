//! What the provider accepts of the host's files and settings.

use std::fmt::Write as _;

#[cfg(target_os = "linux")]
use pohunek_sandbox::firecracker::{Firecracker, Images};
use pohunek_sandbox::{jail_refusal, verify, Artifact, Digest, SandboxError};
use sha2::{Digest as _, Sha256};

/// The digest of `content`.
pub(crate) fn digest(content: &[u8]) -> Digest {
    let hexadecimal = Sha256::digest(content)
        .iter()
        .fold(String::new(), |mut text, byte| {
            write!(text, "{byte:02x}").expect("write to a string");
            text
        });
    Digest::new(hexadecimal).expect("a SHA-256")
}

#[test]
fn a_file_with_another_content_is_refused_with_or_without_its_stamp() {
    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let path = directory.path().join("image");
    std::fs::write(&path, "released").expect("write");
    let artifact = Artifact {
        path: path.clone(),
        sha256: digest(b"released"),
    };
    let (_, stamp) = verify(&artifact, None).expect("the released content");
    let (_, again) = verify(&artifact, Some(&stamp)).expect("the unchanged file");
    assert_eq!(stamp, again);

    // The same size and place, so only the content and times differ.
    std::fs::write(&path, "tampered").expect("rewrite");
    for recorded in [None, Some(&stamp)] {
        let refused = verify(&artifact, recorded).expect_err("another content");
        assert!(
            matches!(refused, SandboxError::Unavailable { .. }),
            "{refused}"
        );
    }

    std::fs::remove_file(&path).expect("remove");
    std::os::unix::fs::symlink("/etc/hostname", &path).expect("link");
    verify(&artifact, Some(&stamp)).expect_err("a link is not followed");
}

/// A seed that has no room is refused before it is written, and one that
/// cannot be written says why.
#[cfg(target_os = "linux")]
#[test]
fn a_seed_that_cannot_be_written_says_why() {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = pohunek_test_support::tempdir().expect("fixture directory");
    let unused = Artifact {
        path: directory.path().join("unused"),
        sha256: digest(b""),
    };
    let provider = Firecracker {
        state_directory: directory.path().join("state"),
        supervisor: directory.path().join("unused"),
        images: Images {
            monitor: unused.clone(),
            template_helper: unused.clone(),
            kernel: unused.clone(),
            initrd: unused.clone(),
            root_disk: unused,
        },
    };
    let disk = directory.path().join("seed.ext4");

    let huge = directory.path().join("huge");
    std::fs::create_dir(&huge).expect("create");
    // Sparse: it counts as more than any disk here holds and takes no room.
    std::fs::File::create(huge.join("pack"))
        .and_then(|file| file.set_len(1 << 45))
        .expect("make a large file");
    let Err(SandboxError::Unavailable { what, remedy }) = provider.seed(&huge, &disk) else {
        panic!("a seed without room is refused as unavailable");
    };
    assert!(what.contains("MiB free"), "{what}");
    assert!(remedy.contains("free space"), "{remedy}");

    let unreadable = directory.path().join("unreadable");
    std::fs::create_dir(&unreadable).expect("create");
    let file = unreadable.join("object");
    std::fs::write(&file, "content").expect("write");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000))
        .expect("make it unreadable");
    let Err(SandboxError::Unavailable { what, .. }) = provider.seed(&unreadable, &disk) else {
        panic!("a seed mke2fs cannot write is refused as unavailable");
    };
    assert!(what.contains("Permission denied"), "{what}");
    assert!(!disk.exists(), "no half disk is left");
}

#[test]
fn a_refused_user_namespace_names_the_restriction_and_its_remedy() {
    let root = pohunek_test_support::tempdir().expect("fake root");
    let sysctls = root.path().join("proc/sys/kernel");
    std::fs::create_dir_all(&sysctls).expect("create");
    let switch = sysctls.join("apparmor_restrict_unprivileged_userns");
    let failure = "setting up uid map: Permission denied";

    std::fs::write(&switch, "1\n").expect("restricted");
    let (what, remedy) = jail_refusal(root.path(), failure);
    assert!(
        what.contains("apparmor_restrict_unprivileged_userns=1"),
        "{what}"
    );
    assert!(what.contains(failure), "{what}");
    assert!(
        remedy.contains("userns,") && remedy.contains("apparmor_parser"),
        "{remedy}"
    );
    assert!(!remedy.contains("=0"), "the restriction stays on: {remedy}");

    std::fs::write(&switch, "0\n").expect("unrestricted");
    let (what, remedy) = jail_refusal(root.path(), failure);
    assert!(
        !what.contains("AppArmor") && what.contains(failure),
        "{what}"
    );
    assert!(!remedy.contains("apparmor"), "{remedy}");
}
