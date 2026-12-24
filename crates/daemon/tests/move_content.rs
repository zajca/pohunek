//! Stage B of a session move against real git in temporary repositories: the
//! snapshot and bundle, the manifest and staging, and the conversation
//! handler with the descriptors of the runtime packages.
//!
//! All conversations are synthetic.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use package::directory::build_directory_archive;
use package::{read_archive, Limits};
use pohunek_daemon::agent::host::{definition_from_archive, Transfer};
use pohunek_daemon::checkpoint::{
    export_conversation, import_code, import_code_journaled, inspect, install_conversation,
    keep_bundle, keep_captured, release_kept, snapshot, target_haves, Area, CodeSection,
    ContentError, Context, ConversationSection, Destination, HostRef, ImportRequest, Imported,
    KeptWorktree, Manifest, ManifestParts, PartRole, Preparation, RuntimeSection, Snapshot,
    SnapshotRequest, Staging, BUNDLE_PART,
};
use pohunek_service_config::{MoveLimits, DEFAULT_MOVE_LIMITS};
use pohunek_test_support::{tempdir, workspace_root};
use sha2::{Digest, Sha256};

const MOVE: &str = "01MOVE00000000000000000001";
const MOVE_BACK: &str = "01MOVE00000000000000000002";

fn context_with(limits: MoveLimits) -> Context {
    Context::new(std::env::var_os("PATH"), limits)
}

fn context() -> Context {
    context_with(DEFAULT_MOVE_LIMITS)
}

fn git(repo: &Path, args: &[&str]) -> String {
    let output = pohunek_test_support::git::command()
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_owned()
}

fn write(root: &Path, path: &str, content: &str) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("create parents");
    std::fs::write(path, content).expect("write a file");
}

fn set_executable(path: &Path) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
}

fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .fold(String::new(), |mut text, byte| {
            write!(text, "{byte:02x}").expect("write to a string");
            text
        })
}

/// Two hosts: a source repository with a session worktree on `feature`, and a
/// clone of the base commit as the target.
struct Hosts {
    _root: tempfile::TempDir,
    root: PathBuf,
    source: PathBuf,
    worktree: PathBuf,
    target: PathBuf,
}

impl Hosts {
    fn new() -> Self {
        let guard = tempdir().expect("a temp dir");
        let root = guard.path().canonicalize().expect("canonical root");
        let source = root.join("source");
        std::fs::create_dir(&source).expect("create source");
        git(&source, &["init", "-q", "-b", "main"]);
        for (path, content) in [
            ("staged.txt", "base\n"),
            ("unstaged.txt", "base\n"),
            ("both.txt", "base\n"),
            ("deleted.txt", "base\n"),
            (
                "old-name.txt",
                "a long enough line to be seen as a rename\n",
            ),
            ("tool.sh", "#!/bin/sh\nexit 0\n"),
            ("crlf.txt", "one\r\ntwo\r\n"),
            (".gitignore", "secret.env\nbuild/\n"),
            (".gitattributes", "*.txt filter=hostile\n"),
        ] {
            write(&source, path, content);
        }
        std::os::unix::fs::symlink("staged.txt", source.join("link")).expect("symlink");
        git(&source, &["add", "-A"]);
        git(&source, &["commit", "-q", "-m", "base"]);
        let target = root.join("target");
        git(&root, &["clone", "-q", "--no-local", "source", "target"]);
        let worktree = root.join("session");
        git(
            &source,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                worktree.to_str().expect("utf-8"),
            ],
        );
        Self {
            _root: guard,
            root,
            source,
            worktree,
            target,
        }
    }

    /// Every kind of uncommitted change.
    fn work(&self) {
        let at = &self.worktree;
        write(at, "committed.txt", "a commit the target lacks\n");
        git(at, &["add", "committed.txt"]);
        git(at, &["commit", "-q", "-m", "ahead"]);
        write(at, "stashed.txt", "stashed\n");
        git(at, &["stash", "push", "-q", "-u"]);
        write(at, "staged.txt", "staged change\n");
        git(at, &["add", "staged.txt"]);
        write(at, "both.txt", "staged half\n");
        git(at, &["add", "both.txt"]);
        write(at, "both.txt", "unstaged half\n");
        write(at, "unstaged.txt", "unstaged change\n");
        std::fs::remove_file(at.join("deleted.txt")).expect("delete");
        std::fs::create_dir(at.join("moved")).expect("dir");
        git(at, &["mv", "old-name.txt", "moved/new-name.txt"]);
        write(at, "untracked/deep/note.txt", "untracked\r\nraw\n");
        write(at, "intended.txt", "intent to add\n");
        git(at, &["add", "-N", "intended.txt"]);
        set_executable(&at.join("tool.sh"));
        std::fs::remove_file(at.join("link")).expect("remove link");
        std::os::unix::fs::symlink("unstaged.txt", at.join("link")).expect("relink");
        std::os::unix::fs::symlink("/etc/hostname", at.join("outside")).expect("symlink");
        write(at, "secret.env", "ignored content\n");
        write(at, "build/out.bin", "ignored build output\n");
    }

    fn staging(&self, host: &str) -> Area {
        Staging::open(
            &self.root.join(format!("staging-{host}")),
            DEFAULT_MOVE_LIMITS,
        )
        .expect("staging")
        .area(MOVE)
        .expect("area")
    }
}

/// A program that records that it ran, installed as every kind of repository
/// program.
fn install_hostile(repo: &Path, marker: &Path) {
    let program = repo.join(".git/hostile.sh");
    write(
        repo,
        ".git/hostile.sh",
        &format!("#!/bin/sh\necho ran >>'{}'\ncat\n", marker.display()),
    );
    set_executable(&program);
    for hook in [
        "post-checkout",
        "post-index-change",
        "reference-transaction",
        "pre-commit",
        "pre-auto-gc",
    ] {
        let path = repo.join(".git/hooks").join(hook);
        std::fs::create_dir_all(path.parent().expect("hooks")).expect("hooks dir");
        std::fs::copy(&program, &path).expect("install a hook");
    }
    let program = program.to_str().expect("utf-8");
    for (key, value) in [
        ("core.fsmonitor", program),
        ("filter.hostile.clean", program),
        ("filter.hostile.smudge", program),
        ("filter.hostile.process", program),
        ("filter.hostile.required", "true"),
        ("diff.external", program),
        ("core.alternateRefsCommand", program),
        ("core.sshCommand", program),
        ("core.gitProxy", program),
        ("core.pager", program),
        ("core.askPass", program),
        ("gpg.program", program),
        ("commit.gpgSign", "true"),
    ] {
        git(repo, &["config", key, value]);
    }
}

/// Relative path to (mode bit, content or link target) of every file outside
/// `.git`.
fn files(root: &Path) -> BTreeMap<String, (bool, Vec<u8>)> {
    fn walk(root: &Path, at: &Path, found: &mut BTreeMap<String, (bool, Vec<u8>)>) {
        for entry in std::fs::read_dir(at).expect("list") {
            let path = entry.expect("entry").path();
            if path.file_name().is_some_and(|name| name == ".git") {
                continue;
            }
            let metadata = std::fs::symlink_metadata(&path).expect("metadata");
            let name = path
                .strip_prefix(root)
                .expect("below root")
                .to_string_lossy()
                .into_owned();
            if metadata.is_dir() {
                walk(root, &path, found);
            } else if metadata.file_type().is_symlink() {
                let target = std::fs::read_link(&path).expect("link");
                found.insert(
                    name,
                    (false, target.as_os_str().as_encoded_bytes().to_vec()),
                );
            } else {
                let executable = metadata.permissions().mode() & 0o100 != 0;
                found.insert(name, (executable, std::fs::read(&path).expect("read")));
            }
        }
    }
    let mut found = BTreeMap::new();
    walk(root, root, &mut found);
    found
}

fn carried(root: &Path) -> BTreeMap<String, (bool, Vec<u8>)> {
    let mut found = files(root);
    found.retain(|name, _| name != "secret.env" && !name.starts_with("build/"));
    found
}

fn state_of(repo: &Path) -> (String, String, String) {
    (
        git(repo, &["for-each-ref"]),
        git(repo, &["worktree", "list", "--porcelain"]),
        git(repo, &["stash", "list"]),
    )
}

fn capture(context: &Context, worktree: &Path, target: &Path, area: &Area, id: &str) -> Snapshot {
    let has = target_haves(context, target, area.path()).expect("haves");
    snapshot(
        context,
        &SnapshotRequest {
            worktree,
            move_id: id,
            target_has: &has,
            link: None,
            area,
        },
    )
    .expect("snapshot")
}

/// Sends the bundle part from one area to another, as the channel does.
fn send_bundle(from: &Area, to: &Area, code: &CodeSection) {
    let part = from
        .part(BUNDLE_PART, code.bundle.size, &code.bundle.sha256)
        .expect("the source part");
    let bytes = std::fs::read(part).expect("read the part");
    let mut writer = to
        .writer(BUNDLE_PART, code.bundle.size, &code.bundle.sha256, 0, None)
        .expect("writer");
    writer.write(&bytes).expect("write");
    writer.finish().expect("verified");
}

fn import(
    context: &Context,
    repo: &Path,
    code: &CodeSection,
    area: &Area,
    new_worktree: &Path,
    kept: Option<KeptWorktree>,
    id: &str,
) -> Result<(Imported, pohunek_daemon::checkpoint::CodeImport), ContentError> {
    let path = new_worktree.to_path_buf();
    let path_for = move |_branch: &str| Ok(path.clone());
    import_code(
        context,
        &ImportRequest {
            repo,
            move_id: id,
            code,
            area,
            prepared: None,
            kept: false,
            destination: Destination {
                new_worktree: &path_for,
                kept,
            },
        },
    )
}

fn status(worktree: &Path) -> String {
    git(
        worktree,
        &[
            "-c",
            "filter.hostile.clean=",
            "-c",
            "filter.hostile.smudge=",
            "-c",
            "filter.hostile.process=",
            "-c",
            "filter.hostile.required=false",
            "-c",
            "core.fsmonitor=false",
            "status",
            "--porcelain=v2",
            "-uall",
            "--branch",
        ],
    )
}

#[test]
fn every_kind_of_change_arrives_identical_and_no_repository_program_runs() {
    let hosts = Hosts::new();
    hosts.work();
    let context = context();
    let before_status = status(&hosts.worktree);
    let before_files = files(&hosts.worktree);
    let index_path = PathBuf::from(git(
        &hosts.worktree,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    ));
    let index = std::fs::read(&index_path).expect("index");
    let (refs, worktrees, stash) = state_of(&hosts.source);
    let marker = hosts.root.join("marker");
    install_hostile(&hosts.source, &marker);
    install_hostile(&hosts.target, &marker);
    let out = hosts.staging("source");
    let into = hosts.staging("target");

    let taken = capture(&context, &hosts.worktree, &hosts.target, &out, MOVE);
    send_bundle(&out, &into, &taken.code);
    let arrived = hosts.root.join("arrived");
    let (imported, _undo) = import(
        &context,
        &hosts.target,
        &taken.code,
        &into,
        &arrived,
        None,
        MOVE,
    )
    .expect("import");
    assert!(!marker.exists(), "a repository program ran");

    assert_eq!(imported.branch, "feature");
    assert!(!imported.renamed && !imported.in_place);
    assert_eq!(files(&arrived), carried(&hosts.worktree));
    assert_eq!(status(&arrived), before_status);
    // Only the commits the target lacks travel.
    let base = git(&hosts.source, &["rev-parse", "main"]);
    assert_eq!(taken.code.bundle.prerequisites, vec![base]);
    let left = &taken.left_behind;
    assert_eq!(left.ignored_count, 2);
    assert!(left.ignored.contains(&"secret.env".to_owned()));
    assert!(!arrived.join("secret.env").exists());

    assert_eq!(
        git(&hosts.source, &["for-each-ref", "refs/pohunek"]),
        "",
        "the capture left a ref"
    );
    assert_eq!(files(&hosts.worktree), before_files);
    assert_eq!(std::fs::read(&index_path).expect("index"), index);
    assert_eq!(state_of(&hosts.source), (refs, worktrees, stash));
    assert_eq!(
        git(&hosts.target, &["for-each-ref", "refs/pohunek"]),
        "",
        "the import wrote a ref"
    );
    assert_eq!(
        keep_files(&hosts.target),
        0,
        "a pack of the import stays kept"
    );
}

/// The `.keep` files of `repo`'s packs.
fn keep_files(repo: &Path) -> usize {
    let packs = PathBuf::from(git(
        repo,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects/pack",
        ],
    ));
    std::fs::read_dir(packs).map_or(0, |entries| {
        entries
            .filter(|entry| {
                entry
                    .as_ref()
                    .is_ok_and(|entry| entry.path().extension().is_some_and(|ext| ext == "keep"))
            })
            .count()
    })
}

/// A `git` that notes the move refs of `watched` whenever a bundle is written,
/// then runs the real one. It stands for a daemon that ends at that moment.
fn recording_git(root: &Path, watched: &Path, seen: &Path) -> Context {
    let real = std::env::split_paths(&std::env::var_os("PATH").expect("PATH"))
        .map(|dir| dir.join("git"))
        .find(|git| git.is_file())
        .expect("git on PATH");
    let bin = root.join("recording-bin");
    std::fs::create_dir(&bin).expect("bin");
    std::fs::write(
        bin.join("git"),
        format!(
            "#!/bin/sh\ncase \"$*\" in *'bundle create'*)\n  env -u GIT_DIR -u GIT_INDEX_FILE \
             '{real}' -C '{watched}' for-each-ref refs/pohunek >>'{seen}' ;;\nesac\n\
             exec '{real}' \"$@\"\n",
            real = real.display(),
            watched = watched.display(),
            seen = seen.display(),
        ),
    )
    .expect("script");
    set_executable(&bin.join("git"));
    let mut path = bin.into_os_string();
    path.push(":");
    path.push(std::env::var_os("PATH").expect("PATH"));
    Context::new(Some(path), DEFAULT_MOVE_LIMITS)
}

#[test]
fn a_capture_never_writes_a_ref_in_the_persons_repository() {
    let hosts = Hosts::new();
    hosts.work();
    let seen = hosts.root.join("seen");
    std::fs::write(&seen, "").expect("log");
    let context = recording_git(&hosts.root, &hosts.source, &seen);
    let area = hosts.staging("source");

    capture(&context, &hosts.worktree, &hosts.target, &area, MOVE);

    assert_eq!(std::fs::read_to_string(seen).expect("log"), "");
}

/// A bundle whose history, but neither of the two move commits, holds a tree
/// with an entry that would enter git.
fn crafted_history(hosts: &Hosts, into: &Area) -> CodeSection {
    let source = &hosts.source;
    let base = git(source, &["rev-parse", "main"]);
    let bad = crafted(hosts, ".GIT", &hosts.staging("crafted"));
    let good_tree = git(source, &["rev-parse", "main^{tree}"]);
    let past = git(
        source,
        &[
            "commit-tree",
            &git(
                source,
                &["rev-parse", &format!("{}^{{tree}}", bad.index_commit)],
            ),
            "-p",
            &base,
            "-m",
            "past",
        ],
    );
    let head = git(
        source,
        &["commit-tree", &good_tree, "-p", &past, "-m", "head"],
    );
    let index = git(
        source,
        &["commit-tree", &good_tree, "-p", &head, "-m", "index"],
    );
    let worktree = git(
        source,
        &["commit-tree", &good_tree, "-p", &index, "-m", "tree"],
    );
    let reference = format!("refs/pohunek/move/{MOVE}/worktree");
    git(source, &["update-ref", &reference, &worktree]);
    let bundle = hosts.root.join("history.bundle");
    git(
        source,
        &[
            "bundle",
            "create",
            bundle.to_str().expect("utf-8"),
            &reference,
            &format!("^{base}"),
        ],
    );
    let bytes = std::fs::read(bundle).expect("bundle");
    let code = CodeSection {
        branch: "feature".to_owned(),
        head,
        index_commit: index,
        worktree_commit: worktree,
        linked: None,
        intent_to_add: Vec::new(),
        private: Vec::new(),
        bundle: pohunek_daemon::checkpoint::BundlePart {
            size: bytes.len() as u64,
            sha256: sha(&bytes),
            prerequisites: vec![base],
        },
    };
    let mut writer = into
        .writer(BUNDLE_PART, code.bundle.size, &code.bundle.sha256, 0, None)
        .expect("writer");
    writer.write(&bytes).expect("write");
    writer.finish().expect("verified");
    code
}

#[test]
fn an_unsafe_tree_anywhere_in_the_received_history_is_refused() {
    let hosts = Hosts::new();
    let context = context();
    let into = hosts.staging("target");
    let code = crafted_history(&hosts, &into);
    let before = state_of(&hosts.target);
    let arrived = hosts.root.join("arrived");

    let Err(error) = import(&context, &hosts.target, &code, &into, &arrived, None, MOVE) else {
        panic!("the history was accepted");
    };

    assert_eq!(error.refusal_code(), Some("broken_bundle"), "{error}");
    assert_eq!(state_of(&hosts.target), before);
    assert!(!arrived.exists());
    assert_eq!(keep_files(&hosts.target), 0);
}

/// A capture of `hosts`, linked to `link`.
fn capture_linked(
    context: &Context,
    hosts: &Hosts,
    area: &Area,
    id: &str,
    link: Option<&str>,
) -> Snapshot {
    let has = target_haves(context, &hosts.target, area.path()).expect("haves");
    snapshot(
        context,
        &SnapshotRequest {
            worktree: &hosts.worktree,
            move_id: id,
            target_has: &has,
            link,
            area,
        },
    )
    .expect("snapshot")
}

/// Imports into `hosts.target`, which has prepared `prepared`.
fn import_over(
    context: &Context,
    hosts: &Hosts,
    code: &CodeSection,
    area: &Area,
    id: &str,
    prepared: Option<&str>,
) -> Result<PathBuf, ContentError> {
    let path = hosts.root.join(format!("arrived-{id}"));
    let made = path.clone();
    let path_for = move |_branch: &str| Ok(made.clone());
    import_code(
        context,
        &ImportRequest {
            repo: &hosts.target,
            move_id: id,
            code,
            area,
            prepared,
            kept: false,
            destination: Destination {
                new_worktree: &path_for,
                kept: None,
            },
        },
    )
    .map(|_done| path)
}

#[test]
fn a_capture_linked_to_the_prepared_one_sends_only_what_changed() {
    let hosts = Hosts::new();
    hosts.work();
    // Large enough that sending it twice shows.
    let mut bulk = String::new();
    for line in 0..20_000 {
        writeln!(bulk, "line {line} {}", line * 7919).expect("write");
    }
    write(&hosts.worktree, "bulk.txt", &bulk);
    let context = context();
    let out = hosts.staging("source");
    let into = hosts.staging("target");
    let prepared = capture_linked(&context, &hosts, &out, MOVE, None);
    keep_on_both(&context, &hosts, &prepared.code, &into, &out, MOVE);
    let kept = prepared.code.worktree_commit.clone();
    write(
        &hosts.worktree,
        "later.txt",
        "written after the preparation\n",
    );

    let later = hosts.staging("source-later");
    let arriving = hosts.staging("target-later");
    let linked = capture_linked(&context, &hosts, &later, "move-later", Some(&kept));
    assert_eq!(linked.code.linked.as_deref(), Some(kept.as_str()));
    assert!(
        linked.code.bundle.size * 10 < prepared.code.bundle.size,
        "{} against {}",
        linked.code.bundle.size,
        prepared.code.bundle.size
    );
    send_bundle(&later, &arriving, &linked.code);

    // Only the commit this host recorded is accepted as the second parent.
    for recorded in [None, Some(prepared.code.index_commit.as_str())] {
        let before = state_of(&hosts.target);
        let error = import_over(
            &context,
            &hosts,
            &linked.code,
            &arriving,
            "move-later",
            recorded,
        )
        .expect_err("refused");
        assert_eq!(error.refusal_code(), Some("unexpected_link"), "{error}");
        assert_eq!(state_of(&hosts.target), before);
    }

    let arrived = import_over(
        &context,
        &hosts,
        &linked.code,
        &arriving,
        "move-later",
        Some(&kept),
    )
    .expect("import");
    assert_eq!(carried(&arrived), carried(&hosts.worktree));
    // The linked commits stay private: no branch and no log reaches them.
    let reachable = git(
        &hosts.target,
        &["rev-list", "--branches", "--remotes", "--tags", "HEAD"],
    );
    assert!(
        !reachable.contains(&kept),
        "a branch reaches the preparation"
    );
    let history = git(&arrived, &["log", "--format=%H"]);
    assert!(!history.contains(&kept), "the log shows the preparation");
}

const SESSION: &str = "s-01SESSION000000000000001";

fn preparation(checkpoint_id: &str) -> Preparation<'_> {
    Preparation {
        session_id: SESSION,
        checkpoint_id,
    }
}

/// Sends `code` ahead: the source keeps what it captured in `out`, the target
/// what arrives in `into`.
fn keep_on_both(
    context: &Context,
    hosts: &Hosts,
    code: &CodeSection,
    into: &Area,
    out: &Area,
    checkpoint_id: &str,
) {
    keep_captured(
        context,
        &hosts.worktree,
        out.path(),
        preparation(checkpoint_id),
        code,
    )
    .expect("keep at the source");
    send_bundle(out, into, code);
    keep_bundle(
        context,
        &hosts.target,
        preparation(checkpoint_id),
        code,
        into,
        code.linked.as_deref(),
    )
    .expect("keep at the target");
}

/// What git does on its own to a repository, as eagerly as it can be asked.
fn housekeeping(repo: &Path) {
    git(
        repo,
        &[
            "reflog",
            "expire",
            "--expire=now",
            "--expire-unreachable=now",
            "--all",
        ],
    );
    for args in [
        &["gc", "--prune=now", "--quiet"][..],
        &["repack", "-a", "-d", "-q"],
        &["repack", "-A", "-d", "-q"],
        &["multi-pack-index", "write"],
        &["maintenance", "run", "--task=incremental-repack"],
        &["gc", "--prune=now", "--aggressive", "--quiet"],
    ] {
        git(repo, args);
    }
}

/// Whether `repo` holds `commit` with everything it reaches.
fn holds(repo: &Path, commit: &str) -> bool {
    pohunek_test_support::git::command()
        .arg("-C")
        .arg(repo)
        .args(["rev-list", "--objects", "--quiet", commit])
        .output()
        .expect("git runs")
        .status
        .success()
}

/// Nothing lists or sends `commit`.
fn assert_private(repo: &Path, commit: &str, bare: &Path) {
    let listed = git(repo, &["log", "--all", "--format=%H"]);
    assert!(!listed.contains(commit), "log --all shows the preparation");
    assert_eq!(git(repo, &["for-each-ref", "refs/pohunek"]), "");
    git(
        repo.parent().expect("a parent"),
        &["init", "-q", "--bare", bare.to_str().expect("utf-8")],
    );
    git(
        repo,
        &["push", "-q", "--mirror", bare.to_str().expect("utf-8")],
    );
    assert!(!holds(bare, commit), "push --mirror sends the preparation");
}

#[test]
fn a_kept_preparation_survives_git_housekeeping_and_is_neither_listed_nor_sent() {
    let hosts = Hosts::new();
    hosts.work();
    let context = context();
    let out = hosts.staging("source");
    let into = hosts.staging("target");
    let first = capture_linked(&context, &hosts, &out, MOVE, None);
    keep_on_both(&context, &hosts, &first.code, &into, &out, MOVE);
    write(&hosts.worktree, "later.txt", "a second turn\n");
    let later = hosts.staging("source-later");
    let arriving = hosts.staging("target-later");
    let second = capture_linked(
        &context,
        &hosts,
        &later,
        "move-later",
        Some(&first.code.worktree_commit),
    );
    keep_on_both(
        &context,
        &hosts,
        &second.code,
        &arriving,
        &later,
        "move-later",
    );

    for (repo, name) in [
        (&hosts.worktree, "bare-source"),
        (&hosts.target, "bare-target"),
    ] {
        housekeeping(repo);
        for commit in [&first.code.worktree_commit, &second.code.worktree_commit] {
            assert!(holds(repo, commit), "{name} lost a preparation");
            assert_private(repo, commit, &hosts.root.join(format!("{name}-{commit}")));
        }
        git(repo, &["fsck", "--full"]);
    }

    // Releasing every checkpoint of the session gives the objects back to git.
    for repo in [&hosts.worktree, &hosts.target] {
        release_kept(&context, repo, out.path(), SESSION, |_| true).expect("release");
        housekeeping(repo);
        assert!(!holds(repo, &second.code.worktree_commit));
    }
}

/// Two sessions with the same content, and a crash between keeping and
/// recording the preparation as complete: the release names what it drops and
/// touches nothing else.
#[test]
fn releasing_a_checkpoint_drops_only_its_own_pack() {
    let hosts = Hosts::new();
    let context = context();
    let out = hosts.staging("source");
    let first = capture_linked(&context, &hosts, &out, MOVE, None);
    let other_out = hosts.staging("source-other");
    let second = capture_linked(&context, &hosts, &other_out, "move-other", None);
    for (checkpoint_id, code) in [(MOVE, &first.code), ("move-other", &second.code)] {
        keep_captured(
            &context,
            &hosts.worktree,
            out.path(),
            preparation(checkpoint_id),
            code,
        )
        .expect("keep");
    }
    // The same checkpoint kept again is the same pack.
    keep_captured(
        &context,
        &hosts.worktree,
        out.path(),
        preparation(MOVE),
        &first.code,
    )
    .expect("keep again");
    let foreign = hosts.source.join(".git/objects/pack/pack-person.keep");
    std::fs::write(&foreign, "kept by the person\n").expect("write");

    release_kept(&context, &hosts.worktree, out.path(), SESSION, |id| {
        id == MOVE
    })
    .expect("release");
    housekeeping(&hosts.worktree);

    assert!(!holds(&hosts.worktree, &first.code.worktree_commit));
    assert!(holds(&hosts.worktree, &second.code.worktree_commit));
    assert!(foreign.exists(), "another holder's file is gone");
}

#[test]
fn a_preparation_that_is_refused_keeps_nothing() {
    let hosts = Hosts::new();
    hosts.work();
    let context = context();
    let out = hosts.staging("source");
    let into = hosts.staging("target");
    let taken = capture_linked(&context, &hosts, &out, MOVE, None);
    send_bundle(&out, &into, &taken.code);
    // A manifest that names another index commit than the pack holds.
    let mut altered = taken.code;
    altered.index_commit.clone_from(&altered.head);

    let error = keep_bundle(
        &context,
        &hosts.target,
        preparation(MOVE),
        &altered,
        &into,
        None,
    )
    .expect_err("refused");

    assert_eq!(error.refusal_code(), Some("broken_bundle"), "{error}");
    let packs = hosts.target.join(".git/objects/pack");
    let kept = std::fs::read_dir(&packs)
        .expect("packs")
        .filter_map(|entry| {
            entry
                .expect("entry")
                .path()
                .extension()
                .map(ToOwned::to_owned)
        })
        .filter(|extension| extension == "keep")
        .count();
    assert_eq!(kept, 0);
}

#[test]
fn a_link_the_target_lost_takes_the_full_capture() {
    let hosts = Hosts::new();
    hosts.work();
    let context = context();
    let out = hosts.staging("source");
    let prepared = capture_linked(&context, &hosts, &out, MOVE, None);
    let kept = prepared.code.worktree_commit;
    write(
        &hosts.worktree,
        "later.txt",
        "written after the preparation\n",
    );

    let later = hosts.staging("source-later");
    let arriving = hosts.staging("target-later");
    let linked = capture_linked(&context, &hosts, &later, "move-later", Some(&kept));
    send_bundle(&later, &arriving, &linked.code);
    let error = import_over(
        &context,
        &hosts,
        &linked.code,
        &arriving,
        "move-later",
        Some(&kept),
    )
    .expect_err("the target has no such commit");
    assert_eq!(
        error.refusal_code(),
        Some("missing_prerequisite"),
        "{error}"
    );

    let full = hosts.staging("source-full");
    let whole = hosts.staging("target-full");
    let taken = capture_linked(&context, &hosts, &full, "move-full", None);
    assert_eq!(taken.code.linked, None);
    send_bundle(&full, &whole, &taken.code);
    import_over(&context, &hosts, &taken.code, &whole, "move-full", None).expect("import");
}

#[test]
fn a_missing_prerequisite_is_refused_before_anything_changes() {
    let hosts = Hosts::new();
    hosts.work();
    let context = context();
    let out = hosts.staging("source");
    let into = hosts.staging("target");
    let taken = capture(&context, &hosts.worktree, &hosts.target, &out, MOVE);
    send_bundle(&out, &into, &taken.code);
    let stranger = hosts.root.join("stranger");
    std::fs::create_dir(&stranger).expect("dir");
    git(&stranger, &["init", "-q", "-b", "main"]);
    write(&stranger, "other.txt", "other\n");
    git(&stranger, &["add", "-A"]);
    git(&stranger, &["commit", "-q", "-m", "other"]);
    let before = state_of(&stranger);

    let error = import(
        &context,
        &stranger,
        &taken.code,
        &into,
        &hosts.root.join("arrived"),
        None,
        MOVE,
    )
    .expect_err("refused");

    assert_eq!(
        error.refusal_code(),
        Some("missing_prerequisite"),
        "{error}"
    );
    assert_eq!(state_of(&stranger), before);
    assert!(!hosts.root.join("arrived").exists());
}

#[test]
fn a_taken_branch_name_moves_to_a_new_one_and_no_foreign_ref_moves() {
    let hosts = Hosts::new();
    hosts.work();
    let context = context();
    let out = hosts.staging("source");
    let into = hosts.staging("target");
    let taken = capture(&context, &hosts.worktree, &hosts.target, &out, MOVE);
    send_bundle(&out, &into, &taken.code);
    let base = git(&hosts.target, &["rev-parse", "main"]);
    let renamed = "feature-moved-00000001";

    // Diverged from the moved commit.
    let tree = git(&hosts.target, &["rev-parse", "main^{tree}"]);
    let diverged = git(
        &hosts.target,
        &["commit-tree", &tree, "-p", &base, "-m", "mine"],
    );
    git(
        &hosts.target,
        &["update-ref", "refs/heads/feature", &diverged],
    );
    let before = state_of(&hosts.target);
    let arrived = hosts.root.join("arrived");
    let (imported, undo) = import(
        &context,
        &hosts.target,
        &taken.code,
        &into,
        &arrived,
        None,
        MOVE,
    )
    .expect("import");
    assert!(imported.renamed);
    assert_eq!(imported.branch, renamed);
    assert_eq!(git(&hosts.target, &["rev-parse", "feature"]), diverged);
    undo.undo().expect("undo");
    assert_eq!(state_of(&hosts.target), before);
    assert!(!arrived.exists());

    // An ancestor that is checked out.
    git(&hosts.target, &["update-ref", "refs/heads/feature", &base]);
    let other = hosts.root.join("other");
    git(
        &hosts.target,
        &[
            "worktree",
            "add",
            "-q",
            other.to_str().expect("utf-8"),
            "feature",
        ],
    );
    let (imported, undo) = import(
        &context,
        &hosts.target,
        &taken.code,
        &into,
        &arrived,
        None,
        MOVE,
    )
    .expect("import");
    assert_eq!(imported.branch, renamed);
    assert_eq!(git(&hosts.target, &["rev-parse", "feature"]), base);
    undo.undo().expect("undo");

    // The same ancestor, not checked out, is used.
    git(
        &hosts.target,
        &["worktree", "remove", other.to_str().expect("utf-8")],
    );
    let before = state_of(&hosts.target);
    let (imported, undo) = import(
        &context,
        &hosts.target,
        &taken.code,
        &into,
        &arrived,
        None,
        MOVE,
    )
    .expect("import");
    assert_eq!(imported.branch, "feature");
    assert_eq!(
        git(&hosts.target, &["rev-parse", "feature"]),
        taken.code.head
    );
    undo.undo().expect("undo");
    assert_eq!(state_of(&hosts.target), before);
}

#[test]
fn the_way_back_updates_the_kept_worktree_only_while_it_is_unchanged() {
    let hosts = Hosts::new();
    hosts.work();
    let context = context();
    let out = hosts.staging("source");
    let into = hosts.staging("target");
    let taken = capture(&context, &hosts.worktree, &hosts.target, &out, MOVE);
    send_bundle(&out, &into, &taken.code);
    let arrived = hosts.root.join("arrived");
    import(
        &context,
        &hosts.target,
        &taken.code,
        &into,
        &arrived,
        None,
        MOVE,
    )
    .expect("there");

    write(&arrived, "committed.txt", "changed on the target\n");
    git(&arrived, &["add", "committed.txt"]);
    git(&arrived, &["commit", "-q", "-m", "work on the target"]);
    std::fs::remove_file(arrived.join("untracked/deep/note.txt")).expect("delete");
    write(&arrived, "untracked/other.txt", "new on the target\n");

    let back_out = Staging::open(&hosts.root.join("staging-back-out"), DEFAULT_MOVE_LIMITS)
        .expect("staging")
        .area(MOVE_BACK)
        .expect("area");
    let back_in = Staging::open(&hosts.root.join("staging-back-in"), DEFAULT_MOVE_LIMITS)
        .expect("staging")
        .area(MOVE_BACK)
        .expect("area");
    let returned = capture(&context, &arrived, &hosts.source, &back_out, MOVE_BACK);
    send_bundle(&back_out, &back_in, &returned.code);
    let kept = Some(KeptWorktree {
        path: hosts.worktree.clone(),
        sent_digest: taken.state.digest(),
    });
    let fresh = hosts.root.join("fresh");
    let before_files = files(&hosts.worktree);
    let before_status = status(&hosts.worktree);

    let (imported, undo) = import(
        &context,
        &hosts.source,
        &returned.code,
        &back_in,
        &fresh,
        kept.clone(),
        MOVE_BACK,
    )
    .expect("back");
    assert!(imported.in_place, "{imported:?}");
    assert_eq!(imported.worktree, hosts.worktree);
    assert_eq!(carried(&hosts.worktree), files(&arrived));
    assert_eq!(status(&hosts.worktree), status(&arrived));
    assert_eq!(
        std::fs::read_to_string(hosts.worktree.join("secret.env")).expect("ignored stays"),
        "ignored content\n"
    );
    undo.undo().expect("undo");
    assert_eq!(files(&hosts.worktree), before_files);
    assert_eq!(status(&hosts.worktree), before_status);

    // As a daemon that ended during the update leaves it: one file cut off in
    // the middle, one not written yet, one still missing.
    let (_, undo) = import(
        &context,
        &hosts.source,
        &returned.code,
        &back_in,
        &fresh,
        kept.clone(),
        MOVE_BACK,
    )
    .expect("back again");
    write(&hosts.worktree, "committed.txt", "changed");
    std::fs::remove_file(hosts.worktree.join("untracked/other.txt")).expect("unwritten");
    undo.undo().expect("undo a partial update");
    assert_eq!(files(&hosts.worktree), before_files);
    assert_eq!(status(&hosts.worktree), before_status);

    // A changed kept worktree is left alone: a new branch and worktree.
    write(&hosts.worktree, "unstaged.txt", "edited after the move\n");
    let edited = files(&hosts.worktree);
    let (imported, _undo) = import(
        &context,
        &hosts.source,
        &returned.code,
        &back_in,
        &fresh,
        kept,
        MOVE_BACK,
    )
    .expect("back");
    assert!(imported.renamed && !imported.in_place, "{imported:?}");
    assert_eq!(imported.worktree, fresh);
    assert_eq!(files(&hosts.worktree), edited);
}

#[test]
fn content_that_cannot_move_is_named() {
    let hosts = Hosts::new();
    let library = hosts.root.join("library");
    std::fs::create_dir(&library).expect("dir");
    git(&library, &["init", "-q", "-b", "main"]);
    write(&library, "lib.txt", "lib\n");
    write(&library, ".gitattributes", "*.txt filter=hostile\n");
    git(&library, &["add", "-A"]);
    git(&library, &["commit", "-q", "-m", "lib"]);
    git(
        &hosts.worktree,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            library.to_str().expect("utf-8"),
            "lib",
        ],
    );
    git(&hosts.worktree, &["commit", "-q", "-m", "submodule"]);
    let context = context();
    let area = hosts.staging("source");

    // A filter the submodule's own configuration names never runs, although
    // the superproject's configuration does not show it.
    let marker = hosts.root.join("marker");
    let program = hosts.root.join("filter.sh");
    write(
        &hosts.root,
        "filter.sh",
        &format!("#!/bin/sh\necho ran >>'{}'\ncat\n", marker.display()),
    );
    set_executable(&program);
    git(
        &hosts.worktree.join("lib"),
        &[
            "config",
            "filter.hostile.clean",
            program.to_str().expect("utf-8"),
        ],
    );
    // A new file time makes git read the content again.
    write(&hosts.worktree, "lib/lib.txt", "lib\n");
    let clean = inspect(&context, &hosts.worktree, area.path()).expect("a clean submodule moves");
    assert_eq!(clean.left_behind.submodules, vec!["lib".to_owned()]);
    assert!(!marker.exists(), "a submodule filter ran");

    write(&hosts.worktree, "lib/lib.txt", "dirty\n");
    std::fs::create_dir(hosts.worktree.join("nested")).expect("dir");
    git(&hosts.worktree.join("nested"), &["init", "-q"]);
    write(&hosts.worktree, "nested/file", "x\n");
    let error = inspect(&context, &hosts.worktree, area.path()).expect_err("blocked");
    let ContentError::Blocked(blockers) = error else {
        panic!("{error}");
    };
    let codes: Vec<&str> = blockers.iter().map(|blocker| blocker.code).collect();
    assert_eq!(codes, vec!["nested_repository", "dirty_submodule"]);
}

/// A bundle whose work tree holds `name`, and the code section that names it.
fn crafted(hosts: &Hosts, name: &str, into: &Area) -> CodeSection {
    let source = &hosts.source;
    let blob_input = hosts.root.join("blob");
    std::fs::write(&blob_input, "payload\n").expect("blob");
    let blob = git(
        source,
        &["hash-object", "-w", blob_input.to_str().expect("utf-8")],
    );
    let mut entry = format!("100644 {name}\0").into_bytes();
    entry.extend(
        (0..blob.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&blob[at..at + 2], 16).expect("hex")),
    );
    let tree_input = hosts.root.join("tree");
    std::fs::write(&tree_input, entry).expect("tree");
    let tree = git(
        source,
        &[
            "hash-object",
            "-w",
            "-t",
            "tree",
            "--literally",
            tree_input.to_str().expect("utf-8"),
        ],
    );
    let head = git(source, &["rev-parse", "main"]);
    let index = git(source, &["commit-tree", &tree, "-p", &head, "-m", "index"]);
    let worktree = git(source, &["commit-tree", &tree, "-p", &index, "-m", "tree"]);
    let reference = format!("refs/pohunek/move/{MOVE}/worktree");
    git(source, &["update-ref", &reference, &worktree]);
    let bundle = hosts.root.join("crafted.bundle");
    git(
        source,
        &[
            "bundle",
            "create",
            bundle.to_str().expect("utf-8"),
            &reference,
            &format!("^{head}"),
        ],
    );
    let bytes = std::fs::read(bundle).expect("bundle");
    let code = CodeSection {
        branch: "feature".to_owned(),
        head: head.clone(),
        index_commit: index,
        worktree_commit: worktree,
        linked: None,
        intent_to_add: Vec::new(),
        private: Vec::new(),
        bundle: pohunek_daemon::checkpoint::BundlePart {
            size: bytes.len() as u64,
            sha256: sha(&bytes),
            prerequisites: vec![head],
        },
    };
    let mut writer = into
        .writer(BUNDLE_PART, code.bundle.size, &code.bundle.sha256, 0, None)
        .expect("writer");
    writer.write(&bytes).expect("write");
    writer.finish().expect("verified");
    code
}

#[test]
fn a_tree_path_that_would_leave_the_worktree_or_enter_git_is_refused() {
    for name in ["..", ".git", ".GIT", "git~1", "a/b"] {
        let hosts = Hosts::new();
        let context = context();
        let into = hosts.staging("target");
        let code = crafted(&hosts, name, &into);
        let before = state_of(&hosts.target);
        let arrived = hosts.root.join("arrived");

        let Err(error) = import(&context, &hosts.target, &code, &into, &arrived, None, MOVE) else {
            panic!("the tree entry {name} was accepted");
        };

        assert!(
            matches!(error.refusal_code(), Some("unsafe_path" | "broken_bundle")),
            "{name}: {error}"
        );
        assert_eq!(state_of(&hosts.target), before, "{name}");
        assert!(!arrived.exists(), "{name}");
    }
}

#[test]
fn a_broken_or_altered_part_leaves_the_target_as_it_was() {
    let hosts = Hosts::new();
    hosts.work();
    let context = context();
    let out = hosts.staging("source");
    let into = hosts.staging("target");
    let taken = capture(&context, &hosts.worktree, &hosts.target, &out, MOVE);
    let code = &taken.code;
    let bytes = std::fs::read(
        out.part(BUNDLE_PART, code.bundle.size, &code.bundle.sha256)
            .expect("part"),
    )
    .expect("read");
    let half = bytes.len() / 2;
    let writer = |offset, prefix: Option<&str>| {
        into.writer(
            BUNDLE_PART,
            code.bundle.size,
            &code.bundle.sha256,
            offset,
            prefix,
        )
    };

    // A broken stream keeps its prefix, which a resume has to match.
    let mut first = writer(0, None).expect("writer");
    first.write(&bytes[..half]).expect("write");
    assert_eq!(
        first.finish().expect_err("short").refusal_code(),
        Some("incomplete_part")
    );
    let received = into.received(BUNDLE_PART).expect("received").expect("some");
    assert_eq!((received.len, received.complete), (half as u64, false));
    assert_eq!(received.sha256, sha(&bytes[..half]));
    let offset = half as u64;
    assert_eq!(
        writer(offset, Some(&sha(b"other")))
            .expect_err("differs")
            .refusal_code(),
        Some("resume_mismatch")
    );
    let mut altered = writer(offset, Some(&received.sha256)).expect("resume");
    let mut rest = bytes[half..].to_vec();
    *rest.last_mut().expect("bytes") ^= 1;
    altered.write(&rest).expect("write");
    assert_eq!(
        altered.finish().expect_err("altered").refusal_code(),
        Some("digest_mismatch")
    );
    assert_eq!(into.received(BUNDLE_PART).expect("received"), None);

    send_bundle(&out, &into, code);
    let staged = into
        .part(BUNDLE_PART, code.bundle.size, &code.bundle.sha256)
        .expect("part");
    let mut changed = bytes.clone();
    changed[half] ^= 1;
    std::fs::write(staged, changed).expect("alter after receipt");
    let before = state_of(&hosts.target);
    let arrived = hosts.root.join("arrived");
    let error =
        import(&context, &hosts.target, code, &into, &arrived, None, MOVE).expect_err("refused");
    assert_eq!(error.refusal_code(), Some("digest_mismatch"), "{error}");
    assert_eq!(state_of(&hosts.target), before);
    assert!(!arrived.exists());
}

fn manifest_parts(code: CodeSection, conversation: ConversationSection) -> ManifestParts {
    ManifestParts {
        checkpoint_id: "01CHECKPOINT0000000000000".to_owned(),
        session_id: "s-01SESSION00000000000000".to_owned(),
        epoch: 0,
        source: HostRef {
            host_id: "host-a".to_owned(),
            overlay: "netbird".to_owned(),
            peer_id: "peer-a".to_owned(),
            label: "a".to_owned(),
        },
        created_at: "2026-12-22T10:00:00Z".to_owned(),
        record: serde_json::Map::from_iter([("name".to_owned(), "synthetic".into())]),
        runtime: RuntimeSection {
            runtime_id: "claude".to_owned(),
            package_id: "pohunek.runtime.claude".to_owned(),
            package_version: "2.5.0".to_owned(),
            package_digest: "0".repeat(64),
            program_version: None,
            args_digest: "1".repeat(64),
        },
        conversation,
        repository: "example.invalid/acme/app".to_owned(),
        code,
        left_behind: pohunek_daemon::checkpoint::LeftBehind::default(),
    }
}

#[test]
fn a_manifest_is_read_only_in_its_exact_form() {
    let code = CodeSection {
        branch: "feature".to_owned(),
        head: "a".repeat(40),
        index_commit: "b".repeat(40),
        worktree_commit: "c".repeat(40),
        linked: None,
        intent_to_add: Vec::new(),
        private: Vec::new(),
        bundle: pohunek_daemon::checkpoint::BundlePart {
            size: 1,
            sha256: "d".repeat(64),
            prerequisites: Vec::new(),
        },
    };
    let conversation = ConversationSection {
        handler: "jsonl-file-v1".to_owned(),
        reference: "11111111-2222-3333-4444-555555555555".to_owned(),
        records: 1,
        parts: vec![pohunek_daemon::checkpoint::ConversationPart {
            role: PartRole::Conversation,
            path: None,
            size: 1,
            sha256: "e".repeat(64),
        }],
    };
    let manifest =
        Manifest::new(manifest_parts(code.clone(), conversation.clone())).expect("a manifest");
    let (bytes, digest) = manifest.encode().expect("encode");
    assert_eq!(Manifest::decode(&bytes, &digest).expect("decode"), manifest);

    let text = String::from_utf8(bytes).expect("utf-8");
    let refused = |text: &str, digest: Option<&str>| {
        let digest = digest.map_or_else(|| sha(text.as_bytes()), str::to_owned);
        Manifest::decode(text.as_bytes(), &digest)
            .expect_err("refused")
            .refusal_code()
            .expect("a refusal")
    };
    assert_eq!(refused(&text, Some(&"0".repeat(64))), "digest_mismatch");
    assert_eq!(
        refused(&text.replace("\"format\":1", "\"format\":2"), None),
        "unknown_format"
    );
    assert_eq!(
        refused(&format!("{text} "), None),
        "invalid_manifest",
        "not canonical"
    );
    assert_eq!(
        refused(&text.replacen('{', "{\"added\":1,", 1), None),
        "invalid_manifest",
        "unknown key"
    );
    assert_eq!(
        refused(
            &text.replace("\"epoch\":0", "\"epoch\":0,\"epoch\":0"),
            None
        ),
        "invalid_manifest"
    );
    assert_eq!(
        refused(&" ".repeat(5 * 1024 * 1024), None),
        "invalid_manifest"
    );

    for path in ["../escape", "/etc/passwd", "a/../../b", ".hidden", "a//b"] {
        let mut conversation = conversation.clone();
        conversation
            .parts
            .push(pohunek_daemon::checkpoint::ConversationPart {
                role: PartRole::Companion,
                path: Some(path.to_owned()),
                size: 1,
                sha256: "e".repeat(64),
            });
        let error = Manifest::new(manifest_parts(code.clone(), conversation))
            .expect_err("an escaping companion");
        assert_eq!(error.refusal_code(), Some("unsafe_path"), "{path}");
    }
}

#[test]
fn staged_moves_keep_their_limits_and_expire() {
    let root = tempdir().expect("a temp dir");
    let limits = MoveLimits {
        max_part_bytes: 8,
        max_move_bytes: 12,
        max_staging_bytes: 16,
        max_age: Duration::from_secs(3600),
        ..DEFAULT_MOVE_LIMITS
    };
    let staging = Staging::open(&root.path().join("moves"), limits).expect("staging");
    let first = staging.area(MOVE).expect("area");
    let second = staging.area(MOVE_BACK).expect("area");
    let put = |area: &Area, name: &str, bytes: &[u8]| {
        let mut writer = area.writer(name, bytes.len() as u64, &sha(bytes), 0, None)?;
        writer.write(bytes)?;
        writer.finish()
    };
    let code = |result: Result<(), ContentError>| {
        result.expect_err("refused").refusal_code().expect("code")
    };
    assert_eq!(code(put(&first, "big", b"123456789")), "limit_exceeded");
    put(&first, "one", b"12345678").expect("fits");
    assert_eq!(code(put(&first, "two", b"12345")), "limit_exceeded");
    assert_eq!(code(put(&second, "bundle", b"123456789")), "limit_exceeded");
    put(&second, "bundle", b"12345678").expect("fits");
    let third = staging.area("01MOVE00000000000000000003").expect("area");
    assert_eq!(code(put(&third, "bundle", b"1")), "limit_exceeded");
    let mut longer = third.writer("x", 0, &sha(b""), 0, None).expect("writer");
    assert_eq!(code(longer.write(b"1")), "limit_exceeded");
    assert_eq!(
        staging
            .area("../escape")
            .expect_err("a path")
            .refusal_code(),
        Some("invalid_id")
    );

    let now = SystemTime::now();
    assert!(staging.expire(now, &|_| false).expect("expire").is_empty());
    let later = now + Duration::from_secs(7200);
    let mut removed = staging.expire(later, &|id| id == MOVE).expect("expire");
    removed.sort();
    assert_eq!(
        removed,
        vec![
            MOVE_BACK.to_owned(),
            "01MOVE00000000000000000003".to_owned()
        ]
    );
    assert!(first.path().is_dir());
}

fn transfer_of(runtime: &str) -> Transfer {
    let directory = workspace_root().join("runtime-packages").join(runtime);
    let bytes = build_directory_archive(&directory, &Limits::DEFAULT).expect("the package builds");
    let archive = read_archive(&bytes, &Limits::DEFAULT).expect("the archive reads");
    definition_from_archive(archive.entries(), archive.digest())
        .expect("the daemon accepts the package")
        .transfer()
        .expect("the package declares [transfer]")
        .clone()
}

const REFERENCE: &str = "11111111-2222-3333-4444-555555555555";

/// Sends every conversation part from one area to another.
fn send_conversation(from: &Area, to: &Area, section: &ConversationSection) {
    for (index, part) in section.parts.iter().enumerate() {
        let name = format!("conversation-{index}");
        let path = from.part(&name, part.size, &part.sha256).expect("part");
        let mut writer = to
            .writer(&name, part.size, &part.sha256, 0, None)
            .expect("writer");
        writer
            .write(&std::fs::read(path).expect("read"))
            .expect("write");
        writer.finish().expect("verified");
    }
}

fn homes() -> (tempfile::TempDir, PathBuf) {
    let guard = tempdir().expect("a temp dir");
    let root = guard.path().canonicalize().expect("canonical");
    for name in ["source-home", "target-home", "work tree_1"] {
        std::fs::create_dir(root.join(name)).expect("dir");
    }
    (guard, root)
}

fn areas(root: &Path) -> (Area, Area) {
    let area = |name: &str| {
        Staging::open(&root.join(name), DEFAULT_MOVE_LIMITS)
            .expect("staging")
            .area(MOVE)
            .expect("area")
    };
    (area("out"), area("in"))
}

#[test]
fn a_claude_conversation_arrives_byte_identical_and_only_once() {
    let (_guard, root) = homes();
    let source = root.join("source-home");
    let target = root.join("target-home");
    let cwd = root.join("work tree_1");
    let transfer = transfer_of("claude");
    let conversation = format!(
        "{{\"type\":\"summary\"}}\n{{\"sessionId\":\"{REFERENCE}\",\"cwd\":\"/old/place\"}}\n"
    );
    let folder = "projects/-old-place";
    write(
        &source,
        &format!("{folder}/{REFERENCE}.jsonl"),
        &format!("{conversation}{{\"torn"),
    );
    write(
        &source,
        &format!("{folder}/{REFERENCE}/tool-results/toolu_1.txt"),
        "a large tool output\n",
    );
    // Login files sit beside the conversations and are never selected.
    write(&source, ".credentials.json", "{}\n");
    write(&source, &format!("{folder}/.credentials.json"), "{}\n");
    let (out, into) = areas(&root);

    let section = export_conversation(&transfer, &source, REFERENCE, &out).expect("export");
    assert_eq!(section.records, 2);
    assert_eq!(
        section
            .parts
            .iter()
            .map(|part| part.path.as_deref())
            .collect::<Vec<_>>(),
        vec![None, Some("tool-results/toolu_1.txt")]
    );
    send_conversation(&out, &into, &section);

    let installed =
        install_conversation(&transfer, &target, &cwd, &section, &into).expect("install");
    let encoded: String = cwd
        .to_str()
        .expect("utf-8")
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let at = target.join("projects").join(encoded);
    assert_eq!(installed.file, at.join(format!("{REFERENCE}.jsonl")));
    assert_eq!(
        std::fs::read_to_string(&installed.file).expect("installed"),
        conversation
    );
    assert_eq!(
        std::fs::read_to_string(at.join(REFERENCE).join("tool-results/toolu_1.txt"))
            .expect("companion"),
        "a large tool output\n"
    );
    installed.undo().expect("undo");
    assert!(!at.exists());

    // A link where the folder would be leads outside the runtime's tree.
    let outside = root.join("elsewhere");
    std::fs::create_dir(&outside).expect("dir");
    std::os::unix::fs::symlink(&outside, &at).expect("symlink");
    let error =
        install_conversation(&transfer, &target, &cwd, &section, &into).expect_err("a link");
    assert_eq!(error.refusal_code(), Some("unsafe_path"), "{error}");
    assert_eq!(std::fs::read_dir(&outside).expect("list").count(), 0);
    std::fs::remove_file(&at).expect("remove the link");

    // Another folder of the target holds the reference: a second copy would
    // make resume fail.
    write(
        &target,
        &format!("projects/-somewhere/{REFERENCE}.jsonl"),
        "{}\n",
    );
    let error =
        install_conversation(&transfer, &target, &cwd, &section, &into).expect_err("a second copy");
    assert_eq!(error.refusal_code(), Some("conversation_exists"));
    assert!(!at.exists());
}

#[test]
fn codex_and_pi_get_their_own_folder_and_only_a_declared_header_changes() {
    let (_guard, root) = homes();
    let source = root.join("source-home");
    let target = root.join("target-home");
    let cwd = root.join("work tree_1");
    let new_cwd = cwd.to_str().expect("utf-8");

    let codex_header = |cwd: &str| {
        format!(
            "{{\"timestamp\":\"2026-12-01T08:09:10.123Z\",\"type\":\"session_meta\",\
             \"payload\":{{\"id\":\"{REFERENCE}\", \"timestamp\":\"2026-12-01T08:09:10.123Z\",\
             \"cwd\":\"{cwd}\"}}}}\n"
        )
    };
    let body = "{\"type\":\"turn_context\",\"payload\":{\"cwd\":\"/old/place\"}}\n";
    let pi_header = |cwd: &str| {
        format!(
            "{{\"type\":\"session\",\"version\":3,\"id\":\"{REFERENCE}\",\
             \"timestamp\":\"2026-12-01T08:09:10.123Z\",\"cwd\":\"{cwd}\"}}\n"
        )
    };
    let pi_cwd_folder = format!("--{}--", new_cwd.trim_start_matches('/').replace('/', "-"));
    let cases = [
        (
            "codex",
            format!("sessions/2026/12/01/rollout-2026-12-01T09-09-10-{REFERENCE}.jsonl"),
            format!("sessions/2026/12/01/rollout-2026-12-01T08-09-10-{REFERENCE}.jsonl"),
            format!("{}{body}", codex_header("/old/place")),
            format!("{}{body}", codex_header("/old/place")),
        ),
        (
            "pi",
            format!("sessions/--old-place--/2026-12-01T08-09-10-123Z_{REFERENCE}.jsonl"),
            format!("sessions/{pi_cwd_folder}/2026-12-01T08-09-10-123Z_{REFERENCE}.jsonl"),
            format!("{}{body}", pi_header("/old/place")),
            format!("{}{body}", pi_header(new_cwd)),
        ),
    ];
    for (runtime, from, to, sent, expected) in cases {
        let transfer = transfer_of(runtime);
        let home = source.join(runtime);
        let into_home = target.join(runtime);
        write(&home, &from, &sent);
        write(&home, "auth.json", "{}\n");
        let (out, into) = areas(&root.join(format!("areas-{runtime}")));
        let section = export_conversation(&transfer, &home, REFERENCE, &out).expect("export");
        assert_eq!(section.parts.len(), 1, "{runtime}");
        send_conversation(&out, &into, &section);
        let installed =
            install_conversation(&transfer, &into_home, &cwd, &section, &into).expect("install");
        assert_eq!(installed.file, into_home.join(&to), "{runtime}");
        assert_eq!(
            std::fs::read_to_string(&installed.file).expect("installed"),
            expected,
            "{runtime}"
        );
    }
    assert_eq!(
        transfer_of("codex").resume_cwd_args("/x"),
        vec!["--cd".to_owned(), "/x".to_owned()]
    );
    assert!(transfer_of("claude").resume_cwd_args("/x").is_empty());
}

#[test]
fn a_link_or_a_hostile_declaration_never_selects_a_file_outside_the_conversation() {
    let (_guard, root) = homes();
    let source = root.join("source-home");
    let transfer = transfer_of("claude");
    let outside = root.join("outside");
    write(&outside, "secret", "not a conversation\n");
    write(
        &source,
        &format!("projects/-p/{REFERENCE}.jsonl"),
        &format!("{{\"sessionId\":\"{REFERENCE}\"}}\n"),
    );
    std::fs::create_dir_all(source.join(format!("projects/-p/{REFERENCE}"))).expect("dir");
    std::os::unix::fs::symlink(
        outside.join("secret"),
        source.join(format!("projects/-p/{REFERENCE}/leak.txt")),
    )
    .expect("symlink");
    let (out, _into) = areas(&root);
    let error = export_conversation(&transfer, &source, REFERENCE, &out).expect_err("a link");
    assert_eq!(error.refusal_code(), Some("unsafe_path"));
    for reference in ["../../auth", "a/b/c/d/e", ".credentials"] {
        let error = export_conversation(&transfer, &source, reference, &out)
            .expect_err("not an identifier");
        assert_eq!(error.refusal_code(), Some("invalid_id"), "{reference}");
    }

    let package = workspace_root().join("runtime-packages/claude/runtime.toml");
    let declared = std::fs::read_to_string(package).expect("descriptor");
    for (from, to) in [
        ("dir = \"projects\"\nfile_name", "dir = \".\"\nfile_name"),
        ("\"{reference}.jsonl\"\nfolder", "\"auth.json\"\nfolder"),
        (
            "\"{reference}.jsonl\"\nfolder",
            "\"{reference}.json\"\nfolder",
        ),
        ("[\"{reference}/\"]", "[\"../\"]"),
    ] {
        let hostile = declared.replace(from, to);
        assert_ne!(hostile, declared, "{to}");
        let directory = root.join("package");
        std::fs::create_dir_all(&directory).expect("dir");
        for name in ["runtime.toml", "detect.toml"] {
            std::fs::copy(
                workspace_root().join("runtime-packages/claude").join(name),
                directory.join(name),
            )
            .expect("copy");
        }
        std::fs::create_dir_all(directory.join("bin")).expect("bin");
        std::fs::copy(
            workspace_root().join("runtime-packages/claude/bin/claude-accounts"),
            directory.join("bin/claude-accounts"),
        )
        .expect("copy");
        std::fs::write(directory.join("runtime.toml"), hostile).expect("write");
        let bytes =
            build_directory_archive(&directory, &Limits::DEFAULT).expect("the archive builds");
        let archive = read_archive(&bytes, &Limits::DEFAULT).expect("reads");
        assert!(
            definition_from_archive(archive.entries(), archive.digest()).is_err(),
            "{to}"
        );
    }
}

#[test]
fn a_start_time_from_the_conversation_cannot_shape_a_path() {
    let (_guard, root) = homes();
    let cwd = root.join("work tree_1");
    for (index, time) in ["../../../../escape", "2026-12-01T08:09:10/../..Z", ".."]
        .into_iter()
        .enumerate()
    {
        let transfer = transfer_of("codex");
        let home = root.join(format!("source-home/{index}"));
        write(
            &home,
            &format!("sessions/2026/12/01/rollout-2026-12-01T08-09-10-{REFERENCE}.jsonl"),
            &format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{REFERENCE}\",\
                 \"timestamp\":\"{time}\",\"cwd\":\"/old\"}}}}\n"
            ),
        );
        let (out, into) = areas(&root.join(format!("areas-{index}")));
        let section = export_conversation(&transfer, &home, REFERENCE, &out).expect("export");
        send_conversation(&out, &into, &section);
        let target = root.join(format!("target-home/{index}"));
        let error = install_conversation(&transfer, &target, &cwd, &section, &into)
            .expect_err("a hostile time");
        assert_eq!(error.refusal_code(), Some("broken_conversation"), "{time}");
        assert!(!target.join("sessions").exists(), "{time}");
    }
}

#[test]
fn a_program_of_an_alternate_object_store_never_runs() {
    let hosts = Hosts::new();
    hosts.work();
    let shared = hosts.root.join("shared");
    git(
        &hosts.root,
        &["clone", "-q", "--shared", "target", "shared"],
    );
    let context = context();
    let out = hosts.staging("source");
    let into = hosts.staging("target");
    let marker = hosts.root.join("marker");
    install_hostile(&shared, &marker);

    let taken = capture(&context, &hosts.worktree, &shared, &out, MOVE);
    send_bundle(&out, &into, &taken.code);
    import(
        &context,
        &shared,
        &taken.code,
        &into,
        &hosts.root.join("arrived"),
        None,
        MOVE,
    )
    .expect("import");

    assert!(!marker.exists(), "a repository program ran");
}

#[test]
fn large_file_content_of_a_kept_worktree_is_never_replaced_by_its_pointer() {
    let hosts = Hosts::new();
    let large = "the large content\n";
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {}\n",
        sha(large.as_bytes()),
        large.len()
    );
    write(&hosts.worktree, ".gitattributes", "*.bin filter=lfs\n");
    write(&hosts.worktree, "asset.bin", &pointer);
    git(&hosts.worktree, &["add", "-A"]);
    git(&hosts.worktree, &["commit", "-q", "-m", "large file"]);
    write(&hosts.worktree, "asset.bin", large);
    let context = context();
    let out = hosts.staging("source");
    let into = hosts.staging("target");
    let taken = capture(&context, &hosts.worktree, &hosts.target, &out, MOVE);
    assert_eq!(taken.left_behind.lfs, vec!["asset.bin".to_owned()]);
    send_bundle(&out, &into, &taken.code);
    let arrived = hosts.root.join("arrived");
    import(
        &context,
        &hosts.target,
        &taken.code,
        &into,
        &arrived,
        None,
        MOVE,
    )
    .expect("there");
    write(&arrived, "asset.bin", "changed on the target\n");

    let area = |name: &str| {
        Staging::open(&hosts.root.join(name), DEFAULT_MOVE_LIMITS)
            .expect("staging")
            .area(MOVE_BACK)
            .expect("area")
    };
    let (back_out, back_in) = (area("back-out"), area("back-in"));
    let returned = capture(&context, &arrived, &hosts.source, &back_out, MOVE_BACK);
    send_bundle(&back_out, &back_in, &returned.code);
    let (imported, _undo) = import(
        &context,
        &hosts.source,
        &returned.code,
        &back_in,
        &hosts.root.join("fresh"),
        Some(KeptWorktree {
            path: hosts.worktree.clone(),
            sent_digest: taken.state.digest(),
        }),
        MOVE_BACK,
    )
    .expect("back");

    assert!(!imported.in_place, "{imported:?}");
    assert_eq!(
        std::fs::read_to_string(hosts.worktree.join("asset.bin")).expect("kept"),
        large
    );
}

/// The permission bits of `path` below `root`.
fn mode_of(root: &Path, path: &str) -> u32 {
    std::fs::metadata(root.join(path))
        .expect("metadata")
        .permissions()
        .mode()
        & 0o777
}

fn set_mode(root: &Path, path: &str, mode: u32) {
    std::fs::set_permissions(root.join(path), std::fs::Permissions::from_mode(mode))
        .expect("chmod");
}

#[test]
fn a_file_closed_to_others_arrives_closed() {
    let hosts = Hosts::new();
    write(&hosts.worktree, "key.local", "invented\n");
    set_mode(&hosts.worktree, "key.local", 0o600);
    write(&hosts.worktree, "unstaged.txt", "changed\n");
    set_mode(&hosts.worktree, "unstaged.txt", 0o640);
    write(&hosts.worktree, "open.txt", "open\n");
    set_mode(&hosts.worktree, "open.txt", 0o644);
    let context = context();
    let out = hosts.staging("source");
    let into = hosts.staging("target");
    let taken = capture(&context, &hosts.worktree, &hosts.target, &out, MOVE);
    send_bundle(&out, &into, &taken.code);
    let arrived = hosts.root.join("arrived");

    import(
        &context,
        &hosts.target,
        &taken.code,
        &into,
        &arrived,
        None,
        MOVE,
    )
    .expect("import");

    assert_eq!(mode_of(&arrived, "key.local"), 0o600);
    assert_eq!(mode_of(&arrived, "unstaged.txt"), 0o640);
    assert_eq!(mode_of(&arrived, "open.txt") & 0o400, 0o400);
}

#[test]
fn an_undone_way_back_gives_the_kept_files_their_permissions_again() {
    let hosts = Hosts::new();
    write(&hosts.worktree, "key.local", "invented\n");
    set_mode(&hosts.worktree, "key.local", 0o600);
    let context = context();
    let out = hosts.staging("source");
    let into = hosts.staging("target");
    let taken = capture(&context, &hosts.worktree, &hosts.target, &out, MOVE);
    send_bundle(&out, &into, &taken.code);
    let arrived = hosts.root.join("arrived");
    import(
        &context,
        &hosts.target,
        &taken.code,
        &into,
        &arrived,
        None,
        MOVE,
    )
    .expect("there");

    write(&arrived, "key.local", "changed\n");
    let back_out = Staging::open(&hosts.root.join("staging-back-out"), DEFAULT_MOVE_LIMITS)
        .expect("staging")
        .area(MOVE_BACK)
        .expect("area");
    let back_in = Staging::open(&hosts.root.join("staging-back-in"), DEFAULT_MOVE_LIMITS)
        .expect("staging")
        .area(MOVE_BACK)
        .expect("area");
    let returned = capture(&context, &arrived, &hosts.source, &back_out, MOVE_BACK);
    send_bundle(&back_out, &back_in, &returned.code);
    let kept = Some(KeptWorktree {
        path: hosts.worktree.clone(),
        sent_digest: taken.state.digest(),
    });

    let (imported, undo) = import(
        &context,
        &hosts.source,
        &returned.code,
        &back_in,
        &hosts.root.join("fresh"),
        kept,
        MOVE_BACK,
    )
    .expect("back");
    assert!(imported.in_place, "{imported:?}");
    assert_eq!(mode_of(&hosts.worktree, "key.local"), 0o600);
    undo.undo().expect("undo");

    assert_eq!(mode_of(&hosts.worktree, "key.local"), 0o600);
}

#[test]
fn a_daemon_that_ends_after_receiving_leaves_no_kept_pack() {
    let hosts = Hosts::new();
    hosts.work();
    let context = context();
    let out = hosts.staging("source");
    let into = hosts.staging("target");
    let taken = capture(&context, &hosts.worktree, &hosts.target, &out, MOVE);
    send_bundle(&out, &into, &taken.code);
    let path = hosts.root.join("arrived");
    let path_for = move |_branch: &str| Ok(path.clone());

    let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        import_code_journaled(
            &context,
            &ImportRequest {
                repo: &hosts.target,
                move_id: MOVE,
                code: &taken.code,
                area: &into,
                prepared: None,
                kept: false,
                destination: Destination {
                    new_worktree: &path_for,
                    kept: None,
                },
            },
            &mut |_plan| panic!("the daemon ends before the plan is written down"),
        )
    }));

    ended.map(drop).expect_err("the daemon ended");
    assert_eq!(keep_files(&hosts.target), 0);
}

#[test]
fn an_ignored_folder_nobody_can_read_does_not_stop_the_way_back() {
    let hosts = Hosts::new();
    hosts.work();
    let context = context();
    let out = hosts.staging("source");
    let into = hosts.staging("target");
    let taken = capture(&context, &hosts.worktree, &hosts.target, &out, MOVE);
    send_bundle(&out, &into, &taken.code);
    let arrived = hosts.root.join("arrived");
    import(
        &context,
        &hosts.target,
        &taken.code,
        &into,
        &arrived,
        None,
        MOVE,
    )
    .expect("there");
    write(&arrived, "untracked/other.txt", "new on the target\n");
    let back_out = Staging::open(&hosts.root.join("staging-back-out"), DEFAULT_MOVE_LIMITS)
        .expect("staging")
        .area(MOVE_BACK)
        .expect("area");
    let back_in = Staging::open(&hosts.root.join("staging-back-in"), DEFAULT_MOVE_LIMITS)
        .expect("staging")
        .area(MOVE_BACK)
        .expect("area");
    let returned = capture(&context, &arrived, &hosts.source, &back_out, MOVE_BACK);
    send_bundle(&back_out, &back_in, &returned.code);
    // `build/` is ignored; a container may have left such a folder there.
    let closed = hosts.worktree.join("build/closed");
    std::fs::create_dir_all(&closed).expect("dir");
    set_mode(&hosts.worktree, "build/closed", 0o000);

    let back = import(
        &context,
        &hosts.source,
        &returned.code,
        &back_in,
        &hosts.root.join("fresh"),
        Some(KeptWorktree {
            path: hosts.worktree.clone(),
            sent_digest: taken.state.digest(),
        }),
        MOVE_BACK,
    );
    set_mode(&hosts.worktree, "build/closed", 0o700);

    let (imported, _undo) = back.expect("back");
    assert!(imported.in_place, "{imported:?}");
}
