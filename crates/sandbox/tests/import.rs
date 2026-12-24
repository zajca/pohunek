//! What the import jail takes in, and everything it refuses.
//!
//! The transfers are made with the host's git, as a guest would, and then
//! bent. A host that cannot make an unprivileged user namespace skips these
//! scenarios and says so; `POHUNEK_SANDBOX_E2E=1` turns the skip into a
//! failure.

// Rust guideline compliant 2026-12-23

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use flate2::write::ZlibEncoder;
use flate2::Compression;
use pohunek_sandbox::import::{
    import, Answer, GitProgram, Header, Limits, Request, Verdict, COMMITS, LIMITS, SNAPSHOT,
};
use pohunek_sandbox::jail::Bubblewrap;
use pohunek_sandbox::SandboxError;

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
        Self::holding(&[])
    }

    /// [`Self::new`] whose base commit also holds `files`.
    fn holding(files: &[&str]) -> Option<Self> {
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
        // Unique, so the base commit names this session among all processes.
        std::fs::write(at.join("guest/kept"), format!("{}\n", at.display())).expect("write a file");
        for file in files {
            let path = at.join("guest").join(file);
            std::fs::create_dir_all(path.parent().expect("a folder")).expect("create a folder");
            std::fs::write(path, "held\n").expect("write a file");
        }
        git(&at.join("guest"), &["add", "-A"]);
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
        self.import_within(LIMITS).expect("run the import")
    }

    fn import_within(&self, limits: Limits) -> Result<Answer, SandboxError> {
        let at = self.directory.path();
        let git = GitProgram::find(std::env::var_os("PATH").as_deref()).expect("a git");
        import(&Request {
            program: &pohunek_test_support::bin_exe("pohunek-sandbox"),
            spool: &self.spool_directory(),
            output: &at.join("out"),
            seed: &at.join("seed"),
            packs: &at.join("packs"),
            base: &self.base,
            known: &[],
            git: &git,
            limits,
        })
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
        self.commit_of(&self.tree(entries))
    }

    /// A tree that holds `entries` as they are written.
    fn tree(&self, entries: &[(&str, &str, &str)]) -> String {
        let mut tree = Vec::new();
        for (mode, name, object) in entries {
            tree.extend_from_slice(format!("{mode} {name}\0").as_bytes());
            tree.extend(unhex(object));
        }
        text(piped(
            &self.guest(),
            &["hash-object", "-t", "tree", "-w", "--literally", "--stdin"],
            &tree,
        ))
    }

    /// A commit of `tree` on the base.
    fn commit_of(&self, tree: &str) -> String {
        let guest = self.guest();
        git(
            &guest,
            &["commit-tree", tree, "-p", &self.base, "-m", "bent"],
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

#[test]
fn a_name_another_system_reads_as_git_s_own_is_refused() {
    let Some(session) = Session::new() else {
        return;
    };
    let blob = session.blob();
    let tree = git(&session.guest(), &["rev-parse", "HEAD^{tree}"]);
    for (mode, name, object) in [
        ("40000", "git~1", &tree),
        ("40000", "GIT~2", &tree),
        ("40000", ".g\u{200c}it", &tree),
        ("40000", ".git.", &tree),
        ("40000", ".git ", &tree),
        ("40000", ".git::$INDEX_ALLOCATION", &tree),
        ("120000", ".gitmodules", &blob),
        ("120000", ".gitattributes", &blob),
        ("120000", ".GitAttributes.", &blob),
        ("120000", ".git\u{200d}modules", &blob),
        ("120000", "gitmod~1", &blob),
        ("120000", "gi7d29~1", &blob),
    ] {
        let tip = session.commit_of_tree(&[(mode, name, object)]);
        let pack = session.pack(&tip, &session.base);
        session.spool_commits(&tip, &pack);
        session.refusal();
    }
}

#[test]
fn a_tree_that_expands_beyond_the_paths_of_the_base_is_refused() {
    let Some(session) = Session::new() else {
        return;
    };
    // Ten folders that each name the next one ten times: 10^10 paths.
    let mut tree = session.tree(&[("100644", "leaf", &session.blob())]);
    for _ in 0..10 {
        let names: Vec<String> = (0..10).map(|number| format!("d{number}")).collect();
        let entries: Vec<(&str, &str, &str)> = names
            .iter()
            .map(|name| ("40000", name.as_str(), tree.as_str()))
            .collect();
        tree = session.tree(&entries);
    }
    let tip = session.commit_of(&tree);
    session.spool_commits(&tip, &session.pack(&tip, &session.base));
    let reason = session.refusal();
    assert!(
        reason.contains("files and folders beyond the base"),
        "{reason}"
    );

    // The base's own paths are not counted against the limit.
    let Some(large) = Session::holding(&["a", "b", "c", "d"]) else {
        return;
    };
    let guest = large.guest();
    std::fs::write(guest.join("e"), "one more\n").expect("write a file");
    git(&guest, &["add", "e"]);
    git(&guest, &["commit", "-q", "-m", "one more"]);
    let head = git(&guest, &["rev-parse", "HEAD"]);
    large.spool_commits(&head, &large.pack(&head, &large.base));
    let within = large.import_within(Limits { paths: 1, ..LIMITS });
    let answer = within.expect("run the import");
    assert!(
        matches!(answer.commits, Verdict::Accepted { .. }),
        "{answer:?}"
    );
    let beyond = large.import_within(Limits { paths: 0, ..LIMITS });
    let answer = beyond.expect("run the import");
    assert!(
        matches!(answer.commits, Verdict::Refused { .. }),
        "{answer:?}"
    );
}

#[test]
fn a_long_history_of_a_large_folder_fits_the_importers_memory() {
    let names: Vec<String> = (0..5000)
        .map(|number| format!("large/f{number:04}"))
        .collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let Some(session) = Session::holding(&names) else {
        return;
    };
    // Every commit writes a new tree of the folder: together their entries are
    // several times what the importer may use, their objects are not.
    let mut stream = String::new();
    for number in 0..400 {
        let content = format!("{number}\n");
        stream.push_str("commit refs/heads/main\n");
        stream.push_str("committer Guest <guest@example.invalid> 0 +0000\ndata 1\nc\n");
        if number == 0 {
            writeln!(stream, "from {}", session.base).expect("write to a string");
        }
        stream.push_str("M 100644 inline large/f0000\n");
        writeln!(stream, "data {}\n{content}", content.len()).expect("write to a string");
    }
    let guest = session.guest();
    piped(&guest, &["fast-import", "--quiet"], stream.as_bytes());
    let head = git(&guest, &["rev-parse", "main"]);
    session.spool_commits(&head, &session.pack(&head, &session.base));

    let answer = session
        .import_within(Limits {
            memory_bytes: 256 * 1024 * 1024,
            wall_seconds: 300,
            ..LIMITS
        })
        .expect("run the import");

    assert!(
        matches!(answer.commits, Verdict::Accepted { .. }),
        "{answer:?}"
    );
}

#[test]
fn what_the_base_already_has_under_a_path_is_taken() {
    const HELD: &str = "units/dev-disk-by\\x2dlabel.swap";
    let Some(session) = Session::holding(&[HELD]) else {
        return;
    };
    let guest = session.guest();
    std::fs::write(guest.join("units/other"), "one\n").expect("write a file");
    std::fs::write(guest.join(HELD), "changed\n").expect("change a file");
    git(&guest, &["add", "-A"]);
    git(&guest, &["commit", "-q", "-m", "beside it"]);
    let head = git(&guest, &["rev-parse", "HEAD"]);
    session.spool_commits(&head, &session.pack(&head, &session.base));
    let answer = session.import().commits;
    assert!(matches!(answer, Verdict::Accepted { .. }), "{answer:?}");

    // The same name where the base has none is still refused.
    std::fs::copy(guest.join(HELD), guest.join("by\\x2dlabel.swap")).expect("copy a file");
    git(&guest, &["add", "-A"]);
    git(&guest, &["commit", "-q", "-m", "elsewhere"]);
    let head = git(&guest, &["rev-parse", "HEAD"]);
    session.spool_commits(&head, &session.pack(&head, &session.base));
    let answer = session.import().commits;
    let Verdict::Refused { reason } = answer else {
        panic!("not refused: {answer:?}");
    };
    assert!(reason.contains("backslash"), "{reason}");
}

#[test]
fn whatever_a_guest_names_is_an_answer_the_host_takes() {
    let Some(session) = Session::new() else {
        return;
    };
    let long = format!("{}\\{}", "a".repeat(3000), "b".repeat(3000));
    let tip = session.commit_of_tree(&[("100644", &long, &session.blob())]);
    session.spool_commits(&tip, &session.pack(&tip, &session.base));
    let reason = session.refusal();
    assert!(!reason.contains("cannot be believed"), "{reason}");
    assert!(reason.len() <= 4096, "{}", reason.len());

    session.spool(
        COMMITS,
        &Header {
            failure: Some("x".repeat(20_000)),
            ..Header::default()
        },
        &[],
    );
    let answer = session.import();
    let Verdict::Failed { reason } = answer.commits else {
        panic!("not failed: {answer:?}");
    };
    assert_eq!(reason.len(), 4096);

    session.spool(
        COMMITS,
        &Header {
            left_out: vec!["not hex".to_owned()],
            ..Header::default()
        },
        &[],
    );
    let reason = session.refusal();
    assert!(reason.contains("hexadecimal"), "{reason}");
}

#[test]
fn a_git_that_warns_about_every_tree_does_not_stall_the_import() {
    let Some(session) = Session::new() else {
        return;
    };
    let guest = session.guest();
    // More warnings about trees than the pipe of stderr holds, and after the
    // trees a blob that the pipe of the pack cannot hold.
    let paths: Vec<String> = (0..2000)
        .map(|number| {
            let blob = piped(
                &guest,
                &["hash-object", "-w", "--stdin"],
                format!("{number}").as_bytes(),
            );
            let mut tree = format!("100664 f{number}\0").into_bytes();
            tree.extend(unhex(&text(blob)));
            let path = session.directory.path().join(format!("tree-{number}"));
            std::fs::write(&path, tree).expect("write a tree");
            format!("{}\n", path.display())
        })
        .collect();
    // Read from a file: git answers while it reads, more than a pipe holds.
    let listed = session.directory.path().join("trees");
    std::fs::write(&listed, paths.concat()).expect("write the list");
    let hashed = command(
        &guest,
        &[
            "hash-object",
            "-t",
            "tree",
            "-w",
            "--literally",
            "--stdin-paths",
        ],
    )
    .stdin(std::fs::File::open(&listed).expect("open the list"))
    .output()
    .expect("run git");
    assert!(hashed.status.success(), "{hashed:?}");
    let ids = text(hashed.stdout);
    let mut noise = 0x2545_f491_4f6c_dd1d_u64;
    let large: Vec<u8> = (0..300 * 1024)
        .map(|_| {
            noise ^= noise << 13;
            noise ^= noise >> 7;
            noise ^= noise << 17;
            noise.to_le_bytes()[0]
        })
        .collect();
    let large = text(piped(&guest, &["hash-object", "-w", "--stdin"], &large));
    let names: Vec<String> = (0..2000).map(|number| format!("d{number:04}")).collect();
    let mut entries: Vec<(&str, &str, &str)> = names
        .iter()
        .zip(ids.lines())
        .map(|(name, id)| ("40000", name.as_str(), id))
        .collect();
    entries.push(("100644", "large", &large));
    let tip = session.commit_of_tree(&entries);
    session.spool_commits(&tip, &session.pack(&tip, &session.base));

    let answer = session
        .import_within(Limits {
            wall_seconds: 120,
            ..LIMITS
        })
        .expect("run the import");

    let Verdict::Refused { reason } = answer.commits else {
        panic!("not refused: {answer:?}");
    };
    assert!(reason.contains("mode"), "{reason}");
}

/// The accepted packs and the spool, by name and content.
fn kept(session: &Session) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files: Vec<_> = ["packs", "spool"]
        .into_iter()
        .flat_map(|part| {
            std::fs::read_dir(session.directory.path().join(part)).expect("read a directory")
        })
        .map(|entry| {
            let path = entry.expect("an entry").path();
            let content = std::fs::read(&path).expect("read a file");
            (path, content)
        })
        .collect();
    files.sort();
    files
}

/// Processes whose arguments name this session: its jail and what runs in it.
fn jailed(session: &Session) -> Vec<String> {
    let directory = session.directory.path().to_string_lossy().into_owned();
    std::fs::read_dir("/proc")
        .expect("read /proc")
        .filter_map(|entry| std::fs::read(entry.ok()?.path().join("cmdline")).ok())
        .map(|line| String::from_utf8_lossy(&line).replace('\0', " "))
        .filter(|line| line.contains(&directory) || line.contains(&session.base))
        .collect()
}

/// Imports the spool within `limits`, which it exceeds: nothing that was kept
/// changes, no output stays and no process runs on. Returns what was said.
fn exceeds(session: &Session, limits: Limits) -> String {
    let before = kept(session);
    // A limit refuses the export; it is no fault of the host to try again.
    let said = match session.import_within(limits).expect("an answer").commits {
        Verdict::Refused { reason } => reason,
        other => panic!("not refused: {other:?}"),
    };
    assert_eq!(kept(session), before, "{said}");
    assert!(!session.directory.path().join("out").exists(), "{said}");
    pohunek_test_support::wait::poll_until("the jail to be gone", || {
        jailed(session).is_empty().then_some(())
    });
    said
}

#[test]
fn an_import_beyond_a_limit_changes_nothing_and_leaves_nothing() {
    let Some(session) = Session::new() else {
        return;
    };
    let guest = session.guest();
    git(&guest, &["commit", "-q", "--allow-empty", "-m", "inside"]);
    let head = git(&guest, &["rev-parse", "HEAD"]);
    session.spool_commits(&head, &session.pack(&head, &session.base));
    assert!(matches!(session.import().commits, Verdict::Accepted { .. }));
    let previous = kept(&session).len();
    assert!(previous > 1, "a previous result");

    let said = exceeds(
        &session,
        Limits {
            transfer_bytes: 64,
            ..LIMITS
        },
    );
    assert!(said.contains("more than 64 bytes"), "{said}");
    let said = exceeds(
        &session,
        Limits {
            objects: 0,
            ..LIMITS
        },
    );
    assert!(said.contains("objects"), "{said}");
    let said = exceeds(
        &session,
        Limits {
            wall_seconds: 0,
            ..LIMITS
        },
    );
    assert!(said.contains("too long"), "{said}");

    // A small pack of a large blob: git holds the whole of it, and reading it
    // takes more than a second.
    let zeros = vec![0; 400 * 1024 * 1024];
    let size = u64::try_from(zeros.len()).expect("a length");
    session.spool_commits(&"1".repeat(40), &hand_pack(3, size, &[], &zeros));
    let said = exceeds(
        &session,
        Limits {
            memory_bytes: 128 * 1024 * 1024,
            ..LIMITS
        },
    );
    assert!(said.contains("memory"), "{said}");
    let said = exceeds(
        &session,
        Limits {
            processor_seconds: 1,
            ..LIMITS
        },
    );
    // Killed by the kernel at the hard limit, and by nothing else: within the
    // limits of every import the same spool gets as far as git's own check.
    assert!(said.contains("exit status: 137"), "{said}");
    assert!(!said.contains("too long"), "{said}");
}

#[test]
fn a_git_the_jail_cannot_be_given_is_refused_with_one_step() {
    let elsewhere = pohunek_test_support::tempdir().expect("a directory outside /usr");
    let copy = elsewhere.path().join("git");
    std::fs::write(&copy, "#!/bin/sh\n").expect("write a program");
    let refused = GitProgram::of([copy]).expect_err("not below /usr or the Nix store");
    let SandboxError::Unavailable { what, remedy } = refused else {
        panic!("{refused:?}");
    };
    assert!(what.contains("neither /usr nor /nix/store"), "{what}");
    assert!(remedy.starts_with("Install git"), "{remedy}");
}
