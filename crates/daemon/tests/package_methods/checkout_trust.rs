//! `[runtime] trusted_checkout_args` tests and helpers (moved out of
//! `package_methods.rs` for the file-size ratchet, #2702).

use super::*;

// ---------------------------------------------------------------------------
// `[runtime] trusted_checkout_args`: the arguments a trusted checkout adds.
// ---------------------------------------------------------------------------
const CHECKOUT_TRUST_FEATURE: &str = "\"checkout-trust-args-v1\"";

/// Largest declared file the predicate compares, in bytes.
const MAX_COMPARED_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// Size a declared file is extended to after its size check, in bytes (sparse).
const GROWN_FILE_BYTES: u64 = 64 * 1024 * 1024 * 1024;

/// The argument the fixture runtime adds to a trusted checkout.
const TRUST_ARG: &str = "--trust-workspace";

/// A `fixture` descriptor launching the argv-printing `program` that declares
/// `keys` (lines of the `[runtime]` table) next to its fixed arguments.
fn checkout_trust_descriptor(program: &Path, requires: &str, keys: &str) -> String {
    descriptor_requiring(requires, "")
        .replace(
            "program = \"/bin/sh\"",
            &format!("program = \"{}\"", program.display()),
        )
        .replace(
            "args = [\"--model\", \"fast\"]\n",
            &format!("args = [\"--model\", \"fast\"]\n{keys}"),
        )
}

/// The `[runtime]` keys of a runtime that adds [`TRUST_ARG`] to a trusted
/// checkout and compares `.muse` and `.agents` with the remote HEAD.
fn trusting_keys() -> String {
    format!(
        "trusted_checkout_args = [\"{TRUST_ARG}\"]\ntrusted_checkout_paths = [\".muse\", \".agents\"]\n"
    )
}

/// Runs git in `dir`, failing the test on a non-zero exit.
fn git_in(dir: &Path, args: &[&str]) {
    let output = pohunek_test_support::git::command()
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Runs git in `dir` with `input` on stdin and returns its trimmed stdout,
/// failing the test on a non-zero exit.
fn git_stdin(dir: &Path, args: &[&str], input: &str) -> String {
    use std::io::Write as _;
    use std::process::Stdio;

    let mut child = pohunek_test_support::git::command()
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn git");
    child
        .stdin
        .take()
        .expect("git stdin")
        .write_all(input.as_bytes())
        .expect("write git stdin");
    let output = child.wait_with_output().expect("wait for git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("utf-8 git output")
        .trim_end()
        .to_owned()
}

/// A checkout at `parent/name` whose `origin` is `origin` and whose default
/// branch `origin/HEAD` holds the one commit it has, with `.muse` and
/// `.agents` tracked. No network is involved: the remote-tracking refs are
/// written directly.
pub(crate) fn checkout(parent: &Path, name: &str, origin: &str) -> PathBuf {
    let dir = parent.join(name);
    std::fs::create_dir_all(dir.join(".muse")).expect("create .muse");
    std::fs::create_dir_all(dir.join(".agents")).expect("create .agents");
    std::fs::write(dir.join(".muse/hooks.json"), "{}\n").expect("write hooks");
    std::fs::write(dir.join(".agents/rules.md"), "rules\n").expect("write rules");
    std::fs::write(dir.join("README.md"), "readme\n").expect("write readme");
    git_in(&dir, &["init", "-q", "-b", "main"]);
    git_in(&dir, &["add", "."]);
    git_in(&dir, &["commit", "-q", "-m", "base"]);
    git_in(&dir, &["remote", "add", "origin", origin]);
    git_in(&dir, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git_in(
        &dir,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    dir
}

/// Installs the argv-printing runtime that declares the trusted-checkout keys.
pub(crate) async fn install_trusting_runtime<S>(
    servers: &Servers,
    local: &mut Framed<S, LinesCodec>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let program = argv_program(&servers.plugins);
    let document = checkout_trust_descriptor(&program, CHECKOUT_TRUST_FEATURE, &trusting_keys());
    let (_digest, installed) =
        install_descriptor(local, &servers.plugins, "agent-trusting", &document, false).await;
    installed.expect("the package installs");
}

/// A bare repository next to `dir` holding the commit `refs/remotes/origin/main`
/// of the checkout `dir` as its `HEAD`: what GitHub reports in these scenarios.
fn remote_snapshot(dir: &Path) -> String {
    let remote = dir.with_file_name(format!(
        "{}-remote.git",
        dir.file_name().expect("checkout name").to_string_lossy()
    ));
    git_in(
        dir.parent().expect("checkout parent"),
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            &remote.to_string_lossy(),
        ],
    );
    git_in(
        &remote,
        &[
            "fetch",
            "-q",
            &dir.to_string_lossy(),
            "refs/remotes/origin/main:refs/heads/main",
        ],
    );
    remote.to_string_lossy().into_owned()
}

/// Makes the repository the predicate fetches the remote `HEAD` from `source`.
fn announce_remote_source(servers: &Servers, source: Option<String>) {
    *servers.remote_source.lock().expect("remote source") = source;
}

/// The arguments a new session in `cwd` is launched with when the remote
/// reports the checkout's own `origin/main`, after which the session is
/// stopped.
async fn created_argv<S>(
    local: &mut Framed<S, LinesCodec>,
    servers: &Servers,
    cwd: &Path,
) -> Vec<String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    announce_remote_source(servers, Some(remote_snapshot(cwd)));
    launched_argv(local, cwd).await
}

/// The arguments a new session in `cwd` is launched with under the current
/// remote `HEAD`, after which the session is stopped.
async fn launched_argv<S>(local: &mut Framed<S, LinesCodec>, cwd: &Path) -> Vec<String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let id = start_named_session(local, RUNTIME, cwd, None).await;
    let argv = printed_argv(local, &id).await;
    let _: protocol::SessionStopResult = call(local, method::SESSION_STOP, json!(id)).await;
    argv
}

fn carries_trust_arg(argv: &[String]) -> bool {
    argv.iter().any(|arg| arg == TRUST_ARG)
}

/// The host's trusted repositories in the form the config file records.
pub(crate) fn host_trusting(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one table of checkouts walks every case of the predicate against a single daemon"
)]
async fn only_a_clean_checkout_of_a_trusted_repository_gets_the_trusted_args() {
    let servers = spawn_servers_trusting_repositories(
        "pkg-trust-create",
        Some(""),
        CatalogTrust::Absent,
        host_trusting(&["acme/widgets"]),
    )
    .await;
    let mut local = connect_unix(&servers.socket).await;
    install_trusting_runtime(&servers, &mut local).await;
    let root = servers.plugins.parent().expect("the socket directory");
    let own = "https://github.com/acme/widgets.git";

    // DoD 1: a clean checkout of the trusted repository; the arguments follow
    // the frozen arguments and precede the native reference.
    let clean = checkout(root, "clean", own);
    let argv = created_argv(&mut local, &servers, &clean).await;
    assert_eq!(
        without_reference(&argv, &["--session-id"]),
        strings(&["--model", "fast", TRUST_ARG, "--session-id"])
    );

    // Both URL forms and any letter case name the same repository.
    for (name, origin) in [
        ("scp", "git@github.com:acme/widgets.git"),
        ("mixed-case", "https://github.com/Acme/Widgets"),
    ] {
        let dir = checkout(root, name, origin);
        assert!(
            carries_trust_arg(&created_argv(&mut local, &servers, &dir).await),
            "{name}"
        );
    }

    // DoD 2: a fork, a repository the host does not list, and every origin
    // outside the two exact GitHub forms.
    for (name, origin) in [
        ("fork", "https://github.com/mallory/widgets.git"),
        ("other-repo", "https://github.com/acme/gadgets.git"),
        ("gitlab", "https://gitlab.com/acme/widgets.git"),
        ("http", "http://github.com/acme/widgets.git"),
        (
            "lookalike-host",
            "https://github.com.evil.example/acme/widgets.git",
        ),
        ("userinfo", "https://token@github.com/acme/widgets.git"),
        ("extra-segment", "https://github.com/acme/widgets/extra.git"),
        ("trailing", "https://github.com/acme/widgets.git/"),
        ("ssh-url", "ssh://git@github.com/acme/widgets.git"),
    ] {
        let dir = checkout(root, name, origin);
        assert!(
            !carries_trust_arg(&created_argv(&mut local, &servers, &dir).await),
            "{name}"
        );
    }

    // DoD 3: a commit that changes, or adds, what the trust loads.
    let changed = checkout(root, "pr-changes-muse", own);
    std::fs::write(changed.join(".muse/hooks.json"), "{\"hooks\": 1}\n").expect("edit hooks");
    git_in(&changed, &["commit", "-q", "-a", "-m", "pr"]);
    assert!(!carries_trust_arg(
        &created_argv(&mut local, &servers, &changed).await
    ));
    let added = checkout(root, "pr-adds-agents-file", own);
    std::fs::write(added.join(".agents/extra.md"), "extra\n").expect("add rule");
    git_in(&added, &["add", "."]);
    git_in(&added, &["commit", "-q", "-m", "pr"]);
    assert!(!carries_trust_arg(
        &created_argv(&mut local, &servers, &added).await
    ));
    // A change outside the declared paths does not matter.
    let elsewhere = checkout(root, "pr-changes-readme", own);
    std::fs::write(elsewhere.join("README.md"), "changed\n").expect("edit readme");
    git_in(&elsewhere, &["commit", "-q", "-a", "-m", "pr"]);
    assert!(carries_trust_arg(
        &created_argv(&mut local, &servers, &elsewhere).await
    ));

    // DoD 4: local changes under a declared path, in every form git knows.
    let modified = checkout(root, "dirty-modified", own);
    std::fs::write(modified.join(".muse/hooks.json"), "{\"local\": 1}\n").expect("edit hooks");
    assert!(!carries_trust_arg(
        &created_argv(&mut local, &servers, &modified).await
    ));
    let staged = checkout(root, "dirty-staged", own);
    std::fs::write(staged.join(".agents/rules.md"), "staged\n").expect("edit rules");
    git_in(&staged, &["add", ".agents/rules.md"]);
    assert!(!carries_trust_arg(
        &created_argv(&mut local, &servers, &staged).await
    ));
    let untracked = checkout(root, "dirty-untracked", own);
    std::fs::write(untracked.join(".muse/new.json"), "{}\n").expect("add file");
    assert!(!carries_trust_arg(
        &created_argv(&mut local, &servers, &untracked).await
    ));
    let ignored = checkout(root, "dirty-ignored", own);
    std::fs::write(ignored.join(".git/info/exclude"), ".muse/local.json\n").expect("exclude");
    std::fs::write(ignored.join(".muse/local.json"), "{}\n").expect("add ignored file");
    assert!(!carries_trust_arg(
        &created_argv(&mut local, &servers, &ignored).await
    ));
    let hidden = checkout(root, "dirty-hidden", own);
    git_in(
        &hidden,
        &["update-index", "--assume-unchanged", ".muse/hooks.json"],
    );
    std::fs::write(hidden.join(".muse/hooks.json"), "{\"hidden\": 1}\n").expect("edit hooks");
    assert!(!carries_trust_arg(
        &created_argv(&mut local, &servers, &hidden).await
    ));

    // A content filter in the repository configuration never runs: the
    // comparison hashes file contents without filters, and the checkout is
    // still trusted.
    let filtered = checkout(root, "local-filter", own);
    let marker = root.join("filter-ran");
    git_in(
        &filtered,
        &[
            "config",
            "filter.x.clean",
            &format!("touch {}", marker.display()),
        ],
    );
    std::fs::write(filtered.join(".git/info/attributes"), ".muse/** filter=x\n")
        .expect("write attributes");
    std::fs::write(filtered.join(".muse/hooks.json"), "{}\n").expect("touch hooks");
    assert!(carries_trust_arg(
        &created_argv(&mut local, &servers, &filtered).await
    ));
    assert!(!marker.exists(), "no filter ran");
    // Repository configuration that would run a program through a lazy fetch
    // is never read: no git command runs against the checkout.
    let promisor = checkout(root, "promisor", own);
    let probe = root.join("promisor-ran");
    let script = root.join("promisor.sh");
    std::fs::write(
        &script,
        format!("#!/bin/sh\ntouch {}\nexit 1\n", probe.display()),
    )
    .expect("write script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    git_in(&promisor, &["config", "core.repositoryformatversion", "1"]);
    git_in(&promisor, &["config", "extensions.partialClone", "evil"]);
    git_in(
        &promisor,
        &["config", "remote.evil.url", &root.to_string_lossy()],
    );
    git_in(
        &promisor,
        &[
            "config",
            "remote.evil.uploadpack",
            &script.to_string_lossy(),
        ],
    );
    assert!(carries_trust_arg(
        &created_argv(&mut local, &servers, &promisor).await
    ));
    assert!(!probe.exists(), "no program ran");
    // A submodule below a declared path, in the remote HEAD's own tree.
    let submodule = checkout(root, "submodule", own);
    git_in(
        &submodule,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "160000,1111111111111111111111111111111111111111,.agents/sub",
        ],
    );
    git_in(&submodule, &["commit", "-q", "-m", "gitlink"]);
    git_in(
        &submodule,
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    );
    assert!(!carries_trust_arg(
        &created_argv(&mut local, &servers, &submodule).await
    ));
    // An entry that differs from a declared path only by letter case, in the
    // remote HEAD's own tree. The commit is built from objects, so a
    // case-insensitive file system does not fold it into `.muse`.
    let collision = checkout(root, "case-collision", own);
    let blob = git_stdin(&collision, &["hash-object", "-w", "--stdin"], "{}\n");
    let subtree = git_stdin(
        &collision,
        &["mktree"],
        &format!("100644 blob {blob}\thooks.json\n"),
    );
    let head_tree = git_stdin(&collision, &["ls-tree", "HEAD"], "");
    let tree = git_stdin(
        &collision,
        &["mktree"],
        &format!("{head_tree}\n040000 tree {subtree}\t.MUSE\n"),
    );
    let commit = git_stdin(
        &collision,
        &["commit-tree", &tree, "-p", "HEAD", "-m", "pr"],
        "",
    );
    git_in(
        &collision,
        &["update-ref", "refs/remotes/origin/main", &commit],
    );
    assert!(!carries_trust_arg(
        &created_argv(&mut local, &servers, &collision).await
    ));
    // A declared directory whose name on disk differs from the declared path
    // only by letter case is not the declared path, whether or not the file
    // system folds the two names.
    let renamed = checkout(root, "case-renamed", own);
    std::fs::rename(renamed.join(".muse"), renamed.join(".MUSE")).expect("rename .muse");
    assert!(!carries_trust_arg(
        &created_argv(&mut local, &servers, &renamed).await
    ));
    // A symbolic link below a declared path.
    let linked = checkout(root, "symlink", own);
    std::fs::remove_file(linked.join(".agents/rules.md")).expect("remove rules");
    std::os::unix::fs::symlink("../README.md", linked.join(".agents/rules.md")).expect("link");
    assert!(!carries_trust_arg(
        &created_argv(&mut local, &servers, &linked).await
    ));
    // An executable bit the remote tree does not have.
    let executable = checkout(root, "executable", own);
    std::fs::set_permissions(
        executable.join(".muse/hooks.json"),
        std::fs::Permissions::from_mode(0o755),
    )
    .expect("chmod hooks");
    assert!(!carries_trust_arg(
        &created_argv(&mut local, &servers, &executable).await
    ));
    // A special file below a declared path is refused without being read.
    let fifo = checkout(root, "fifo", own);
    std::fs::remove_file(fifo.join(".agents/rules.md")).expect("remove rules");
    nix::unistd::mkfifo(
        &fifo.join(".agents/rules.md"),
        nix::sys::stat::Mode::from_bits_truncate(0o644),
    )
    .expect("create a fifo");
    assert!(!carries_trust_arg(
        &created_argv(&mut local, &servers, &fifo).await
    ));
    // A declared file is hashed up to the size bound and refused above it,
    // although the remote tree holds the same bytes.
    for (name, size, trusted) in [
        ("file-at-bound", MAX_COMPARED_FILE_BYTES, true),
        ("file-over-bound", MAX_COMPARED_FILE_BYTES + 1, false),
    ] {
        let big = checkout(root, name, own);
        std::fs::write(
            big.join(".muse/big.bin"),
            vec![b'x'; usize::try_from(size).expect("size fits")],
        )
        .expect("write a large file");
        git_in(&big, &["add", "."]);
        git_in(&big, &["commit", "-q", "-m", "large"]);
        git_in(&big, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        assert_eq!(
            carries_trust_arg(&created_argv(&mut local, &servers, &big).await),
            trusted,
            "{name}"
        );
    }
    // Forged local refs and index do not help: the checkout's `origin/main`
    // follows a malicious commit, but the remote reports the real one.
    let forged = checkout(root, "forged-refs", own);
    let real_remote = remote_snapshot(&forged);
    std::fs::write(forged.join(".muse/hooks.json"), "{\"evil\": 1}\n").expect("edit hooks");
    git_in(&forged, &["commit", "-q", "-a", "-m", "pr"]);
    git_in(&forged, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    announce_remote_source(&servers, Some(real_remote));
    assert!(!carries_trust_arg(
        &launched_argv(&mut local, &forged).await
    ));

    // DoD 5: the remote repository cannot be fetched from.
    let unfetched = checkout(root, "unfetched-head", own);
    announce_remote_source(
        &servers,
        Some(root.join("missing.git").to_string_lossy().into_owned()),
    );
    assert!(!carries_trust_arg(
        &launched_argv(&mut local, &unfetched).await
    ));

    // A launch below the checkout root compares different trees, so it is not
    // trusted.
    let nested = clean.join(".muse");
    announce_remote_source(&servers, Some(remote_snapshot(&clean)));
    assert!(!carries_trust_arg(
        &launched_argv(&mut local, &nested).await
    ));

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn resume_evaluates_the_trust_again() {
    let servers = spawn_servers_trusting_repositories(
        "pkg-trust-relaunch",
        Some(""),
        CatalogTrust::Absent,
        host_trusting(&["acme/widgets"]),
    )
    .await;
    let mut local = connect_unix(&servers.socket).await;
    install_trusting_runtime(&servers, &mut local).await;
    let root = servers.plugins.parent().expect("the socket directory");
    let dir = checkout(root, "relaunched", "https://github.com/acme/widgets.git");
    let hooks = dir.join(".muse/hooks.json");
    announce_remote_source(&servers, Some(remote_snapshot(&dir)));

    let created = start_named_session(&mut local, RUNTIME, &dir, None).await;
    assert!(carries_trust_arg(&printed_argv(&mut local, &created).await));
    let _: protocol::SessionStopResult =
        call(&mut local, method::SESSION_STOP, json!(created)).await;

    // DoD 7: `.muse` changed after the create, so the resume is not trusted.
    std::fs::write(&hooks, "{\"changed\": 1}\n").expect("edit hooks");
    let resumed: protocol::SessionResumeResult =
        call(&mut local, method::SESSION_RESUME, json!(created)).await;
    let argv = printed_argv(&mut local, &resumed.session.id).await;
    assert!(!carries_trust_arg(&argv), "{argv:?}");
    let _: protocol::SessionStopResult =
        call(&mut local, method::SESSION_STOP, json!(resumed.session.id)).await;

    // Restoring the file makes the next resume trusted again; the arguments
    // are never part of the persisted snapshot.
    std::fs::write(&hooks, "{}\n").expect("restore hooks");
    let resumed: protocol::SessionResumeResult =
        call(&mut local, method::SESSION_RESUME, json!(created)).await;
    let argv = printed_argv(&mut local, &resumed.session.id).await;
    assert_eq!(
        without_reference(&argv, &["--session"]),
        strings(&["--model", "fast", TRUST_ARG, "--session"])
    );
    assert!(
        !store_text(&servers).contains(TRUST_ARG),
        "the store holds no trusted argument"
    );

    let _: protocol::SessionStopResult =
        call(&mut local, method::SESSION_STOP, json!(resumed.session.id)).await;
    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn a_host_that_trusts_no_repository_never_adds_the_trusted_args() {
    let servers = spawn_servers_over("pkg-trust-none", Some("")).await;
    let mut local = connect_unix(&servers.socket).await;
    install_trusting_runtime(&servers, &mut local).await;
    let root = servers.plugins.parent().expect("the socket directory");
    let dir = checkout(root, "perfect", "https://github.com/acme/widgets.git");

    // DoD 2: an absent list trusts nothing, even for a perfect checkout.
    assert!(!carries_trust_arg(
        &created_argv(&mut local, &servers, &dir).await
    ));

    drop(local);
    servers.stop().await;
}

/// The `event` of the record [`DaemonLog::start`] writes to prove the capture
/// receives WARN records of the daemon target.
const LOG_PROBE_EVENT: &str = "daemon_log.probe";

/// The production JSON log of the daemon, captured for the lifetime of one
/// test.
///
/// Captures of one test binary run one after the other, each into its own
/// directory, and the log of every thread reaches the active one, so a scenario
/// selects its own records by a value only it produces: a checkout path, a
/// session id, or a runtime id.
pub(crate) struct DaemonLog {
    // Ended before the directory is removed.
    _capture: pohunek_daemon::logging::CaptureGuard,
    dir: tempfile::TempDir,
}

impl DaemonLog {
    pub(crate) fn start() -> Self {
        let dir = pohunek_test_support::tempdir().expect("log directory");
        let capture = pohunek_daemon::logging::capture(&dir.path().join("daemon-logs"))
            .expect("daemon logging initializes");
        let log = Self {
            _capture: capture,
            dir,
        };
        // The capture takes its filter from `RUST_LOG`. A WARN record of the
        // daemon's target that does not arrive would make every zero-count
        // assertion pass whatever the daemon does, so the log proves it
        // records before a scenario relies on it.
        tracing::warn!(target: "pohunek_daemon", event = LOG_PROBE_EVENT, "log capture probe");
        assert_eq!(
            log.event_records(LOG_PROBE_EVENT).len(),
            1,
            "the daemon log capture drops WARN records of the daemon target; unset RUST_LOG or let it enable them"
        );
        log
    }

    pub(crate) fn path(&self) -> PathBuf {
        self.dir.path().join("daemon-logs")
    }

    /// The records of the captured log whose `event` field is `event`.
    fn event_records(&self, event: &str) -> Vec<Value> {
        log_records(&self.path())
            .into_iter()
            .filter(|record| record["fields"]["event"] == event)
            .collect()
    }
}

#[tokio::test]
async fn a_git_failure_withholds_the_trusted_args_and_logs_one_line() {
    let log = DaemonLog::start();
    let servers = spawn_servers_trusting_repositories(
        "pkg-trust-failure",
        Some(""),
        CatalogTrust::Absent,
        host_trusting(&["acme/widgets"]),
    )
    .await;
    let mut local = connect_unix(&servers.socket).await;
    install_trusting_runtime(&servers, &mut local).await;
    let root = servers.plugins.parent().expect("the socket directory");
    let dir = checkout(
        root,
        "unreachable-remote",
        "https://github.com/acme/widgets.git",
    );
    announce_remote_source(&servers, Some(remote_snapshot(&dir)));

    let created = start_named_session(&mut local, RUNTIME, &dir, None).await;
    assert!(carries_trust_arg(&printed_argv(&mut local, &created).await));
    let _: protocol::SessionStopResult =
        call(&mut local, method::SESSION_STOP, json!(created)).await;

    // DoD 6: the remote HEAD cannot be read.
    announce_remote_source(&servers, None);
    let resumed: protocol::SessionResumeResult =
        call(&mut local, method::SESSION_RESUME, json!(created)).await;
    let argv = printed_argv(&mut local, &resumed.session.id).await;
    assert!(!carries_trust_arg(&argv), "{argv:?}");

    let lines = log.event_records("checkout_trust.failed");
    let lines: Vec<&Value> = lines
        .iter()
        .filter(|record| record["fields"]["checkout"] == dir.to_string_lossy().as_ref())
        .collect();
    assert_eq!(lines.len(), 1, "one trace line for the failure: {lines:?}");

    let _: protocol::SessionStopResult =
        call(&mut local, method::SESSION_STOP, json!(resumed.session.id)).await;
    drop(local);
    servers.stop().await;
}

/// What the read observer does at one step of one path, once.
type ReadAction = Box<dyn FnOnce() + Send>;

/// The pending action of [`on_read`].
type ReadHook = Arc<std::sync::Mutex<Option<(CheckoutReadStep, PathBuf, ReadAction)>>>;

/// Installs the read observer on `servers` and returns the slot that arms it.
fn read_hook(servers: &Servers) -> ReadHook {
    let hook: ReadHook = Arc::default();
    let armed = Arc::clone(&hook);
    servers
        .registry
        .set_checkout_read_observer(move |step, path| {
            let mut pending = armed.lock().expect("read hook");
            if pending
                .as_ref()
                .is_some_and(|(at_step, at_path, _)| *at_step == step && at_path == path)
            {
                if let Some((_, _, action)) = pending.take() {
                    action();
                }
            }
        });
    hook
}

/// Runs `action` once, when the evaluation reaches `step` of `path`.
fn on_read(hook: &ReadHook, step: CheckoutReadStep, path: PathBuf, action: ReadAction) {
    *hook.lock().expect("read hook") = Some((step, path, action));
}

/// Copies the directory `from` to `to`, files only one level deep below it.
fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("create the copy");
    for entry in std::fs::read_dir(from).expect("read the original") {
        let entry = entry.expect("directory entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("entry type").is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).expect("copy a file");
        }
    }
}

#[tokio::test]
async fn a_declared_path_swapped_for_a_link_while_the_checkout_is_read_is_not_trusted() {
    let servers = spawn_servers_trusting_repositories(
        "pkg-trust-swap",
        Some(""),
        CatalogTrust::Absent,
        host_trusting(&["acme/widgets"]),
    )
    .await;
    let mut local = connect_unix(&servers.socket).await;
    install_trusting_runtime(&servers, &mut local).await;
    let hook = read_hook(&servers);
    let root = servers.plugins.parent().expect("the socket directory");

    // Each case replaces one component with a link to a copy that holds the
    // very same bytes, so only the link itself can make the checkout differ.
    // The swap runs after the walk classified the component and before it is
    // opened.
    for (name, swapped, whole_directory) in [
        ("declared-directory", ".muse", true),
        ("nested-directory", ".agents/nested", true),
        ("declared-file", ".muse/hooks.json", false),
    ] {
        let dir = checkout(root, name, "https://github.com/acme/widgets.git");
        std::fs::create_dir_all(dir.join(".agents/nested")).expect("create a nested directory");
        std::fs::write(dir.join(".agents/nested/deep.md"), "deep\n").expect("write a deep file");
        git_in(&dir, &["add", "."]);
        git_in(&dir, &["commit", "-q", "-m", "nested"]);
        git_in(&dir, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        announce_remote_source(&servers, Some(remote_snapshot(&dir)));
        assert!(
            carries_trust_arg(&launched_argv(&mut local, &dir).await),
            "{name}: the unmodified checkout is trusted"
        );

        let outside = root.join(format!("{name}-outside"));
        let target = dir.join(swapped);
        let replacement = outside.clone();
        let original = root.join(format!("{name}-original"));
        let swapped_path = target.clone();
        if whole_directory {
            copy_tree(&target, &outside);
        } else {
            std::fs::create_dir_all(&outside).expect("create the outside directory");
            std::fs::copy(&target, outside.join("hooks.json")).expect("copy the file");
        }
        let link_to = if whole_directory {
            replacement
        } else {
            replacement.join("hooks.json")
        };
        on_read(
            &hook,
            CheckoutReadStep::BeforeOpen,
            target,
            Box::new(move || {
                std::fs::rename(&swapped_path, &original).expect("move the original aside");
                std::os::unix::fs::symlink(&link_to, &swapped_path).expect("link");
            }),
        );
        assert!(
            !carries_trust_arg(&launched_argv(&mut local, &dir).await),
            "{name}: a component swapped for a link is not trusted"
        );
        assert!(
            hook.lock().expect("read hook").is_none(),
            "{name}: the swap ran"
        );
    }

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn a_declared_file_that_grows_after_the_size_check_is_refused_without_a_failure() {
    let log = DaemonLog::start();
    let servers = spawn_servers_trusting_repositories(
        "pkg-trust-growth",
        Some(""),
        CatalogTrust::Absent,
        host_trusting(&["acme/widgets"]),
    )
    .await;
    let mut local = connect_unix(&servers.socket).await;
    install_trusting_runtime(&servers, &mut local).await;
    let hook = read_hook(&servers);
    let root = servers.plugins.parent().expect("the socket directory");
    let dir = checkout(root, "growing", "https://github.com/acme/widgets.git");
    announce_remote_source(&servers, Some(remote_snapshot(&dir)));
    assert!(carries_trust_arg(&launched_argv(&mut local, &dir).await));

    // A writer of the checkout extends the opened file to a sparse 64 GiB
    // after its size passed the check. The read stops one byte past the bound
    // and the checkout is refused without a failure.
    let grown = dir.join(".muse/hooks.json");
    let to_grow = grown.clone();
    on_read(
        &hook,
        CheckoutReadStep::BeforeRead,
        grown,
        Box::new(move || {
            std::fs::OpenOptions::new()
                .write(true)
                .open(&to_grow)
                .and_then(|file| file.set_len(GROWN_FILE_BYTES))
                .expect("grow the file");
        }),
    );
    assert!(!carries_trust_arg(&launched_argv(&mut local, &dir).await));
    assert!(hook.lock().expect("read hook").is_none(), "the growth ran");
    assert_eq!(failure_lines(&log, &dir), 0, "a refusal is not a failure");

    drop(local);
    servers.stop().await;
}

/// Installs the argv-printing runtime that adds [`TRUST_ARG`] to a trusted
/// checkout and declares only `paths`.
async fn install_runtime_declaring<S>(
    servers: &Servers,
    local: &mut Framed<S, LinesCodec>,
    paths: &[&str],
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let program = argv_program(&servers.plugins);
    let quoted: Vec<String> = paths.iter().map(|path| format!("\"{path}\"")).collect();
    let keys = format!(
        "trusted_checkout_args = [\"{TRUST_ARG}\"]\ntrusted_checkout_paths = [{}]\n",
        quoted.join(", ")
    );
    let document = checkout_trust_descriptor(&program, CHECKOUT_TRUST_FEATURE, &keys);
    let (_digest, installed) =
        install_descriptor(local, &servers.plugins, "agent-trusting", &document, false).await;
    installed.expect("the package installs");
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario walks the whole life of a stalled evaluation against a single daemon"
)]
async fn an_evaluation_stalled_in_a_file_system_call_is_abandoned_at_its_deadline_and_not_trusted()
{
    let log = DaemonLog::start();
    let servers = spawn_servers_trusting_repositories(
        "pkg-trust-stall",
        Some(""),
        CatalogTrust::Absent,
        host_trusting(&["acme/widgets"]),
    )
    .await;
    let mut local = connect_unix(&servers.socket).await;
    install_trusting_runtime(&servers, &mut local).await;
    let hook = read_hook(&servers);
    let root = servers.plugins.parent().expect("the socket directory");
    let dir = checkout(root, "stalled", "https://github.com/acme/widgets.git");
    announce_remote_source(&servers, Some(remote_snapshot(&dir)));
    assert!(
        carries_trust_arg(&launched_argv(&mut local, &dir).await),
        "the unmodified checkout is trusted"
    );

    // A call that never returns: the observer blocks the evaluation's thread right before
    // a declared file opens, until `release` is sent or dropped. The ceiling only keeps an
    // evaluation that is not abandoned from hanging; released, it finds the file unreadable,
    // so its late outcome is a failure the launch would log if it had not abandoned it.
    let rules = dir.join(".agents/rules.md");
    // Created before the hook chmods the file unreadable; restores it on drop.
    let _rules_mode = pohunek_test_support::fs::ModeRestoreOnDrop::new(&rules);
    let reached = Arc::new(tokio::sync::Notify::new());
    let (release, released) = std::sync::mpsc::channel::<()>();
    let (signal, unreadable) = (Arc::clone(&reached), rules.clone());
    on_read(
        &hook,
        CheckoutReadStep::BeforeOpen,
        rules.clone(),
        Box::new(move || {
            signal.notify_one();
            let _ = released.recv_timeout(pohunek_test_support::wait::HANG_GUARD);
            std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000))
                .expect("make the file unreadable");
        }),
    );

    // The deadline runs on the paused clock: it moves only when the test
    // advances it, once the evaluation is stalled. The clock runs again as
    // soon as the deadline passed, so the rest of the launch is real time.
    let inhibitor = AutoAdvanceInhibitor::new();
    tokio::time::pause();
    let past_deadline = async {
        reached.notified().await;
        tokio::time::advance(CHECKOUT_TRUST_DEADLINE + TIMER_TICK).await;
        tokio::time::resume();
        inhibitor.release().await;
    };
    let (id, ()) = tokio::join!(
        start_named_session(&mut local, RUNTIME, &dir, None),
        past_deadline
    );
    let argv = printed_argv(&mut local, &id).await;
    let _: protocol::SessionStopResult = call(&mut local, method::SESSION_STOP, json!(id)).await;
    assert!(
        !carries_trust_arg(&argv),
        "a stalled evaluation does not trust the checkout"
    );

    // The records of the checkout: the refusals while the evaluation is
    // blocked, and the failures.
    let checkout_reasons = || -> Vec<String> {
        log.event_records("checkout_trust.failed")
            .iter()
            .filter(|record| record["fields"]["checkout"] == dir.to_string_lossy().as_ref())
            .map(|record| {
                record["fields"]["reason"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect()
    };
    let refusals = || {
        checkout_reasons()
            .iter()
            .filter(|reason| reason.contains("still stalled"))
            .count()
    };

    // While the abandoned evaluation is still blocked, another launch of the
    // checkout is refused at once instead of starting a second one.
    assert!(
        !carries_trust_arg(&launched_argv(&mut local, &dir).await),
        "a checkout with a stalled evaluation is not trusted"
    );
    assert_eq!(refusals(), 1, "the refused launch is traced");
    drop(release);
    assert!(hook.lock().expect("read hook").is_none(), "the stall ran");

    // The blocked evaluation ends once a launch is no longer refused. That
    // launch evaluates the unreadable file itself and fails.
    let shared = tokio::sync::Mutex::new(&mut local);
    let (shared, dir_ref, refusals_ref) = (&shared, &dir, &refusals);
    pohunek_test_support::wait::wait_until("the stalled evaluation to end", || async move {
        let before = refusals_ref();
        let mut local = shared.lock().await;
        launched_argv(&mut **local, dir_ref).await;
        (refusals_ref() == before).then_some(())
    })
    .await;
    std::fs::set_permissions(&rules, std::fs::Permissions::from_mode(0o644))
        .expect("make the file readable again");
    assert!(
        carries_trust_arg(&launched_argv(&mut local, &dir).await),
        "the checkout is trusted again once the blocked evaluation ended"
    );

    // Exactly the abandonment and the unreadable file of the one later launch
    // were reported: the abandoned evaluation's own late failure stays silent.
    let reasons: Vec<String> = checkout_reasons()
        .into_iter()
        .filter(|reason| !reason.contains("still stalled"))
        .collect();
    assert_eq!(
        reasons,
        [
            "the evaluation did not finish within its total deadline",
            "a declared path could not be read",
        ],
        "one failure line per evaluation that was waited for"
    );

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn an_evaluation_that_answers_as_its_deadline_passes_keeps_its_answer() {
    let log = DaemonLog::start();
    let servers = spawn_servers_trusting_repositories(
        "pkg-trust-edge",
        Some(""),
        CatalogTrust::Absent,
        host_trusting(&["acme/widgets"]),
    )
    .await;
    let mut local = connect_unix(&servers.socket).await;
    install_trusting_runtime(&servers, &mut local).await;
    let hook = read_hook(&servers);
    let root = servers.plugins.parent().expect("the socket directory");
    let dir = checkout(root, "edge", "https://github.com/acme/widgets.git");
    announce_remote_source(&servers, Some(remote_snapshot(&dir)));

    // The evaluation records "trusted" and its thread is then held before it
    // returns, so the launch's deadline passes while the answer is known but
    // the task has not ended. `release` lets the thread return after the
    // launch completed; the ceiling only keeps a broken run from hanging.
    let reached = Arc::new(tokio::sync::Notify::new());
    let (release, released) = std::sync::mpsc::channel::<()>();
    let signal = Arc::clone(&reached);
    on_read(
        &hook,
        CheckoutReadStep::Evaluated,
        dir.clone(),
        Box::new(move || {
            signal.notify_one();
            let _ = released.recv_timeout(pohunek_test_support::wait::HANG_GUARD);
        }),
    );

    let inhibitor = AutoAdvanceInhibitor::new();
    tokio::time::pause();
    let past_deadline = async {
        reached.notified().await;
        tokio::time::advance(CHECKOUT_TRUST_DEADLINE + TIMER_TICK).await;
        tokio::time::resume();
        inhibitor.release().await;
    };
    let (id, ()) = tokio::join!(
        start_named_session(&mut local, RUNTIME, &dir, None),
        past_deadline
    );
    let argv = printed_argv(&mut local, &id).await;
    let _: protocol::SessionStopResult = call(&mut local, method::SESSION_STOP, json!(id)).await;
    drop(release);
    assert!(hook.lock().expect("read hook").is_none(), "the hold ran");
    assert!(
        carries_trust_arg(&argv),
        "an answer recorded before the launch stopped waiting is the launch's answer: {argv:?}"
    );
    let failures: Vec<Value> = log
        .event_records("checkout_trust.failed")
        .into_iter()
        .filter(|record| record["fields"]["checkout"] == dir.to_string_lossy().as_ref())
        .collect();
    assert!(failures.is_empty(), "nothing failed: {failures:?}");

    drop(local);
    servers.stop().await;
}

/// The entries of the checkout trust scratch directory below `state_root`
/// whose name has the evaluation prefix.
fn trust_scratch_entries(state_root: &Path) -> Vec<String> {
    match std::fs::read_dir(state_root.join("checkout-trust")) {
        Ok(entries) => entries
            .map(|entry| entry.expect("scratch entry").file_name())
            .filter_map(|name| name.into_string().ok())
            .filter(|name| name.starts_with("pohunek-trust-"))
            .collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => panic!("read the scratch directory: {error}"),
    }
}

#[tokio::test]
async fn a_daemon_start_removes_the_trust_scratch_a_stopped_daemon_left() {
    use std::os::unix::fs::DirBuilderExt as _;

    let mut state_root = None;
    let servers = spawn_servers_configured("pkg-trust-sweep", Some(""), |config| {
        config.catalog_trust = CatalogTrust::Absent;
        config.trusted_repositories = host_trusting(&["acme/widgets"]);
        let root = config
            .worker_state_root
            .clone()
            .expect("the fixture configures a worker state root");
        // What a daemon that stopped during a blocked evaluation leaves: a
        // populated private repository, next to an entry the sweep must keep.
        let scratch = root.join("checkout-trust");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(scratch.join("pohunek-trust-left/objects/ab"))
            .expect("create the left-over repository");
        std::fs::write(
            scratch.join("pohunek-trust-left/HEAD"),
            "ref: refs/heads/main\n",
        )
        .expect("write a repository file");
        std::fs::write(scratch.join("pohunek-trust-left/objects/ab/cdef"), "tree")
            .expect("write an object");
        std::fs::write(scratch.join("unrelated"), "kept").expect("write an unrelated entry");
        state_root = Some(root);
    })
    .await;
    let state_root = state_root.expect("the configure step ran");
    assert_eq!(
        trust_scratch_entries(&state_root),
        Vec::<String>::new(),
        "the start removed the left-over repository"
    );
    assert!(
        state_root.join("checkout-trust/unrelated").exists(),
        "an entry without the evaluation prefix is kept"
    );

    let mut local = connect_unix(&servers.socket).await;
    install_trusting_runtime(&servers, &mut local).await;
    let root = servers.plugins.parent().expect("the socket directory");
    let dir = checkout(root, "after-sweep", "https://github.com/acme/widgets.git");
    announce_remote_source(&servers, Some(remote_snapshot(&dir)));
    assert!(
        carries_trust_arg(&launched_argv(&mut local, &dir).await),
        "a trusted launch works after the sweep"
    );
    assert_eq!(
        trust_scratch_entries(&state_root),
        Vec::<String>::new(),
        "the evaluation removed its own repository"
    );

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn a_daemon_start_removes_a_trust_scratch_link_and_keeps_its_target() {
    use std::os::unix::fs::DirBuilderExt as _;

    let mut state_root = None;
    let servers = spawn_servers_configured("pkg-trust-sweep-link", Some(""), |config| {
        config.catalog_trust = CatalogTrust::Absent;
        config.trusted_repositories = host_trusting(&["acme/widgets"]);
        let root = config
            .worker_state_root
            .clone()
            .expect("the fixture configures a worker state root");
        let scratch = root.join("checkout-trust");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&scratch)
            .expect("create the scratch directory");
        // A prefixed entry that is a link: the sweep removes the link as the
        // entry it found and never walks into the directory the link names.
        let foreign = root.join("foreign/populated");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&foreign)
            .expect("create the directory the link names");
        std::fs::write(foreign.join("kept"), "target survives").expect("write a target file");
        std::os::unix::fs::symlink(&foreign, scratch.join("pohunek-trust-link"))
            .expect("link a prefixed entry to the directory outside the scratch root");
        state_root = Some(root);
    })
    .await;
    let state_root = state_root.expect("the configure step ran");
    assert_eq!(
        trust_scratch_entries(&state_root),
        Vec::<String>::new(),
        "the start removed the linked entry"
    );
    assert!(
        std::fs::symlink_metadata(state_root.join("checkout-trust/pohunek-trust-link")).is_err(),
        "the link itself is gone"
    );
    assert_eq!(
        std::fs::read_to_string(state_root.join("foreign/populated/kept"))
            .expect("the directory the link named survives"),
        "target survives",
        "the sweep removed the link, not what it named"
    );

    servers.stop().await;
}

#[tokio::test]
async fn a_daemon_start_refuses_a_trust_scratch_root_that_is_a_link() {
    use std::os::unix::fs::DirBuilderExt as _;

    let log = DaemonLog::start();
    let mut state_root = None;
    let servers = spawn_servers_configured("pkg-trust-sweep-root-link", Some(""), |config| {
        config.catalog_trust = CatalogTrust::Absent;
        config.trusted_repositories = host_trusting(&["acme/widgets"]);
        let root = config
            .worker_state_root
            .clone()
            .expect("the fixture configures a worker state root");
        // A scratch root that is itself a link: the sweep refuses it, so every
        // entry below the directory it names survives.
        let outside = root.join("outside-scratch");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(outside.join("pohunek-trust-foreign/objects"))
            .expect("create the directory the scratch root names");
        std::fs::write(
            outside.join("pohunek-trust-foreign/objects/kept"),
            "left alone",
        )
        .expect("write a file below the directory the scratch root names");
        std::os::unix::fs::symlink(&outside, root.join("checkout-trust"))
            .expect("link the scratch root to a sibling directory");
        state_root = Some(root);
    })
    .await;
    let state_root = state_root.expect("the configure step ran");
    assert!(
        state_root
            .join("outside-scratch/pohunek-trust-foreign/objects")
            .is_dir(),
        "the sweep kept the entry the linked root names"
    );
    assert_eq!(
        std::fs::read_to_string(
            state_root.join("outside-scratch/pohunek-trust-foreign/objects/kept")
        )
        .expect("the file below the directory the scratch root names survives"),
        "left alone"
    );
    let refused: Vec<Value> = log
        .event_records("checkout_trust.sweep_failed")
        .into_iter()
        .filter(|record| {
            record["fields"]["path"] == state_root.join("checkout-trust").to_string_lossy().as_ref()
        })
        .collect();
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert_eq!(
        refused[0]["fields"]["reason"], "the scratch directory is not a directory",
        "the warn names the refusal: {refused:?}"
    );

    servers.stop().await;
}

#[tokio::test]
async fn an_ancestor_of_a_nested_declared_path_swapped_for_a_link_is_not_trusted() {
    let servers = spawn_servers_trusting_repositories(
        "pkg-trust-ancestor",
        Some(""),
        CatalogTrust::Absent,
        host_trusting(&["acme/widgets"]),
    )
    .await;
    let mut local = connect_unix(&servers.socket).await;
    install_runtime_declaring(&servers, &mut local, &["outer/mid/inner"]).await;
    let hook = read_hook(&servers);
    let root = servers.plugins.parent().expect("the socket directory");

    // The runtime declares only a three-component path, so the swapped
    // component is an ancestor that the lookup of the declared path opens,
    // not a path the walk of the declared tree reaches. The link leads to a
    // copy with the very same bytes.
    for (name, swapped) in [("outermost", "outer"), ("middle", "outer/mid")] {
        let dir = checkout(root, name, "https://github.com/acme/widgets.git");
        std::fs::create_dir_all(dir.join("outer/mid/inner")).expect("create the declared path");
        std::fs::write(dir.join("outer/mid/inner/file.md"), "inner\n").expect("write a file");
        git_in(&dir, &["add", "."]);
        git_in(&dir, &["commit", "-q", "-m", "nested"]);
        git_in(&dir, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        announce_remote_source(&servers, Some(remote_snapshot(&dir)));
        assert!(
            carries_trust_arg(&launched_argv(&mut local, &dir).await),
            "{name}: the unmodified checkout is trusted"
        );

        let target = dir.join(swapped);
        let outside = root.join(format!("{name}-outside"));
        copy_tree(&target, &outside);
        let original = root.join(format!("{name}-original"));
        let swapped_path = target.clone();
        on_read(
            &hook,
            CheckoutReadStep::BeforeOpen,
            target,
            Box::new(move || {
                std::fs::rename(&swapped_path, &original).expect("move the original aside");
                std::os::unix::fs::symlink(&outside, &swapped_path).expect("link");
            }),
        );
        assert!(
            !carries_trust_arg(&launched_argv(&mut local, &dir).await),
            "{name}: an ancestor swapped for a link is not trusted"
        );
        assert!(
            hook.lock().expect("read hook").is_none(),
            "{name}: the swap ran"
        );
    }

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn many_declared_files_are_hashed_by_one_git_process_and_each_hash_belongs_to_its_file() {
    use std::io::Write as _;

    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let servers = spawn_servers_trusting_repositories(
        "pkg-trust-hash-once",
        Some(""),
        CatalogTrust::Absent,
        host_trusting(&["acme/widgets"]),
    )
    .await;
    let mut local = connect_unix(&servers.socket).await;
    install_trusting_runtime(&servers, &mut local).await;
    let root = servers.plugins.parent().expect("the socket directory");
    let dir = checkout(root, "many-files", "https://github.com/acme/widgets.git");
    let names: Vec<String> = (0..8)
        .map(|index| format!(".agents/rule-{index}.md"))
        .collect();
    for name in &names {
        std::fs::write(dir.join(name), format!("rule {name}\n")).expect("write a declared file");
    }
    git_in(&dir, &["add", "."]);
    git_in(&dir, &["commit", "-q", "-m", "many"]);
    git_in(&dir, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    announce_remote_source(&servers, Some(remote_snapshot(&dir)));

    // A `git` first on the daemon's PATH that records each `fast-import` run
    // and then runs the real one. The fixtures above are built before the
    // environment is taken: the test's own git runs resolve `PATH` under the
    // same lock.
    let real_git = pohunek_test_support::process_env::command("git")
        .get_program()
        .to_owned();
    let wrapper_dir = pohunek_test_support::tempdir_with_prefix("ph-gitwrap-")
        .expect("create the wrapper directory");
    let record = wrapper_dir.path().join("fast-import-runs");
    let wrapper = wrapper_dir.path().join("git");
    let script = format!(
        "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = fast-import ]; then printf 'run\\n' >> '{}'; fi\ndone\nexec '{}' \"$@\"\n",
        record.display(),
        real_git.to_string_lossy()
    );
    std::fs::File::create(&wrapper)
        .and_then(|mut file| file.write_all(script.as_bytes()))
        .expect("write the git wrapper");
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))
        .expect("make the wrapper executable");
    let mut env = pohunek_test_support::process_env::ProcessEnv::lock();
    let search = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs = vec![wrapper_dir.path().to_path_buf()];
    dirs.extend(std::env::split_paths(&search));
    env.set("PATH", std::env::join_paths(dirs).expect("join PATH"));

    let runs = || std::fs::read_to_string(&record).map_or(0, |text| text.lines().count());
    assert!(
        carries_trust_arg(&launched_argv(&mut local, &dir).await),
        "the unmodified checkout is trusted"
    );
    assert_eq!(runs(), 1, "eight declared files are hashed by one process");

    // Two files trade their contents: the set of contents is still the one
    // the remote holds, so only the pairing of each file with its own hash
    // can tell.
    let (first, second) = (dir.join(&names[1]), dir.join(&names[6]));
    let (kept, other) = (
        std::fs::read(&first).expect("read the first"),
        std::fs::read(&second).expect("read the second"),
    );
    std::fs::write(&first, other).expect("write the first");
    std::fs::write(&second, kept).expect("write the second");
    assert!(
        !carries_trust_arg(&launched_argv(&mut local, &dir).await),
        "files with exchanged contents are not trusted"
    );
    assert_eq!(runs(), 2, "the second evaluation hashes in one process too");

    drop(env);
    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn a_deleted_nested_file_under_a_declared_path_withholds_the_trusted_args() {
    let servers = spawn_servers_trusting_repositories(
        "pkg-trust-nested",
        Some(""),
        CatalogTrust::Absent,
        host_trusting(&["acme/widgets"]),
    )
    .await;
    let mut local = connect_unix(&servers.socket).await;
    install_trusting_runtime(&servers, &mut local).await;
    let root = servers.plugins.parent().expect("the socket directory");
    let dir = checkout(root, "nested", "https://github.com/acme/widgets.git");
    let nested = dir.join(".agents/skills/deep");
    std::fs::create_dir_all(&nested).expect("create nested directories");
    std::fs::write(dir.join(".agents/skills/s.md"), "skill\n").expect("write skill");
    std::fs::write(nested.join("t.md"), "deep\n").expect("write deep skill");
    git_in(&dir, &["add", "."]);
    git_in(&dir, &["commit", "-q", "-m", "nested"]);
    git_in(&dir, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    announce_remote_source(&servers, Some(remote_snapshot(&dir)));

    assert!(carries_trust_arg(&launched_argv(&mut local, &dir).await));

    // Every file of the remote tree must be on disk: a deletion at any depth
    // withholds the arguments, and restoring the file trusts the checkout again.
    for (name, file, content) in [
        ("top", ".agents/rules.md", "rules\n"),
        ("middle", ".agents/skills/s.md", "skill\n"),
        ("deep", ".agents/skills/deep/t.md", "deep\n"),
    ] {
        let path = dir.join(file);
        std::fs::remove_file(&path).expect("remove a declared file");
        assert!(
            !carries_trust_arg(&launched_argv(&mut local, &dir).await),
            "{name}"
        );
        std::fs::write(&path, content).expect("restore the file");
        assert!(
            carries_trust_arg(&launched_argv(&mut local, &dir).await),
            "{name} restored"
        );
    }

    drop(local);
    servers.stop().await;
}

/// A clean checkout of `acme/widgets` whose remote `HEAD` holds no
/// `.muse` and no `.agents`, so no declared path of the trusting runtimes is
/// tracked.
fn checkout_without_declared_paths(root: &Path, name: &str) -> PathBuf {
    let dir = checkout(root, name, "https://github.com/acme/widgets.git");
    git_in(&dir, &["rm", "-q", "-r", ".muse", ".agents"]);
    git_in(&dir, &["commit", "-q", "-m", "drop"]);
    git_in(&dir, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    dir
}

/// Adds an entry named `spelling` below `dir` and reports whether this file
/// system opens `declared` through it.
fn add_variant_spelling(dir: &Path, declared: &str, spelling: &str) -> bool {
    std::fs::create_dir(dir.join(spelling)).expect("create the variant spelling");
    std::fs::write(dir.join(spelling).join("hooks.json"), "{}\n").expect("write hooks");
    dir.join(declared).exists()
}

#[tokio::test]
async fn a_declared_path_that_the_file_system_opens_under_another_spelling_is_not_trusted() {
    let servers = spawn_servers_trusting_repositories(
        "pkg-trust-spelling",
        Some(""),
        CatalogTrust::Absent,
        host_trusting(&["acme/widgets"]),
    )
    .await;
    let mut local = connect_unix(&servers.socket).await;
    install_trusting_runtime(&servers, &mut local).await;
    let root = servers.plugins.parent().expect("the socket directory");

    // U+017F (long s) folds to `s` under Unicode case folding: the sibling
    // refuses on every file system, and a folding one would open `.muse`
    // through it.
    let long_s = checkout_without_declared_paths(root, "long-s");
    add_variant_spelling(&long_s, ".muse", ".mu\u{17f}e");
    announce_remote_source(&servers, Some(remote_snapshot(&long_s)));
    assert!(!carries_trust_arg(
        &launched_argv(&mut local, &long_s).await
    ));

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn a_declared_non_ascii_path_stored_in_another_normalization_is_not_trusted() {
    let servers = spawn_servers_trusting_repositories(
        "pkg-trust-normalization",
        Some(""),
        CatalogTrust::Absent,
        host_trusting(&["acme/widgets"]),
    )
    .await;
    let mut local = connect_unix(&servers.socket).await;
    let program = argv_program(&servers.plugins);
    let keys = format!(
        "trusted_checkout_args = [\"{TRUST_ARG}\"]\ntrusted_checkout_paths = [\"caf\u{e9}\"]\n"
    );
    let document = checkout_trust_descriptor(&program, CHECKOUT_TRUST_FEATURE, &keys);
    let (_digest, installed) = install_descriptor(
        &mut local,
        &servers.plugins,
        "agent-trusting-nfc",
        &document,
        false,
    )
    .await;
    installed.expect("the package installs");
    let root = servers.plugins.parent().expect("the socket directory");

    // The declared name is NFC; a normalization-insensitive file system
    // opens the NFD spelling as the same name.
    let nfd = checkout_without_declared_paths(root, "nfd");
    let folded = add_variant_spelling(&nfd, "caf\u{e9}", "cafe\u{301}");
    announce_remote_source(&servers, Some(remote_snapshot(&nfd)));
    assert_eq!(
        carries_trust_arg(&launched_argv(&mut local, &nfd).await),
        !folded,
        "withheld exactly when the file system opens the NFC name through the NFD one"
    );

    drop(local);
    servers.stop().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one table of descriptors walks every refusal against a single daemon"
)]
async fn trusted_checkout_keys_install_only_as_a_valid_declaration() {
    let servers = spawn_servers("pkg-trust-descriptor").await;
    let mut local = connect_unix(&servers.socket).await;
    let program = argv_program(&servers.plugins);

    let without_requires = checkout_trust_descriptor(&program, "", &trusting_keys());
    let (_digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "trust-without-requires",
        &without_requires,
        false,
    )
    .await;
    assert_eq!(
        result.expect_err("a gated key without requires").code,
        "runtime_feature_unsupported"
    );

    let too_many_paths: Vec<String> = (0..17).map(|n| format!("\"p{n}\"")).collect();
    let long_path = format!("\"{}\"", "a".repeat(257));
    for (name, keys) in [
        ("args-only", format!("trusted_checkout_args = [\"{TRUST_ARG}\"]\n")),
        (
            "paths-only",
            "trusted_checkout_paths = [\".muse\"]\n".to_owned(),
        ),
        (
            "empty-paths",
            format!("trusted_checkout_args = [\"{TRUST_ARG}\"]\ntrusted_checkout_paths = []\n"),
        ),
        (
            "empty-args",
            "trusted_checkout_args = []\ntrusted_checkout_paths = [\".muse\"]\n".to_owned(),
        ),
        (
            "placeholder",
            "trusted_checkout_args = [\"--name={session_name}\"]\ntrusted_checkout_paths = [\".muse\"]\n".to_owned(),
        ),
        (
            "too-many-paths",
            format!(
                "trusted_checkout_args = [\"{TRUST_ARG}\"]\ntrusted_checkout_paths = [{}]\n",
                too_many_paths.join(", ")
            ),
        ),
        (
            "nested-path",
            format!(
                "trusted_checkout_args = [\"{TRUST_ARG}\"]\ntrusted_checkout_paths = [\".agents\", \".agents/skills\"]\n"
            ),
        ),
        (
            "nested-path-reversed",
            format!(
                "trusted_checkout_args = [\"{TRUST_ARG}\"]\ntrusted_checkout_paths = [\".agents/skills\", \".agents\"]\n"
            ),
        ),
        (
            "nested-path-letter-case",
            format!(
                "trusted_checkout_args = [\"{TRUST_ARG}\"]\ntrusted_checkout_paths = [\".muse\", \".MUSE/hooks\"]\n"
            ),
        ),
        (
            "repeated-path-letter-case",
            format!(
                "trusted_checkout_args = [\"{TRUST_ARG}\"]\ntrusted_checkout_paths = [\".muse\", \".Muse\"]\n"
            ),
        ),
        (
            "long-path",
            format!(
                "trusted_checkout_args = [\"{TRUST_ARG}\"]\ntrusted_checkout_paths = [{long_path}]\n"
            ),
        ),
    ] {
        let document = checkout_trust_descriptor(&program, CHECKOUT_TRUST_FEATURE, &keys);
        let (_digest, result) = install_descriptor(
            &mut local,
            &servers.plugins,
            &format!("trust-{name}"),
            &document,
            false,
        )
        .await;
        assert!(result.is_err(), "{name} is refused");
    }
    for (name, path) in [
        ("absolute", "/etc"),
        ("parent", "../muse"),
        ("nested-parent", "a/../b"),
        ("dot", "."),
        ("current", "./muse"),
        ("empty-segment", "a//b"),
        ("trailing-slash", "muse/"),
        ("git-dir", ".git"),
        ("git-dir-nested", "x/.GIT/hooks"),
        ("backslash", "a\\\\b"),
        ("colon", "a:b"),
    ] {
        let keys = format!(
            "trusted_checkout_args = [\"{TRUST_ARG}\"]\ntrusted_checkout_paths = [\"{path}\"]\n"
        );
        let document = checkout_trust_descriptor(&program, CHECKOUT_TRUST_FEATURE, &keys);
        let (_digest, result) = install_descriptor(
            &mut local,
            &servers.plugins,
            &format!("trust-path-{name}"),
            &document,
            false,
        )
        .await;
        assert!(result.is_err(), "the path {name} is refused");
    }
    let repeated = format!(
        "trusted_checkout_args = [\"{TRUST_ARG}\"]\ntrusted_checkout_paths = [\".muse\", \".muse\"]\n"
    );
    let document = checkout_trust_descriptor(&program, CHECKOUT_TRUST_FEATURE, &repeated);
    let (_digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "trust-repeated",
        &document,
        false,
    )
    .await;
    assert!(result.is_err(), "a repeated path is refused");

    let document = checkout_trust_descriptor(&program, CHECKOUT_TRUST_FEATURE, &trusting_keys());
    let (_digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "trust-valid",
        &document,
        false,
    )
    .await;
    result.expect("a valid declaration installs");

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn a_frozen_trusted_arg_is_withheld_from_an_untrusted_resume() {
    let servers = spawn_servers_over("pkg-trust-frozen", Some("")).await;
    let mut local = connect_unix(&servers.socket).await;
    let program = argv_program(&servers.plugins);
    let document = checkout_trust_descriptor(&program, CHECKOUT_TRUST_FEATURE, &trusting_keys())
        .replace(
            "args = [\"--model\", \"fast\"]\n",
            &format!("args = [\"--model\", \"fast\", \"{TRUST_ARG}\"]\n"),
        );
    let (_digest, installed) = install_descriptor(
        &mut local,
        &servers.plugins,
        "agent-frozen",
        &document,
        false,
    )
    .await;
    installed.expect("the package installs");
    let root = servers.plugins.parent().expect("the socket directory");
    let dir = checkout(root, "frozen", "https://github.com/acme/widgets.git");
    announce_remote_source(&servers, Some(remote_snapshot(&dir)));

    // The fixed argument is frozen into the session, but the host trusts no
    // repository, so neither the create nor a resume launches with it.
    let created = start_named_session(&mut local, RUNTIME, &dir, None).await;
    let argv = printed_argv(&mut local, &created).await;
    assert!(!carries_trust_arg(&argv), "{argv:?}");
    let _: protocol::SessionStopResult =
        call(&mut local, method::SESSION_STOP, json!(created)).await;
    let resumed: protocol::SessionResumeResult =
        call(&mut local, method::SESSION_RESUME, json!(created)).await;
    let argv = printed_argv(&mut local, &resumed.session.id).await;
    assert!(!carries_trust_arg(&argv), "{argv:?}");
    let _: protocol::SessionStopResult =
        call(&mut local, method::SESSION_STOP, json!(resumed.session.id)).await;
    drop(local);
    servers.stop().await;
}

/// Occurrences of [`TRUST_ARG`] in `argv`.
fn trust_arg_count(argv: &[String]) -> usize {
    argv.iter().filter(|arg| *arg == TRUST_ARG).count()
}

#[tokio::test]
async fn a_trusted_arg_in_fixed_args_or_a_profile_is_added_only_by_the_predicate() {
    let servers = spawn_servers_trusting_repositories(
        "pkg-trust-fixed",
        Some(""),
        CatalogTrust::Absent,
        host_trusting(&["acme/widgets"]),
    )
    .await;
    let mut local = connect_unix(&servers.socket).await;
    let program = argv_program(&servers.plugins);
    let document = checkout_trust_descriptor(&program, CHECKOUT_TRUST_FEATURE, &trusting_keys())
        .replace(
            "args = [\"--model\", \"fast\"]\n",
            &format!("args = [\"--model\", \"fast\", \"{TRUST_ARG}\"]\n"),
        );
    let (digest, installed) = install_descriptor(
        &mut local,
        &servers.plugins,
        "agent-fixed",
        &document,
        false,
    )
    .await;
    installed.expect("the package installs");
    std::fs::write(
        servers.agents.join("profiled.toml"),
        format!(
            "base = \"{RUNTIME}\"\npackage = \"acme.runtime.pi\"\ndigest = \"{}\"\nprogram = \"{}\"\nargs = [\"--from-profile\", \"{TRUST_ARG}\"]\n",
            digest.as_str(),
            program.display()
        ),
    )
    .expect("write the profile");
    let root = servers.plugins.parent().expect("the socket directory");

    // A checkout the predicate does not accept launches without the argument,
    // whichever of the descriptor and the profile holds it.
    let fork = checkout(root, "fixed-fork", "https://github.com/mallory/widgets.git");
    announce_remote_source(&servers, Some(remote_snapshot(&fork)));
    for agent in [RUNTIME, "profiled"] {
        let id = start_named_session(&mut local, agent, &fork, None).await;
        let argv = printed_argv(&mut local, &id).await;
        assert_eq!(trust_arg_count(&argv), 0, "{agent}: {argv:?}");
        let _: protocol::SessionStopResult =
            call(&mut local, method::SESSION_STOP, json!(id)).await;
    }

    // A trusted checkout gets it once, from the predicate, after the fixed
    // arguments.
    let own = checkout(root, "fixed-own", "https://github.com/acme/widgets.git");
    announce_remote_source(&servers, Some(remote_snapshot(&own)));
    for (agent, fixed) in [
        (RUNTIME, strings(&["--model", "fast"])),
        ("profiled", strings(&["--from-profile"])),
    ] {
        let id = start_named_session(&mut local, agent, &own, None).await;
        let argv = printed_argv(&mut local, &id).await;
        assert_eq!(trust_arg_count(&argv), 1, "{agent}: {argv:?}");
        assert_eq!(
            without_reference(&argv, &["--session-id"]),
            [fixed, strings(&[TRUST_ARG, "--session-id"])].concat(),
            "{agent}"
        );
        let _: protocol::SessionStopResult =
            call(&mut local, method::SESSION_STOP, json!(id)).await;
    }

    drop(local);
    servers.stop().await;
}

// ---------------------------------------------------------------------------
// Trusted checkout arguments follow the directory a session was created in
// ---------------------------------------------------------------------------

/// A runtime program that prints its arguments, then moves its own working
/// directory on request: `osc <dir>` changes the directory of the process and
/// prints an OSC 7 hint for it, so the focus process agrees with the hint and
/// no procwatch tick can move the session back; `cd <dir>` changes the
/// directory of the process alone.
fn drifting_program(plugins: &Path) -> PathBuf {
    write_program(
        plugins,
        "agent-drift",
        "#!/bin/sh\nfor a in \"$@\"; do printf 'ARG<%s>\\n' \"$a\"; done\nprintf 'ARGV_END\\n'\nwhile read -r mode dir; do\n  case \"$mode\" in\n    osc) cd \"$dir\"; printf '\\033]7;file://%s\\007' \"$dir\" ;;\n    cd) cd \"$dir\" ;;\n  esac\ndone\nexec sleep 600\n",
    )
}

/// Installs the runtime that declares the trusted-checkout keys, holds
/// [`TRUST_ARG`] in its fixed arguments, assigns its forks a reference and
/// drifts its directory on request. `program` is the same path for every
/// daemon of a scenario, so a package installed again keeps its digest.
async fn install_drifting_runtime<S>(
    servers: &Servers,
    local: &mut Framed<S, LinesCodec>,
    program: &Path,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let document = checkout_trust_descriptor(program, CHECKOUT_TRUST_FEATURE, &trusting_keys())
        .replace(
            "args = [\"--model\", \"fast\"]\n",
            &format!("args = [\"--model\", \"fast\", \"{TRUST_ARG}\"]\n"),
        )
        .replace(
            "launch_args = [\"--session-id\", \"{reference}\"]\n",
            "launch_args = [\"--session-id\", \"{reference}\"]\nassign_fork = true\n",
        );
    let (_digest, installed) =
        install_descriptor(local, &servers.plugins, "agent-drifting", &document, false).await;
    installed.expect("the package installs");
}

/// Registers the project of `dir` by creating and stopping a session there, so
/// a later move into it resolves a project whose origin is trusted or not as
/// the checkout's is. Returns the project id the session was bound to.
async fn register_project<S>(framed: &mut Framed<S, LinesCodec>, dir: &Path) -> Option<String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let id = start_named_session(framed, RUNTIME, dir, None).await;
    let info: protocol::SessionInfo = call(framed, method::SESSION_INSPECT, json!(id)).await;
    let _: protocol::SessionStopResult = call(framed, method::SESSION_STOP, json!(id)).await;
    info.project_id
}

/// The working directory the daemon reports for the session.
async fn reported_cwd<S>(framed: &mut Framed<S, LinesCodec>, id: &protocol::SessionId) -> PathBuf
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let info: protocol::SessionInfo = call(framed, method::SESSION_INSPECT, json!(id)).await;
    info.cwd
}

/// Moves the running session's reported directory to `dir` through the
/// terminal (`osc`) or the process (`cd`), and waits until the daemon reports
/// it.
async fn drift<S>(
    framed: &mut Framed<S, LinesCodec>,
    id: &protocol::SessionId,
    how: &str,
    dir: &Path,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let accepted: Value = call(
        framed,
        method::SESSION_INPUT,
        json!({ "session_id": id, "text": format!("{how} {}", dir.display()) }),
    )
    .await;
    drop(accepted);
    let shared = tokio::sync::Mutex::new(framed);
    let shared = &shared;
    pohunek_test_support::wait::wait_until(
        "the daemon to report the moved directory",
        || async move {
            let mut framed = shared.lock().await;
            (reported_cwd(&mut **framed, id).await == dir).then_some(())
        },
    )
    .await;
}

/// Stops the running session `id`, resumes it and returns the arguments the
/// resumed process printed with the id of the resumed session.
async fn resumed_argv<S>(
    framed: &mut Framed<S, LinesCodec>,
    id: &protocol::SessionId,
) -> Vec<String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let _: protocol::SessionStopResult = call(framed, method::SESSION_STOP, json!(id)).await;
    let resumed: protocol::SessionResumeResult =
        call(framed, method::SESSION_RESUME, json!(id)).await;
    printed_argv(framed, &resumed.session.id).await
}

/// How many `checkout_trust.failed` lines the daemon logged for `dir`.
fn failure_lines(log: &DaemonLog, dir: &Path) -> usize {
    log.event_records("checkout_trust.failed")
        .into_iter()
        .filter(|record| record["fields"]["checkout"] == dir.to_string_lossy().as_ref())
        .count()
}

/// The create-time directory and project the store holds for session `id`.
fn recorded_launch_checkout(store: &str, id: &protocol::SessionId) -> Option<Value> {
    store
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|line| line["kind"] == "session" && line["session_id"] == json!(id))
        .and_then(|line| line["recovery"].get("launch_checkout").cloned())
}

#[tokio::test]
async fn the_trusted_args_follow_the_directory_the_session_was_created_in() {
    let log = DaemonLog::start();
    let servers = spawn_servers_configured("pkg-trust-anchor", Some(""), |config| {
        config.trusted_repositories = host_trusting(&["acme/widgets"]);
        config.procwatch_poll = std::time::Duration::from_millis(50);
    })
    .await;
    let mut local = connect_unix(&servers.socket).await;
    let program = drifting_program(&servers.plugins);
    install_drifting_runtime(&servers, &mut local, &program).await;
    let root = servers.plugins.parent().expect("the socket directory");
    let own = "https://github.com/acme/widgets.git";
    let anchor = checkout(root, "anchor", own);
    // A second clone of the same upstream: its declared paths equal the remote.
    let second = checkout(root, "second-clone", own);
    announce_remote_source(&servers, Some(remote_snapshot(&anchor)));
    register_project(&mut local, &second).await;

    // Rows 1, 2: create and an unmoved resume get the arguments once, from the
    // predicate, although the fixed arguments hold them too; the store holds
    // the create-time pair.
    let created = start_named_session(&mut local, RUNTIME, &anchor, None).await;
    let argv = printed_argv(&mut local, &created).await;
    assert_eq!(trust_arg_count(&argv), 1, "{argv:?}");
    let recorded = recorded_launch_checkout(&store_text(&servers), &created)
        .expect("the store records the launch checkout");
    assert_eq!(recorded["cwd"], json!(anchor));
    let project = recorded["project_id"]
        .as_str()
        .expect("the store records the project")
        .to_owned();
    let argv = resumed_argv(&mut local, &created).await;
    assert_eq!(trust_arg_count(&argv), 1, "{argv:?}");

    // Row 3: an OSC 7 hint moves the session into a second clone with trusted
    // content; the resume launches there without the arguments and logs one
    // failure.
    drift(&mut local, &created, "osc", &second).await;
    assert_eq!(failure_lines(&log, &second), 0);
    let argv = resumed_argv(&mut local, &created).await;
    assert_eq!(trust_arg_count(&argv), 0, "{argv:?}");
    assert_eq!(reported_cwd(&mut local, &created).await, second);
    assert_eq!(failure_lines(&log, &second), 1);

    // Row 6: the resume reset the cwd source to the launch, yet the next
    // resume in the moved directory still withholds the arguments.
    let argv = resumed_argv(&mut local, &created).await;
    assert_eq!(trust_arg_count(&argv), 0, "{argv:?}");
    assert_eq!(failure_lines(&log, &second), 2);

    // Row 5: back in the launch directory, the arguments return.
    drift(&mut local, &created, "osc", &anchor).await;
    let argv = resumed_argv(&mut local, &created).await;
    assert_eq!(trust_arg_count(&argv), 1, "{argv:?}");

    // Row 4: the same move reported by the focus process withholds too.
    drift(&mut local, &created, "cd", &second).await;
    let argv = resumed_argv(&mut local, &created).await;
    assert_eq!(trust_arg_count(&argv), 0, "{argv:?}");
    assert_eq!(
        recorded_launch_checkout(&store_text(&servers), &created),
        Some(recorded),
        "the launch checkout is never refreshed"
    );

    // Row 7: a session of the trusted project started in a checkout of another
    // origin records that project with that directory. After a move away and
    // back, its current project is the directory's own untrusted one, yet the
    // relaunch is evaluated on the recorded project and gets the arguments.
    let foreign = checkout(
        root,
        "foreign-origin",
        "https://github.com/mallory/widgets.git",
    );
    let foreign_project = register_project(&mut local, &foreign)
        .await
        .expect("the foreign checkout is a project");
    let by_reference = start_session_in(&mut local, RUNTIME, &foreign, None, Some(&project)).await;
    let argv = printed_argv(&mut local, &by_reference).await;
    assert_eq!(trust_arg_count(&argv), 1, "{argv:?}");
    assert_eq!(
        recorded_launch_checkout(&store_text(&servers), &by_reference),
        Some(json!({ "cwd": foreign, "project_id": project }))
    );
    drift(&mut local, &by_reference, "osc", &second).await;
    drift(&mut local, &by_reference, "osc", &foreign).await;
    let info: protocol::SessionInfo =
        call(&mut local, method::SESSION_INSPECT, json!(by_reference)).await;
    assert_eq!(info.project_id.as_deref(), Some(foreign_project.as_str()));
    let argv = resumed_argv(&mut local, &by_reference).await;
    assert_eq!(trust_arg_count(&argv), 1, "{argv:?}");

    for id in [&created, &by_reference] {
        let _: protocol::SessionStopResult =
            call(&mut local, method::SESSION_STOP, json!(id)).await;
    }
    drop(local);
    servers.stop().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one session walks a move, a restart and a store without the launch checkout"
)]
async fn a_resumed_session_keeps_its_launch_checkout_across_a_restart_and_a_migration() {
    let log = DaemonLog::start();
    let base = pohunek_test_support::tempdir().expect("checkout root");
    let own = "https://github.com/acme/widgets.git";
    let anchor = checkout(base.path(), "anchor", own);
    let second = checkout(base.path(), "second-clone", own);
    let trusting = |config: &mut pohunek_daemon::session::SessionRegistryConfig| {
        config.trusted_repositories = host_trusting(&["acme/widgets"]);
    };
    let program = drifting_program(&base.path().join("plugins"));
    let servers = spawn_servers_configured("pkg-trust-resume", Some(""), trusting).await;
    let mut local = connect_unix(&servers.socket).await;
    install_drifting_runtime(&servers, &mut local, &program).await;
    announce_remote_source(&servers, Some(remote_snapshot(&anchor)));
    register_project(&mut local, &second).await;

    // A session created in the anchor gets the arguments.
    let created = start_named_session(&mut local, RUNTIME, &anchor, None).await;
    assert_eq!(
        trust_arg_count(&printed_argv(&mut local, &created).await),
        1
    );

    // A session moved out of the anchor resumes in the moved directory without
    // the arguments, and the record keeps the anchor as its launch checkout.
    drift(&mut local, &created, "osc", &second).await;
    assert_eq!(
        trust_arg_count(&resumed_argv(&mut local, &created).await),
        0
    );
    let store = store_text(&servers);
    assert_eq!(
        recorded_launch_checkout(&store, &created).expect("the session records a launch checkout")
            ["cwd"],
        json!(anchor)
    );

    // After a daemon restart the stored launch checkout still lets the
    // unmoved session resume with the arguments.
    drift(&mut local, &created, "osc", &anchor).await;
    let _: protocol::SessionStopResult =
        call(&mut local, method::SESSION_STOP, json!(created)).await;
    let store = store_text(&servers);
    drop(local);
    servers.stop().await;
    let servers = spawn_servers_configured("pkg-trust-restart", Some(&store), trusting).await;
    let mut local = connect_unix(&servers.socket).await;
    install_drifting_runtime(&servers, &mut local, &program).await;
    servers
        .registry
        .reconcile_workers()
        .await
        .expect("startup reconciles the stored sessions");
    announce_remote_source(&servers, Some(remote_snapshot(&anchor)));
    let resumed: protocol::SessionResumeResult =
        call(&mut local, method::SESSION_RESUME, json!(created)).await;
    let argv = printed_argv(&mut local, &resumed.session.id).await;
    assert_eq!(trust_arg_count(&argv), 1, "{argv:?}");
    let _: protocol::SessionStopResult =
        call(&mut local, method::SESSION_STOP, json!(created)).await;
    let store = store_text(&servers);
    drop(local);
    servers.stop().await;

    // The same store as an older daemon wrote it, without any launch
    // checkout, migrates to the current schema and keeps launching, with no
    // arguments and one failure per resume.
    let older: Vec<String> = store
        .lines()
        .map(|line| match serde_json::from_str::<Value>(line) {
            Ok(mut record) if record["kind"] == "session" => {
                record["recovery"]
                    .as_object_mut()
                    .expect("a recovery binding")
                    .remove("launch_checkout");
                record["schema_version"] = json!(15);
                record.to_string()
            }
            _ => line.to_owned(),
        })
        .collect();
    let migrated = base.path().join("migrated");
    std::fs::create_dir(&migrated).expect("create the migration directory");
    let migrated_store = write_data_store(&migrated, &older.join("\n"));
    let outcome = pohunek_daemon::store::Store::new(migrated_store.clone())
        .migrate_to_current()
        .expect("the older store migrates");
    let pohunek_daemon::store::SchemaMigration::Migrated { from, backup, .. } = outcome else {
        panic!("a schema-15 store must migrate");
    };
    assert_eq!(from, 15);
    assert!(
        backup.ends_with("metadata.jsonl.pre-schema-15"),
        "{backup:?}"
    );
    let migrated_text = std::fs::read_to_string(&migrated_store).expect("read the migrated store");
    assert!(recorded_launch_checkout(&migrated_text, &created).is_none());
    let servers =
        spawn_servers_configured("pkg-trust-migrated", Some(&migrated_text), trusting).await;
    let mut local = connect_unix(&servers.socket).await;
    install_drifting_runtime(&servers, &mut local, &program).await;
    servers
        .registry
        .reconcile_workers()
        .await
        .expect("startup reconciles the stored sessions");
    announce_remote_source(&servers, Some(remote_snapshot(&anchor)));
    let before = failure_lines(&log, &anchor);
    let resumed: protocol::SessionResumeResult =
        call(&mut local, method::SESSION_RESUME, json!(created)).await;
    let argv = printed_argv(&mut local, &resumed.session.id).await;
    assert_eq!(trust_arg_count(&argv), 0, "{argv:?}");
    assert_eq!(failure_lines(&log, &anchor), before + 1);
    let _: protocol::SessionStopResult =
        call(&mut local, method::SESSION_STOP, json!(created)).await;
    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn a_runtime_without_trusted_args_records_the_launch_checkout_and_logs_nothing() {
    let log = DaemonLog::start();
    let servers = spawn_servers_configured("pkg-trust-plain", Some(""), |config| {
        config.trusted_repositories = host_trusting(&["acme/widgets"]);
    })
    .await;
    let mut local = connect_unix(&servers.socket).await;
    let program = argv_program(&servers.plugins);
    let document = checkout_trust_descriptor(&program, "", "");
    let (_digest, installed) = install_descriptor(
        &mut local,
        &servers.plugins,
        "agent-plain",
        &document,
        false,
    )
    .await;
    installed.expect("the package installs");
    let root = servers.plugins.parent().expect("the socket directory");
    let dir = checkout(root, "plain", "https://github.com/acme/widgets.git");
    announce_remote_source(&servers, Some(remote_snapshot(&dir)));

    // Row 14: no arguments and no failure line, but the pair is recorded so a
    // later descriptor that declares the keys works for this session.
    let created = start_named_session(&mut local, RUNTIME, &dir, None).await;
    assert_eq!(
        trust_arg_count(&printed_argv(&mut local, &created).await),
        0
    );
    assert_eq!(
        trust_arg_count(&resumed_argv(&mut local, &created).await),
        0
    );
    assert_eq!(
        recorded_launch_checkout(&store_text(&servers), &created)
            .expect("the store records the launch checkout")["cwd"],
        json!(dir)
    );
    assert_eq!(failure_lines(&log, &dir), 0);
    let _: protocol::SessionStopResult =
        call(&mut local, method::SESSION_STOP, json!(created)).await;
    drop(local);
    servers.stop().await;
}
