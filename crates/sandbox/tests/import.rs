//! What the import jail takes in, and everything it refuses.
//!
//! The transfers are made with the host's git, as a guest would, and then
//! bent. A host that cannot make an unprivileged user namespace skips these
//! scenarios and says so; `POHUNEK_SANDBOX_E2E=1` turns the skip into a
//! failure.

// Rust guideline compliant 2026-12-23

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use flate2::write::ZlibEncoder;
use flate2::Compression;
use pohunek_sandbox::import::{import, Answer, Header, Request, Verdict, COMMITS, SNAPSHOT};
use pohunek_sandbox::jail::Bubblewrap;

/// Turns a skipped scenario into a failure.
const REQUIRE: &str = "POHUNEK_SANDBOX_E2E";

/// One session: the owner's history, its seed and the guest's repository.
struct Session {
    directory: tempfile::TempDir,
    base: String,
}

impl Session {
    /// A session over a repository with one commit, or `None` on a host that
    /// cannot jail.
    fn new() -> Option<Self> {
        if let Err(error) = Bubblewrap::discover() {
            assert!(
                std::env::var_os(REQUIRE).is_none(),
                "this host must run the import scenarios: {error}"
            );
            eprintln!("SKIPPED, this host cannot jail a process: {error}");
            return None;
        }
        let directory = pohunek_test_support::tempdir().expect("fixture directory");
        let at = directory.path();
        git(at, &["init", "-q", "-b", "main", "guest"]);
        std::fs::write(at.join("guest/kept"), "from the host\n").expect("write a file");
        git(&at.join("guest"), &["add", "kept"]);
        git(&at.join("guest"), &["commit", "-q", "-m", "base"]);
        let base = git(&at.join("guest"), &["rev-parse", "HEAD"]);
        git(
            at,
            &["clone", "-q", "--bare", "--template=", "guest", "seed"],
        );
        for part in ["spool", "packs"] {
            std::fs::create_dir(at.join(part)).expect("create a directory");
        }
        Some(Self { directory, base })
    }

    fn spool_directory(&self) -> PathBuf {
        self.directory.path().join("spool")
    }

    fn guest(&self) -> PathBuf {
        self.directory.path().join("guest")
    }

    /// The pack of what `tip` adds to `excluded`.
    fn pack(&self, tip: &str, excluded: &str) -> Vec<u8> {
        let revisions = format!("{tip}\n^{excluded}\n");
        piped(
            &self.guest(),
            &["pack-objects", "--revs", "--stdout", "-q"],
            revisions.as_bytes(),
        )
    }

    /// Spools the transfer `name` of `tip` with `pack`.
    fn spool(&self, name: &str, header: &Header, pack: &[u8]) {
        let mut content = Vec::new();
        header.write(&mut content).expect("write the header");
        content.extend_from_slice(pack);
        std::fs::write(self.spool_directory().join(name), content).expect("spool a transfer");
    }

    fn spool_commits(&self, tip: &str, pack: &[u8]) {
        self.spool(COMMITS, &header(tip), pack);
    }

    fn import(&self) -> Answer {
        let at = self.directory.path();
        import(&Request {
            program: Path::new(env!("CARGO_BIN_EXE_pohunek-sandbox")),
            spool: &self.spool_directory(),
            output: &at.join("out"),
            seed: &at.join("seed"),
            packs: &at.join("packs"),
            base: &self.base,
            known: &[],
        })
        .expect("run the import")
    }

    /// Why the commits of the spool are refused; nothing may have moved.
    fn refusal(&self) -> String {
        let answer = self.import();
        let packs = std::fs::read_dir(self.directory.path().join("packs"))
            .expect("read the packs")
            .count();
        assert_eq!(packs, 0, "{answer:?}");
        match answer.commits {
            Verdict::Refused { reason } => reason,
            other => panic!("not refused: {other:?}"),
        }
    }

    /// A commit on the base whose tree holds `entries` as they are written.
    fn commit_of_tree(&self, entries: &[(&str, &str, &str)]) -> String {
        let mut tree = Vec::new();
        for (mode, name, object) in entries {
            tree.extend_from_slice(format!("{mode} {name}\0").as_bytes());
            tree.extend(unhex(object));
        }
        let guest = self.guest();
        let tree = text(piped(
            &guest,
            &["hash-object", "-t", "tree", "-w", "--literally", "--stdin"],
            &tree,
        ));
        git(
            &guest,
            &["commit-tree", &tree, "-p", &self.base, "-m", "bent"],
        )
    }

    fn blob(&self) -> String {
        git(&self.guest(), &["rev-parse", "HEAD:kept"])
    }
}

fn header(tip: &str) -> Header {
    Header {
        tip: Some(tip.to_owned()),
        ..Header::default()
    }
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).expect("hex"))
        .collect()
}

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).expect("text").trim().to_owned()
}

fn command(directory: &Path, arguments: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(directory)
        .args([
            "-c",
            "user.name=Guest",
            "-c",
            "user.email=guest@example.invalid",
        ])
        .args(arguments)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null");
    command
}

fn git(directory: &Path, arguments: &[&str]) -> String {
    let output = command(directory, arguments).output().expect("run git");
    assert!(output.status.success(), "{arguments:?}: {output:?}");
    text(output.stdout)
}

fn piped(directory: &Path, arguments: &[&str], input: &[u8]) -> Vec<u8> {
    let mut child = command(directory, arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("run git");
    child
        .stdin
        .take()
        .expect("a pipe")
        .write_all(input)
        .expect("write to git");
    let output = child.wait_with_output().expect("git ends");
    assert!(output.status.success(), "{arguments:?}");
    output.stdout
}

/// A pack of one entry written by hand: its type, the size it claims, the
/// bytes it names its base with, and its content.
fn hand_pack(kind: u8, size: u64, base: &[u8], content: &[u8]) -> Vec<u8> {
    let mut pack = b"PACK\0\0\0\x02\0\0\0\x01".to_vec();
    let mut rest = size >> 4;
    let low = u8::try_from(size & 0x0f).expect("four bits");
    pack.push((kind << 4) | low | if rest > 0 { 0x80 } else { 0 });
    while rest > 0 {
        let byte = u8::try_from(rest & 0x7f).expect("seven bits");
        rest >>= 7;
        pack.push(byte | if rest > 0 { 0x80 } else { 0 });
    }
    pack.extend_from_slice(base);
    let mut compressed = ZlibEncoder::new(&mut pack, Compression::default());
    compressed.write_all(content).expect("compress");
    compressed.finish().expect("compress");
    pack.extend_from_slice(&[0; 20]);
    pack
}

#[test]
fn accepted_commits_and_snapshot_become_new_packs() {
    let Some(session) = Session::new() else {
        return;
    };
    let guest = session.guest();
    std::fs::write(guest.join("made"), "inside\n").expect("write a file");
    git(&guest, &["add", "made"]);
    git(&guest, &["commit", "-q", "-m", "inside"]);
    let head = git(&guest, &["rev-parse", "HEAD"]);
    std::fs::write(guest.join("kept"), "changed\n").expect("change a file");
    git(&guest, &["add", "kept"]);
    let tree = git(&guest, &["write-tree"]);
    let snapshot = git(
        &guest,
        &["commit-tree", &tree, "-p", &head, "-m", "snapshot"],
    );
    session.spool_commits(&head, &session.pack(&head, &session.base));
    session.spool(
        SNAPSHOT,
        &Header {
            left_out: vec!["6465702f78".to_owned()],
            ..header(&snapshot)
        },
        &session.pack(&snapshot, &head),
    );
    // What lies beside the transfers is not read.
    std::fs::write(
        session.spool_directory().join("config"),
        "[core]\n\tfsmonitor = /bin/false\n",
    )
    .expect("write a file");

    let answer = session.import();

    let packs = session.directory.path().join("packs");
    for (verdict, wanted) in [(&answer.commits, &head), (&answer.snapshot, &snapshot)] {
        let Verdict::Accepted { tip, pack } = verdict else {
            panic!("not accepted: {answer:?}");
        };
        assert_eq!(tip, wanted);
        assert!(packs.join(format!("{pack}.pack")).is_file());
        assert!(packs.join(format!("{pack}.idx")).is_file());
    }
    assert_eq!(answer.left_out, ["6465702f78"]);
}

#[test]
fn nothing_new_and_no_snapshot_are_said_as_they_are() {
    let Some(session) = Session::new() else {
        return;
    };
    session.spool(COMMITS, &Header::default(), &[]);
    session.spool(
        SNAPSHOT,
        &Header {
            failure: Some("the disk is full".to_owned()),
            ..Header::default()
        },
        &[],
    );
    let answer = session.import();
    assert_eq!(answer.commits, Verdict::Unchanged);
    assert_eq!(
        answer.snapshot,
        Verdict::Failed {
            reason: "the disk is full".to_owned()
        }
    );
}

#[test]
fn a_pack_that_unpacks_beyond_the_limit_is_refused_by_its_sizes() {
    let Some(session) = Session::new() else {
        return;
    };
    let tip = "1".repeat(40);
    // A blob that claims 98 GiB.
    session.spool_commits(&tip, &hand_pack(3, 98 << 30, &[], b"small"));
    assert!(session.refusal().contains("unpacked"));
    // A delta that makes 98 GiB of a small base.
    let mut delta = vec![5];
    let mut size: u64 = 98 << 30;
    while size > 0 {
        let byte = u8::try_from(size & 0x7f).expect("seven bits");
        size >>= 7;
        delta.push(byte | if size > 0 { 0x80 } else { 0 });
    }
    let length = u64::try_from(delta.len()).expect("a length");
    let base = unhex(&session.blob());
    session.spool_commits(&tip, &hand_pack(7, length, &base, &delta));
    assert!(session.refusal().contains("unpacked"));
}

#[test]
fn what_is_no_whole_pack_is_refused() {
    let Some(session) = Session::new() else {
        return;
    };
    let guest = session.guest();
    git(&guest, &["commit", "-q", "--allow-empty", "-m", "inside"]);
    let head = git(&guest, &["rev-parse", "HEAD"]);
    let whole = session.pack(&head, &session.base);
    for bent in [
        b"not a pack at all".to_vec(),
        whole[..whole.len() - 7].to_vec(),
        [whole.clone(), b"more".to_vec()].concat(),
    ] {
        session.spool_commits(&head, &bent);
        session.refusal();
    }
    let spool = session.spool_directory().join(COMMITS);
    std::fs::write(&spool, "no header\n").expect("write garbage");
    assert!(session.refusal().contains("not an export"));
}

#[test]
fn a_missing_object_and_a_tip_that_is_no_commit_are_refused() {
    let Some(session) = Session::new() else {
        return;
    };
    let guest = session.guest();
    std::fs::write(guest.join("made"), "inside\n").expect("write a file");
    git(&guest, &["add", "made"]);
    git(&guest, &["commit", "-q", "-m", "inside"]);
    let head = git(&guest, &["rev-parse", "HEAD"]);
    // The commit without its tree and blob.
    let alone = piped(
        &guest,
        &["pack-objects", "--stdout", "-q"],
        format!("{head}\n").as_bytes(),
    );
    session.spool_commits(&head, &alone);
    session.refusal();

    let blob = git(&guest, &["rev-parse", "HEAD:made"]);
    let only = piped(
        &guest,
        &["pack-objects", "--stdout", "-q"],
        format!("{blob}\n").as_bytes(),
    );
    session.spool_commits(&blob, &only);
    assert!(session.refusal().contains("no commit"));
}

#[test]
fn a_tree_another_system_may_misread_is_refused() {
    let Some(session) = Session::new() else {
        return;
    };
    let blob = session.blob();
    let tree = git(&session.guest(), &["rev-parse", "HEAD^{tree}"]);
    for (mode, name, object, said) in [
        ("100644", "a\\b", &blob, "backslash"),
        ("100600", "private", &blob, "mode"),
        ("100644", ".GIT", &blob, ""),
        ("40000", ".git", &tree, ""),
    ] {
        let tip = session.commit_of_tree(&[(mode, name, object)]);
        let pack = session.pack(&tip, &session.base);
        session.spool_commits(&tip, &pack);
        let reason = session.refusal();
        assert!(reason.contains(said), "{name}: {reason}");
    }
}

#[test]
fn a_snapshot_that_stands_elsewhere_is_refused_alone() {
    let Some(session) = Session::new() else {
        return;
    };
    let guest = session.guest();
    git(&guest, &["commit", "-q", "--allow-empty", "-m", "inside"]);
    let head = git(&guest, &["rev-parse", "HEAD"]);
    let tree = git(&guest, &["rev-parse", "HEAD^{tree}"]);
    let elsewhere = git(
        &guest,
        &["commit-tree", &tree, "-p", &session.base, "-m", "elsewhere"],
    );
    session.spool_commits(&head, &session.pack(&head, &session.base));
    session.spool(
        SNAPSHOT,
        &header(&elsewhere),
        &session.pack(&elsewhere, &head),
    );

    let answer = session.import();

    assert!(
        matches!(answer.commits, Verdict::Accepted { .. }),
        "{answer:?}"
    );
    assert!(
        matches!(answer.snapshot, Verdict::Refused { .. }),
        "{answer:?}"
    );
}
