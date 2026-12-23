//! A daemon that starts over a schema-24 store allows the hook scripts each
//! project already uses, once, before it serves.

// Rust guideline compliant 2026-06-26

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use pohunek_daemon::store::{ProjectRecord, Store};
use pohunek_service_config::repo_hooks::sha256_hex;
use pohunek_test_support::env::TestEnv;
use serde_json::{json, Value};

use crate::store_schema_startup::{daemon_command, wait_until_ready, Layout};

/// A repository below the test root, with its git commands.
struct Repository<'env> {
    env: &'env TestEnv,
    path: PathBuf,
}

impl<'env> Repository<'env> {
    fn init(env: &'env TestEnv, name: &str) -> Self {
        let path = env.root().join(name);
        fs::create_dir_all(&path).expect("create the repository");
        let repository = Self {
            env,
            path: fs::canonicalize(path).expect("canonical repository path"),
        };
        repository.git(&["-c", "init.defaultBranch=main", "init", "-q"]);
        repository
    }

    fn git(&self, args: &[&str]) {
        let output = self
            .env
            .git_command()
            .args(args)
            .current_dir(&self.path)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn commit(&self, event: &str, body: &str) {
        write_hook(&self.path, event, body);
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", body]);
    }

    /// A linked worktree on a new `branch`, holding `body` as its `event`
    /// script without committing it.
    fn worktree(&self, branch: &str, event: &str, body: &str) -> PathBuf {
        let path = self.env.root().join(branch);
        self.git(&[
            "worktree",
            "add",
            "-q",
            "-b",
            branch,
            path.to_str().expect("UTF-8 path"),
        ]);
        write_hook(&path, event, body);
        fs::canonicalize(path).expect("canonical worktree path")
    }
}

fn write_hook(checkout: &Path, event: &str, body: &str) {
    let hooks = checkout.join(".pohunek/hooks");
    fs::create_dir_all(&hooks).expect("create the hook directory");
    fs::write(hooks.join(event), body).expect("write the hook script");
}

fn project_line(root: &Path, schema: u32, takeover: bool) -> Value {
    let mut line = json!({
        "added_at": "2026-01-01T00:00:00Z",
        "git_common_dir": root.join(".git"),
        "is_bare": false,
        "kind": "project",
        "last_used_at": "2026-01-01T00:00:00Z",
        "repo_root": root,
        "schema_version": schema,
        "source": "manual",
    });
    if takeover {
        line["hooks_takeover"] = true.into();
    }
    line
}

/// The binding of a session of `project` that skips the in-repo hook layer.
fn skipping_binding(project: &Value, repository: &Path, worktree: &Path, id: &str) -> Value {
    let record: ProjectRecord = serde_json::from_value(project.clone()).expect("a project record");
    json!({
        "agent": "shell",
        "base_branch": "main",
        "branch": id,
        "branch_slug": id,
        "created_at": "2026-01-01T00:00:00Z",
        "kind": "worktree",
        "path": worktree,
        "project_id": record.id(),
        "repository": repository,
        "schema_version": 24,
        "session_id": id,
        "skip_repo_hooks": true,
        "status": "active",
        "updated_at": "2026-01-01T00:00:00Z",
    })
}

fn store_text(lines: &[Value]) -> String {
    let mut text = lines
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    text.push('\n');
    text
}

/// Starts a daemon over `layout`, waits until it serves and stops it.
async fn start_once(env: &TestEnv, layout: &Layout) {
    start_and_stop(daemon_command(env, layout), layout).await;
}

async fn start_and_stop(mut command: tokio::process::Command, layout: &Layout) {
    let mut daemon = command.stderr(Stdio::null()).spawn().expect("spawn daemon");
    wait_until_ready(&mut daemon, &layout.socket()).await;
    daemon.kill().await.expect("stop daemon");
    let _ = daemon.wait().await;
}

/// [`start_once`], returning what the daemon logged.
async fn logged_start(env: &TestEnv, layout: &Layout) -> String {
    let mut daemon = daemon_command(env, layout)
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn daemon");
    wait_until_ready(&mut daemon, &layout.socket()).await;
    daemon.start_kill().expect("stop daemon");
    let output = daemon.wait_with_output().await.expect("the daemon's log");
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// The allowed scripts of the project at `root`, as `event digest` lines.
fn allowed(layout: &Layout, root: &Path) -> Vec<String> {
    let projects = Store::new(layout.store.clone())
        .load_projects()
        .expect("load projects");
    let project = projects
        .into_iter()
        .find(|project| project.repo_root == root)
        .expect("the project");
    assert!(!project.hooks_takeover, "the marker is cleared");
    assert!(project.declined_hooks.is_empty());
    project
        .allowed_hooks
        .iter()
        .map(|hook| format!("{} {}", hook.event.as_str(), hook.sha256))
        .collect()
}

fn script(event: &str, body: &str) -> String {
    format!("{event} {}", sha256_hex(body.as_bytes()))
}

/// The history of the base branch, the worktrees and the
/// main checkout are taken over; a worktree of a session that skips the
/// repository's hooks, a branch without a checkout and a script written after
/// the start are not.
#[tokio::test]
async fn the_scripts_in_use_are_allowed_once_at_the_first_start() {
    let env = TestEnv::new().expect("create short test environment");
    let repository = Repository::init(&env, "repo");
    repository.commit("post-create", "echo first\n");
    repository.commit("post-create", "echo second\n");
    repository.git(&["checkout", "-q", "-b", "unmerged"]);
    repository.commit("post-create", "echo unmerged\n");
    repository.git(&["checkout", "-q", "main"]);
    repository.worktree("live", "pre-remove", "echo live\n");
    let skipping = repository.worktree("skipping", "session-start", "echo skipped\n");
    let project = project_line(&repository.path, 24, false);
    let binding = skipping_binding(&project, &repository.path, &skipping, "s-skipping");
    let layout = Layout::new(&env, &store_text(&[project, binding]));

    let log = logged_start(&env, &layout).await;

    let taken = log
        .lines()
        .find(|line| line.contains("took over the hook scripts in use"))
        .expect("the takeover's log line");
    assert!(taken.contains("\"scripts\":3}"), "kept, not read: {taken}");
    let expected = [
        script("post-create", "echo first\n"),
        script("pre-remove", "echo live\n"),
        script("post-create", "echo second\n"),
    ];
    assert_eq!(allowed(&layout, &repository.path), expected);

    write_hook(&repository.path, "session-stop", "echo later\n");
    start_once(&env, &layout).await;
    assert_eq!(allowed(&layout, &repository.path), expected, "never twice");
}

/// A `git` on `PATH` that never answers for a repository whose path holds
/// `stuck-`; returns the `PATH` that finds it first.
fn stuck_git(env: &TestEnv) -> std::ffi::OsString {
    let path = std::env::var_os("PATH").expect("PATH");
    let git = std::env::split_paths(&path)
        .map(|directory| directory.join("git"))
        .find(|candidate| candidate.is_file())
        .expect("git on PATH");
    let directory = env.root().join("stub-bin");
    fs::create_dir_all(&directory).expect("create the stub directory");
    let stub = directory.join("git");
    fs::write(
        &stub,
        format!(
            "#!/bin/sh\ncase \"$*\" in *stuck-*) exec sleep 600 ;; esac\nexec '{}' \"$@\"\n",
            git.display()
        ),
    )
    .expect("write the git stub");
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).expect("make it executable");
    let mut entries = vec![directory];
    entries.extend(std::env::split_paths(&path));
    std::env::join_paths(entries).expect("join PATH")
}

/// Repositories git never answers for hold their readers only for a while: a
/// project behind more of them than there are readers is still taken over in
/// full, and each of them keeps what its files hold.
#[tokio::test]
async fn a_repository_git_hangs_on_costs_only_its_own_project() {
    /// More than the daemon reads at a time.
    const STUCK: usize = 9;
    let env = TestEnv::new().expect("create short test environment");
    let stuck: Vec<Repository<'_>> = (0..STUCK)
        .map(|index| {
            let repository = Repository::init(&env, &format!("stuck-{index}"));
            repository.commit("post-create", "echo stuck\n");
            repository
        })
        .collect();
    let healthy = Repository::init(&env, "healthy");
    healthy.commit("post-create", "echo first\n");
    healthy.commit("post-create", "echo second\n");
    let lines: Vec<Value> = stuck
        .iter()
        .chain(std::iter::once(&healthy))
        .map(|repository| project_line(&repository.path, 25, true))
        .collect();
    let layout = Layout::new(&env, &store_text(&lines));

    let mut command = daemon_command(&env, &layout);
    command.env("PATH", stuck_git(&env));
    // The healthy project races no bound; only the stuck ones are cut.
    command.env("POHUNEK_TEST_TAKEOVER_UNBOUNDED_REPOSITORY", &healthy.path);
    start_and_stop(command, &layout).await;

    assert_eq!(
        allowed(&layout, &healthy.path),
        [
            script("post-create", "echo first\n"),
            script("post-create", "echo second\n"),
        ]
    );
    for repository in &stuck {
        assert_eq!(
            allowed(&layout, &repository.path),
            [script("post-create", "echo stuck\n")]
        );
    }
}

/// A store left between the migration and the takeover is taken over
/// by the next start; an unreachable project does not stop the daemon; a
/// project of this schema without the marker gains nothing.
#[tokio::test]
async fn an_interrupted_takeover_is_repeated_and_an_unmarked_project_is_left_alone() {
    let env = TestEnv::new().expect("create short test environment");
    let interrupted = Repository::init(&env, "interrupted");
    interrupted.commit("post-create", "echo kept\n");
    let unmarked = Repository::init(&env, "unmarked");
    unmarked.commit("post-create", "echo unmarked\n");
    let gone = env.root().join("gone");
    let mut recorded = project_line(&unmarked.path, 25, false);
    recorded["allowed_hooks"] =
        json!([{ "event": "pre-remove", "sha256": sha256_hex(b"echo recorded\n") }]);
    let layout = Layout::new(
        &env,
        &store_text(&[
            project_line(&interrupted.path, 25, true),
            project_line(&gone, 25, true),
            recorded,
        ]),
    );

    start_once(&env, &layout).await;

    assert_eq!(
        allowed(&layout, &interrupted.path),
        [script("post-create", "echo kept\n")]
    );
    assert_eq!(allowed(&layout, &gone), Vec::<String>::new());
    assert_eq!(
        allowed(&layout, &unmarked.path),
        [script("pre-remove", "echo recorded\n")]
    );
}

/// A binding of an in-place or worktree session of `project` in `directory`
/// that skips the in-repo layer.
fn skipping_in(project: &Value, repository: &Path, directory: &Path, id: &str) -> Value {
    let mut binding = skipping_binding(project, repository, directory, id);
    binding["path"] = serde_json::json!(directory);
    binding
}

/// A checkout whose every stored session skips the in-repo layer is left out,
/// the main one included, wherever in it the session stood.
#[tokio::test]
async fn a_checkout_only_skipping_sessions_used_is_left_out() {
    let env = TestEnv::new().expect("create short test environment");
    let repository = Repository::init(&env, "repo");
    repository.commit("post-create", "echo main\n");
    let linked = repository.worktree("linked", "pre-remove", "echo linked\n");
    let below = linked.join("sub");
    fs::create_dir_all(&below).expect("create a subdirectory");
    let project = project_line(&repository.path, 24, false);
    let main = skipping_in(&project, &repository.path, &repository.path, "s-main");
    let sub = skipping_in(&project, &repository.path, &below, "s-sub");
    let layout = Layout::new(&env, &store_text(&[project, main, sub]));

    start_once(&env, &layout).await;

    assert_eq!(allowed(&layout, &repository.path), Vec::<String>::new());
}

/// A resume binding of an in-place session of `project` in `directory`.
fn resume_in(project: &Value, directory: &Path, id: &str, skip: bool) -> Value {
    let record: ProjectRecord = serde_json::from_value(project.clone()).expect("a project record");
    let mut line = json!({
        "agent": "shell",
        "agent_base": "shell",
        "cols": 80,
        "cwd": directory,
        "kind": "resume",
        "project_id": record.id(),
        "rows": 24,
        "schema_version": 24,
        "session_id": id,
    });
    if skip {
        line["skip_repo_hooks"] = true.into();
    }
    line
}

/// A removed worktree inside the main checkout says nothing about that
/// checkout. Another removed directory in it may have been part of it, so its
/// switch still leaves the checkout out and its use never takes it over.
#[tokio::test]
async fn a_removed_directory_never_takes_a_checkout_over_by_its_use() {
    let env = TestEnv::new().expect("create short test environment");
    let taken = |name: &str, lines: &dyn Fn(&Value, &Path) -> Vec<Value>| {
        let repository = Repository::init(&env, name);
        repository.commit("post-create", "echo main\n");
        let project = project_line(&repository.path, 24, false);
        let mut store = lines(&project, &repository.path);
        store.insert(0, project);
        (repository.path, store_text(&store))
    };
    let (worktree, mut store) = taken("worktree", &|project, root| {
        let gone = root.join(".worktrees/gone");
        vec![skipping_binding(project, root, &gone, "s-gone")]
    });
    let (skipping, lines) = taken("skipping", &|project, root| {
        vec![resume_in(project, &root.join("gone"), "s-sub", true)]
    });
    store.push_str(&lines);
    let (running, lines) = taken("running", &|project, root| {
        vec![
            resume_in(project, root, "s-main", true),
            resume_in(project, &root.join("gone"), "s-below", false),
        ]
    });
    store.push_str(&lines);
    let layout = Layout::new(&env, &store);

    start_once(&env, &layout).await;

    assert_eq!(
        allowed(&layout, &worktree),
        [script("post-create", "echo main\n")]
    );
    assert_eq!(allowed(&layout, &skipping), Vec::<String>::new());
    assert_eq!(allowed(&layout, &running), Vec::<String>::new());
}
