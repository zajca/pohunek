//! `pohunek session new --no-repo-hooks` (#2366) against a real daemon.
//!
//! The `pohunek` binary runs against the harness's in-process production
//! daemon with a host-global hook layer and the agent-state hook dispatcher.
//! Every fixture repository commits an in-repo script for each lifecycle event
//! that appends `repo:<event>:<session id>` to `repo.log` when it runs; every
//! host-global script appends the event to `host.log`. The host log is the positive control that an event
//! fired; the repository log must stay empty for a session started with the
//! switch, through its whole life and across a daemon restart. The same
//! fixtures without the switch prove that the repository scripts do run.

// Rust guideline compliant 2026-11-15

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use pohunek_service_config::RequiredHook;
use pohunek_test_support::wait::wait_until;
use serde_json::Value;

#[path = "support/plugin_harness.rs"]
mod plugin_harness;

use plugin_harness::{path_str, Harness};

/// Every lifecycle hook event, as the hook file names spell them.
const EVENTS: [&str; 7] = [
    "pre-create",
    "post-create",
    "session-start",
    "agent-state",
    "session-stop",
    "pre-remove",
    "post-remove",
];

/// Mode of a hook script.
const SCRIPT_MODE: u32 = 0o755;

/// An agent over the shell that keeps reporting progress (OSC 9;4) on and
/// off, so its activity keeps changing and the agent-state hook keeps firing,
/// also for the daemon that adopts it after a restart. Each phase outlasts the
/// 700 ms after which the detector publishes a changed state at the latest; a
/// shorter one may never be shown.
const TOGGLING_PROFILE: &str = r#"base = "shell"
program = "/bin/sh"
args = ["-c", 'while :; do printf "\033]9;4;3\007"; sleep 1.0; printf "\033]9;4;0\007"; sleep 1.0; done']
"#;

/// A scenario's daemon, its fixture repository and the two hook logs.
struct Scene {
    harness: Harness,
    repo: PathBuf,
    logs: PathBuf,
}

impl Scene {
    /// A durable daemon with `required` as its `hooks.required`, the toggling
    /// profile, and a host-global script for each of `host_events`.
    async fn start(required: Vec<RequiredHook>, host_events: &[&str]) -> Self {
        let harness = Harness::start_durable_with_host_hooks(required).await;
        let logs = harness.env.root().join("hook-logs");
        fs::create_dir_all(&logs).expect("create the hook log directory");
        harness.profile("toggler", TOGGLING_PROFILE);
        let repo = harness.env.root().join("pr-checkout");
        let scene = Self {
            harness,
            repo,
            logs,
        };
        for event in host_events {
            scene.host_hook(event, &scene.appending("host.log", "$POHUNEK_HOOK_EVENT"));
        }
        scene
    }

    /// A script that appends `entry` to the log `name` and succeeds.
    fn appending(&self, name: &str, entry: &str) -> String {
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"{entry}\" >> '{}'\n",
            self.logs.join(name).display()
        )
    }

    fn host_hook(&self, event: &str, body: &str) {
        write_script(&self.harness.host_hooks_dir().join(event), body);
    }

    fn remove_host_hook(&self, event: &str) {
        fs::remove_file(self.harness.host_hooks_dir().join(event)).expect("remove the host hook");
    }

    /// The entries of the log `name`; none while it does not exist.
    fn entries(&self, name: &str) -> Vec<String> {
        match fs::read_to_string(self.logs.join(name)) {
            Ok(text) => text.lines().map(str::to_owned).collect(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => panic!("read {name}: {error}"),
        }
    }

    fn host_ran(&self, event: &str) -> bool {
        self.entries("host.log").iter().any(|entry| entry == event)
    }

    /// The repository-script entries of the session `id`.
    fn repo_entries_of(&self, id: &str) -> Vec<String> {
        let suffix = format!(":{id}");
        self.entries("repo.log")
            .into_iter()
            .filter(|entry| entry.ends_with(&suffix))
            .collect()
    }

    async fn wait_for_host(&self, event: &str) {
        wait_until(&format!("the host {event} hook"), || async {
            self.host_ran(event).then_some(())
        })
        .await;
    }

    /// Initializes the fixture repository with `files` committed: each is a
    /// path below the repository and the script it holds.
    fn init_repo(&self, files: &[(String, String)]) {
        fs::create_dir_all(&self.repo).expect("create the repository");
        self.git(&["-c", "init.defaultBranch=main", "init", "-q"]);
        self.git(&["config", "user.email", "test@example.com"]);
        self.git(&["config", "user.name", "Test"]);
        self.git(&["config", "commit.gpgsign", "false"]);
        fs::write(self.repo.join("README.md"), "init\n").expect("write README");
        for (relative, body) in files {
            let path = self.repo.join(relative);
            fs::create_dir_all(path.parent().expect("script parent")).expect("create directory");
            write_script(&path, body);
        }
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", "a pull request with hooks"]);
    }

    /// Registers the repository and allows the hook scripts of its checkout,
    /// so a session without the switch runs them.
    async fn allow_repo_hooks(&self) {
        let repo = path_str(&self.repo).to_owned();
        let (code, added) = self.harness.json(&["project", "add", &repo]).await;
        assert_eq!(code, 0, "{added}");
        let project = added["ok"]["id"].as_str().expect("project id").to_owned();
        let (code, allowed) = self
            .harness
            .json(&["project", "hooks", &project, "--yes"])
            .await;
        assert_eq!(code, 0, "{allowed}");
    }

    /// An in-repo script for every event plus the legacy setup script, each
    /// appending to `repo.log`.
    fn repo_hook_files(&self) -> Vec<(String, String)> {
        let mut files: Vec<_> = EVENTS
            .iter()
            .map(|event| {
                (
                    format!(".pohunek/hooks/{event}"),
                    self.appending("repo.log", &format!("repo:{event}:$POHUNEK_SESSION_ID")),
                )
            })
            .collect();
        files.push((
            ".pohunek/setup".to_owned(),
            self.appending("repo.log", "repo:setup:$POHUNEK_SESSION_ID"),
        ));
        files
    }

    fn git(&self, args: &[&str]) -> String {
        let output = pohunek_test_support::git::command()
            .args(args)
            .current_dir(&self.repo)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// `session new --agent toggler` on `branch` of the fixture repository,
    /// with the switch when `skip` is set.
    async fn new_on_branch(&self, branch: &str, skip: bool) -> (i32, Value) {
        self.new_with_agent("toggler", branch, skip).await
    }

    /// `session new --agent <agent>` on `branch` of the fixture repository,
    /// with the switch when `skip` is set.
    async fn new_with_agent(&self, agent: &str, branch: &str, skip: bool) -> (i32, Value) {
        let repo = path_str(&self.repo).to_owned();
        let mut args = vec![
            "session", "new", "--agent", agent, "--repo", &repo, "--branch", branch,
        ];
        if skip {
            args.push("--no-repo-hooks");
        }
        self.harness.json(&args).await
    }

    async fn created_on_branch(&self, branch: &str, skip: bool) -> String {
        self.created_with_agent("toggler", branch, skip).await
    }

    async fn created_with_agent(&self, agent: &str, branch: &str, skip: bool) -> String {
        let (code, created) = self.new_with_agent(agent, branch, skip).await;
        assert_eq!(code, 0, "{created}");
        assert_eq!(
            created["ok"]["skip_repo_hooks"].as_bool().unwrap_or(false),
            skip,
            "{created}"
        );
        created["ok"]["id"].as_str().expect("session id").to_owned()
    }

    async fn inspected(&self, id: &str) -> Value {
        let (code, inspected) = self.harness.json(&["session", "inspect", id]).await;
        assert_eq!(code, 0, "{inspected}");
        inspected["ok"].clone()
    }

    /// Stops the session and waits for the host `session-stop` script.
    async fn stop(&self, id: &str) {
        let (code, stopped) = self.harness.json(&["session", "stop", id]).await;
        assert_eq!(code, 0, "{stopped}");
        self.wait_for_host("session-stop").await;
    }

    async fn remove(&self, id: &str) {
        let (code, removed) = self.harness.json(&["session", "rm", id]).await;
        assert_eq!(code, 0, "{removed}");
    }

    async fn stop_and_remove(&self, id: &str) {
        self.stop(id).await;
        self.remove(id).await;
    }

    /// The worktrees git lists for the fixture repository.
    fn worktrees(&self) -> usize {
        self.git(&["worktree", "list", "--porcelain"])
            .lines()
            .filter(|line| line.starts_with("worktree "))
            .count()
    }

    fn branch_exists(&self, branch: &str) -> bool {
        pohunek_test_support::git::command()
            .args([
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ])
            .current_dir(&self.repo)
            .output()
            .expect("run git")
            .status
            .success()
    }

    async fn session_count(&self) -> usize {
        let (code, listed) = self.harness.json(&["session", "list"]).await;
        assert_eq!(code, 0, "{listed}");
        listed["ok"].as_array().expect("sessions").len()
    }
}

fn write_script(path: &Path, body: &str) {
    fs::write(path, body).expect("write the hook script");
    fs::set_permissions(path, fs::Permissions::from_mode(SCRIPT_MODE)).expect("script mode");
}

/// D1, rows 1, 3 and 4: a switched worktree session over a checkout holding
/// every in-repo hook and `.pohunek/setup` runs none of them, on create, start,
/// agent-state, stop and removal, and still none after a daemon restart that
/// adopts it, while the host layer runs for every event.
#[tokio::test]
async fn a_switched_session_runs_no_repository_hook_through_its_life_and_a_restart() {
    let scene = Scene::start(Vec::new(), &EVENTS).await;
    scene.init_repo(&scene.repo_hook_files());

    let id = scene.created_on_branch("review/pr-7", true).await;
    for event in ["pre-create", "post-create", "session-start", "agent-state"] {
        scene.wait_for_host(event).await;
    }
    let inspected = scene.inspected(&id).await;
    assert_eq!(inspected["skip_repo_hooks"], true, "{inspected}");
    let human = scene.harness.run(&["session", "inspect", &id]).await;
    assert!(
        String::from_utf8_lossy(&human.stdout).contains("repo_hooks"),
        "{}",
        String::from_utf8_lossy(&human.stdout)
    );

    let Scene {
        harness,
        repo,
        logs,
    } = scene;
    // The stopped daemon's hooks have ended with its runtime, so every entry
    // of the cleared log comes from the daemon that adopts the session.
    let surviving = harness.shut_down().await;
    fs::remove_file(logs.join("host.log")).expect("clear the host log");
    let scene = Scene {
        harness: Harness::start_over(surviving).await,
        repo,
        logs,
    };
    // The adopted session keeps the switch, and the restarted daemon's own
    // agent-state, stop and remove hooks skip the repository layer.
    scene.wait_for_host("agent-state").await;
    let inspected = scene.inspected(&id).await;
    assert_eq!(inspected["skip_repo_hooks"], true, "{inspected}");
    scene.stop_and_remove(&id).await;
    for event in ["pre-remove", "post-remove"] {
        assert!(scene.host_ran(event), "the host {event} hook ran");
    }

    assert_eq!(
        scene.entries("repo.log"),
        Vec::<String>::new(),
        "no repository hook ran"
    );
    scene.harness.stop().await;
}

/// Row 2 (control): without the switch the same fixture runs the repository
/// script of every event, so an empty repository log above is evidence.
#[tokio::test]
async fn without_the_switch_every_repository_hook_runs() {
    let scene = Scene::start(Vec::new(), &EVENTS).await;
    scene.init_repo(&scene.repo_hook_files());
    scene.allow_repo_hooks().await;

    let id = scene.created_on_branch("review/pr-8", false).await;
    scene.wait_for_host("agent-state").await;
    let inspected = scene.inspected(&id).await;
    assert!(inspected.get("skip_repo_hooks").is_none(), "{inspected}");
    scene.stop(&id).await;
    // The removal deletes the directory the repository script starts in.
    let stopped = format!("repo:session-stop:{id}");
    wait_until("the repository session-stop hook", || async {
        scene.repo_entries_of(&id).contains(&stopped).then_some(())
    })
    .await;
    scene.remove(&id).await;

    for event in EVENTS {
        let entry = format!("repo:{event}:{id}");
        wait_until(&format!("the repository {event} hook"), || async {
            scene.repo_entries_of(&id).contains(&entry).then_some(())
        })
        .await;
    }
    let ran = scene.repo_entries_of(&id);
    assert!(
        !ran.contains(&format!("repo:setup:{id}")),
        "the hook file wins over the legacy setup script: {ran:?}"
    );
    scene.harness.stop().await;
}

/// D1 legacy half: a checkout whose only post-create script is the legacy
/// `.pohunek/setup` runs it without the switch and not with it.
#[tokio::test]
async fn a_legacy_setup_script_runs_only_without_the_switch() {
    let scene = Scene::start(Vec::new(), &["post-create"]).await;
    let setup = vec![(
        ".pohunek/setup".to_owned(),
        scene.appending("repo.log", "repo:setup:$POHUNEK_SESSION_ID"),
    )];
    scene.init_repo(&setup);
    scene.allow_repo_hooks().await;

    let skipped = scene.created_on_branch("review/legacy-skip", true).await;
    assert_eq!(scene.entries("host.log"), vec!["post-create".to_owned()]);
    assert_eq!(scene.entries("repo.log"), Vec::<String>::new());

    let control = scene.created_on_branch("review/legacy-run", false).await;
    assert_eq!(
        scene.entries("repo.log"),
        vec![format!("repo:setup:{control}")]
    );

    for id in [skipped, control] {
        let (code, removed) = scene.harness.json(&["session", "rm", &id]).await;
        assert_eq!(code, 0, "{removed}");
    }
    scene.harness.stop().await;
}

/// Row 11: a `.pohunek` that is a symlink to a directory outside the checkout,
/// whose `hooks/post-create` is itself a symlink to a script elsewhere, runs
/// nothing under the switch. The control run without it follows both links.
#[tokio::test]
async fn linked_hook_paths_cannot_bring_the_repository_layer_back() {
    let scene = Scene::start(Vec::new(), &["post-create"]).await;
    let outside = scene.harness.env.root().join("outside-hooks");
    fs::create_dir_all(outside.join("hooks")).expect("create the outside hook directory");
    let target = scene.harness.env.root().join("outside-script");
    write_script(
        &target,
        &scene.appending("repo.log", "repo:linked-post-create:$POHUNEK_SESSION_ID"),
    );
    std::os::unix::fs::symlink(&target, outside.join("hooks/post-create"))
        .expect("link the hook file");
    write_script(
        &outside.join("setup"),
        &scene.appending("repo.log", "repo:linked-setup:$POHUNEK_SESSION_ID"),
    );
    scene.init_repo(&[]);
    std::os::unix::fs::symlink(&outside, scene.repo.join(".pohunek")).expect("link .pohunek");
    scene.git(&["add", "-A"]);
    scene.git(&["commit", "-q", "-m", "link the hooks"]);
    scene.allow_repo_hooks().await;

    let skipped = scene.created_on_branch("review/linked-skip", true).await;
    assert_eq!(scene.entries("host.log"), vec!["post-create".to_owned()]);
    assert_eq!(scene.entries("repo.log"), Vec::<String>::new());

    let control = scene.created_on_branch("review/linked-run", false).await;
    assert_eq!(
        scene.entries("repo.log"),
        vec![format!("repo:linked-post-create:{control}")],
        "the links resolve when the layer runs"
    );

    for id in [skipped, control] {
        let (code, removed) = scene.harness.json(&["session", "rm", &id]).await;
        assert_eq!(code, 0, "{removed}");
    }
    scene.harness.stop().await;
}

/// Rows 7 to 9: `hooks.required = ["post-create"]` with no host-global
/// post-create script refuses a switched create with `hook_required_skipped`
/// before anything runs or is created; the same create without the switch,
/// and a switched create once the host has the script, succeed.
#[tokio::test]
async fn a_required_hook_only_the_repository_could_run_refuses_the_switched_create() {
    let scene = Scene::start(vec![RequiredHook::PostCreate], &["pre-create"]).await;
    scene.init_repo(&scene.repo_hook_files());
    scene.allow_repo_hooks().await;

    let (code, refused) = scene.new_on_branch("review/refused", true).await;
    assert_ne!(code, 0, "{refused}");
    assert_eq!(refused["err"]["code"], "hook_required_skipped", "{refused}");
    assert_eq!(refused["err"]["class"], "configuration", "{refused}");
    assert_eq!(
        scene.entries("host.log"),
        Vec::<String>::new(),
        "no hook ran"
    );
    assert_eq!(
        scene.entries("repo.log"),
        Vec::<String>::new(),
        "no hook ran"
    );
    assert_eq!(scene.worktrees(), 1, "only the main checkout");
    assert!(!scene.branch_exists("review/refused"), "no branch");
    assert_eq!(scene.session_count().await, 0, "no session");
    let worktree_root = scene.harness.env.root().join("worktrees");
    let leftover = fs::read_dir(&worktree_root).map_or(0, Iterator::count);
    assert_eq!(leftover, 0, "no worktree directory");

    let control = scene.created_on_branch("review/control", false).await;
    assert!(
        scene
            .repo_entries_of(&control)
            .contains(&format!("repo:post-create:{control}")),
        "the repository satisfies the requirement without the switch"
    );

    scene.host_hook(
        "post-create",
        &scene.appending("host.log", "$POHUNEK_HOOK_EVENT"),
    );
    let switched = scene.created_on_branch("review/host-script", true).await;
    assert!(scene.host_ran("post-create"), "the host script ran");
    assert_eq!(scene.repo_entries_of(&switched), Vec::<String>::new());

    for id in [control, switched] {
        let (code, removed) = scene.harness.json(&["session", "rm", &id]).await;
        assert_eq!(code, 0, "{removed}");
    }
    scene.harness.stop().await;
}

/// Row 10: the host post-create script the check found is gone when the
/// post-create step runs (here the host pre-create hook removes it). The
/// switched create is refused with `hook_required_skipped` at that step and
/// rolled back, instead of succeeding with no post-create at all.
#[tokio::test]
async fn a_host_script_removed_after_the_check_still_refuses_the_switched_create() {
    let scene = Scene::start(vec![RequiredHook::PostCreate], &[]).await;
    scene.init_repo(&scene.repo_hook_files());
    let host_post_create = scene.harness.host_hooks_dir().join("post-create");
    scene.host_hook(
        "post-create",
        &scene.appending("host.log", "$POHUNEK_HOOK_EVENT"),
    );
    scene.host_hook(
        "pre-create",
        &format!(
            "#!/bin/sh\nrm -f '{}'\nprintf 'pre-create\\n' >> '{}'\n",
            host_post_create.display(),
            scene.logs.join("host.log").display()
        ),
    );

    let (code, refused) = scene.new_on_branch("review/vanished", true).await;
    assert_ne!(code, 0, "{refused}");
    assert_eq!(refused["err"]["code"], "hook_required_skipped", "{refused}");
    assert_eq!(scene.entries("host.log"), vec!["pre-create".to_owned()]);
    assert_eq!(scene.entries("repo.log"), Vec::<String>::new());
    assert_eq!(scene.worktrees(), 1, "the checkout is rolled back");
    assert_eq!(scene.session_count().await, 0, "no session");
    scene.remove_host_hook("pre-create");
    scene.harness.stop().await;
}

/// Row 6: a switched create whose required host post-create fails is rolled
/// back with the host remove hooks only; no repository script of the checkout
/// runs during the compensation, and the error names none as skipped.
#[tokio::test]
async fn the_rollback_of_a_switched_create_runs_no_repository_hook() {
    let scene = Scene::start(
        vec![RequiredHook::PostCreate],
        &["pre-create", "pre-remove", "post-remove"],
    )
    .await;
    scene.init_repo(&scene.repo_hook_files());
    scene.host_hook("post-create", "#!/bin/sh\nexit 1\n");

    let (code, failed) = scene.new_on_branch("review/rollback", true).await;
    assert_ne!(code, 0, "{failed}");
    assert_eq!(failed["err"]["code"], "hook_required_failed", "{failed}");
    let message = failed["err"]["msg"].as_str().expect("error message");
    assert!(!message.contains("not run because of it"), "{message}");
    assert_eq!(
        scene.entries("host.log"),
        vec![
            "pre-create".to_owned(),
            "pre-remove".to_owned(),
            "post-remove".to_owned()
        ]
    );
    assert_eq!(scene.entries("repo.log"), Vec::<String>::new());
    assert_eq!(scene.worktrees(), 1, "the checkout is rolled back");
    scene.harness.stop().await;
}

/// Row 12: an in-place session started with the switch in a checkout holding
/// session hooks runs none of them; the host layer runs.
#[tokio::test]
async fn an_in_place_switched_session_runs_no_session_hook_of_its_directory() {
    let scene = Scene::start(
        Vec::new(),
        &["session-start", "agent-state", "session-stop"],
    )
    .await;
    scene.init_repo(&scene.repo_hook_files());
    let cwd = path_str(&scene.repo).to_owned();

    let (code, created) = scene
        .harness
        .json(&[
            "session",
            "new",
            "--agent",
            "toggler",
            "--cwd",
            &cwd,
            "--no-repo-hooks",
        ])
        .await;
    assert_eq!(code, 0, "{created}");
    assert_eq!(created["ok"]["skip_repo_hooks"], true, "{created}");
    let id = created["ok"]["id"].as_str().expect("session id").to_owned();
    for event in ["session-start", "agent-state"] {
        scene.wait_for_host(event).await;
    }
    scene.stop_and_remove(&id).await;

    assert_eq!(scene.entries("repo.log"), Vec::<String>::new());
    scene.harness.stop().await;
}

/// Row 14: a repeat of a keyed create that differs only in the switch is a
/// `session_request_conflict`, in both directions, while an identical repeat
/// replays the session.
#[tokio::test]
async fn a_keyed_repeat_that_differs_only_in_the_switch_conflicts() {
    let scene = Scene::start(Vec::new(), &[]).await;
    scene.init_repo(&[]);
    let cwd = path_str(&scene.repo).to_owned();
    let keyed = |key: &'static str, skip: bool| {
        let mut args = vec![
            "session",
            "new",
            "--agent",
            "toggler",
            "--cwd",
            cwd.as_str(),
            "--request-id",
            key,
        ];
        if skip {
            args.push("--no-repo-hooks");
        }
        args
    };

    for (key, first_skip) in [("req-2366-skip", true), ("req-2366-run", false)] {
        let (code, first) = scene.harness.json(&keyed(key, first_skip)).await;
        assert_eq!(code, 0, "{first}");
        let (code, replay) = scene.harness.json(&keyed(key, first_skip)).await;
        assert_eq!(code, 0, "{replay}");
        assert_eq!(replay["ok"]["replayed"], true, "{replay}");
        assert_eq!(replay["ok"]["id"], first["ok"]["id"], "{replay}");
        let (code, other) = scene.harness.json(&keyed(key, !first_skip)).await;
        assert_ne!(code, 0, "{other}");
        assert_eq!(other["err"]["code"], "session_request_conflict", "{other}");
    }
    scene.harness.stop().await;
}

/// D2 and item 3: `host inspect --json` advertises the switch and names which
/// events have a host-global script, without a path; the human output lists
/// those events.
#[tokio::test]
async fn host_inspect_advertises_the_switch_and_the_host_hook_scripts() {
    let scene = Scene::start(Vec::new(), &["post-create", "session-stop"]).await;

    let (code, inspected) = scene.harness.json(&["host", "inspect", "local"]).await;
    assert_eq!(code, 0, "{inspected}");
    let caps = &inspected["ok"];
    assert_eq!(
        caps["session_new_skip_repo_hooks_supported"], true,
        "{caps}"
    );
    assert_eq!(
        caps["host_hooks"],
        serde_json::json!({
            "pre_create": false,
            "post_create": true,
            "pre_remove": false,
            "post_remove": false,
            "session_start": false,
            "session_stop": true,
            "agent_state": false
        }),
        "{caps}"
    );
    let hooks_dir = scene.harness.host_hooks_dir();
    assert!(
        !inspected.to_string().contains(path_str(&hooks_dir)),
        "no hook path is reported: {inspected}"
    );

    let human = scene.harness.run(&["host", "inspect", "local"]).await;
    let text = String::from_utf8_lossy(&human.stdout);
    assert!(
        text.contains("host_hooks:         post-create, session-stop"),
        "{text}"
    );
    scene.harness.stop().await;
}

/// The git hooks the fixture repository of the git-hook scenarios commits.
const GIT_HOOKS: [&str; 3] = [
    "post-index-change",
    "post-checkout",
    "reference-transaction",
];

/// A profile `[env]` that sets git settings of its own through
/// `GIT_CONFIG_COUNT` pairs, which a switched launch keeps: `user.name`, and
/// the configured hook `agent-lint` (`tools/config-hook`, on
/// `post-index-change`), which only the agent's git sees.
const SEEDED_GIT_ENV: &str = r#"GIT_CONFIG_COUNT = "3"
GIT_CONFIG_KEY_0 = "user.name"
GIT_CONFIG_VALUE_0 = "Seeded"
GIT_CONFIG_KEY_1 = "hook.agent-lint.command"
GIT_CONFIG_VALUE_1 = "tools/config-hook agent-lint"
GIT_CONFIG_KEY_2 = "hook.agent-lint.event"
GIT_CONFIG_VALUE_2 = "post-index-change"
"#;

/// The `GIT_CONFIG_COUNT` the switched agent sees: the three pairs of
/// [`SEEDED_GIT_ENV`], the hook path and fsmonitor pins, and two pins for
/// each configured hook it sees (`review-lint`, `agent-lint`).
const SWITCHED_AGENT_COUNT: &str = "9";

/// The tracked file the git-hook scenarios move the mtime of, so that the
/// next `git status` in the checkout rewrites the index and git runs
/// `post-index-change` when its hooks are on.
const TRACKED_FILE: &str = "README.md";

/// The tracked file whose diff goes through the fixture's textconv driver.
const CONVERTED_FILE: &str = "notes.txt";

/// The tracked files of the fixture's two filter drivers, `plain` and
/// `a=b.c` (a name `git -c` cannot express). `plain` is `required`, so a
/// git command that empties its commands but keeps it required fails. They
/// sort after `tools/`, so a checkout writes the filter program before it
/// smudges them.
const FILTERED_FILES: [&str; 2] = ["zz.dat", "zz.eq"];

/// An untracked file the `plain` filter driver applies to, which
/// `session diff` renders through `git diff --no-index`.
const UNTRACKED_FILTERED_FILE: &str = "zz-new.dat";

impl Scene {
    /// A fixture repository whose base branch carries a git hook for each of
    /// [`GIT_HOOKS`] below `.githooks`, and whose configuration names that
    /// directory with a relative `core.hooksPath` (husky style), so a git
    /// command run inside a checkout resolves the hooks of that checkout.
    ///
    /// The configuration also names more programs by a path inside the
    /// checkout: `core.fsmonitor=tools/fsmonitor`, which `git status` and
    /// `git diff` run, the textconv driver `tools/textconv` that the committed
    /// `.gitattributes` selects for `*.txt`, the filter drivers `plain`
    /// (`*.dat`, clean and smudge) and `a=b.c` (`*.eq`, clean) whose program is
    /// `tools/filter`, and the configured hook `review-lint`
    /// (`tools/config-hook`, on `post-checkout` and `post-index-change`).
    ///
    /// Each program appends `<name>:<GIT_CONFIG_COUNT>` to `git.log` (a hook
    /// `git:<hook>:...`, a filter `filter:<clean|smudge|clean-eq>:...`, a
    /// configured hook `config-hook:<review-lint|agent-lint>:...`); the
    /// daemon's own git commands of a session without the switch carry no
    /// count and log `daemon`.
    fn init_git_hook_repo(&self) {
        let marker = |name: &str| format!("{name}:${{GIT_CONFIG_COUNT:-daemon}}");
        let mut files: Vec<_> = GIT_HOOKS
            .iter()
            .map(|hook| {
                (
                    format!(".githooks/{hook}"),
                    self.appending("git.log", &marker(&format!("git:{hook}"))),
                )
            })
            .collect();
        // A failing fsmonitor hook makes git fall back to a full scan.
        files.push((
            "tools/fsmonitor".to_owned(),
            format!(
                "{}exit 1\n",
                self.appending("git.log", &marker("fsmonitor"))
            ),
        ));
        files.push((
            "tools/textconv".to_owned(),
            format!(
                "{}cat \"$1\"\n",
                self.appending("git.log", &marker("textconv"))
            ),
        ));
        files.push((
            "tools/filter".to_owned(),
            format!("{}cat\n", self.appending("git.log", &marker("filter:$1"))),
        ));
        files.push((
            "tools/config-hook".to_owned(),
            self.appending("git.log", &marker("config-hook:$1")),
        ));
        files.push((
            ".gitattributes".to_owned(),
            "*.txt diff=conv\n*.dat filter=plain\n*.eq filter=a=b.c\n".to_owned(),
        ));
        files.push((CONVERTED_FILE.to_owned(), "reviewed\n".to_owned()));
        for filtered in FILTERED_FILES {
            files.push((filtered.to_owned(), "filtered\n".to_owned()));
        }
        self.init_repo(&files);
        self.git(&["config", "core.hooksPath", ".githooks"]);
        self.git(&["config", "core.fsmonitor", "tools/fsmonitor"]);
        self.git(&["config", "diff.conv.textconv", "tools/textconv"]);
        self.git(&["config", "filter.plain.clean", "tools/filter clean"]);
        self.git(&["config", "filter.plain.smudge", "tools/filter smudge"]);
        self.git(&["config", "filter.plain.required", "true"]);
        self.git(&["config", "filter.a=b.c.clean", "tools/filter clean-eq"]);
        self.git(&[
            "config",
            "hook.review-lint.command",
            "tools/config-hook review-lint",
        ]);
        for event in ["post-checkout", "post-index-change"] {
            self.git(&["config", "--add", "hook.review-lint.event", event]);
        }
    }

    /// Changes the converted file and the filtered files and adds an
    /// untracked filtered file in `checkout`, and moves the tracked file's
    /// mtime, so the next `session diff` runs the textconv driver and both
    /// clean filters (tracked and `--no-index`) and its `git status` rewrites
    /// the index.
    fn edit_checkout(checkout: &Path, seconds_ahead: u64) {
        fs::write(
            checkout.join(CONVERTED_FILE),
            "changed by the pull request\n",
        )
        .expect("change the converted file");
        for filtered in FILTERED_FILES.into_iter().chain([UNTRACKED_FILTERED_FILE]) {
            fs::write(
                checkout.join(filtered),
                format!("changed {seconds_ahead}\n"),
            )
            .expect("change a filtered file");
        }
        Scene::stale_index(checkout, seconds_ahead);
    }

    /// A host-global `session-start` script that records the
    /// `core.hooksPath` and the `hook.review-lint.enabled` git resolves in the
    /// session's directory.
    fn host_git_probe(&self) {
        self.host_hook(
            "session-start",
            &format!(
                "#!/bin/sh\nprintf 'host-git:%s:%s\\n' \"$(git config --get core.hooksPath)\" \
                 \"$(git config --get hook.review-lint.enabled)\" >> '{}'\n",
                self.logs.join("host.log").display()
            ),
        );
    }

    /// The `git-agent` profile: an agent that records the `core.hooksPath`,
    /// `user.name` and `GIT_CONFIG_COUNT` it sees in its checkout, moves the
    /// tracked file's mtime and runs `git status` there, then waits.
    fn git_agent_profile(&self, env: &str) {
        let script = self.logs.join("git-agent.sh");
        write_script(
            &script,
            &format!(
                "#!/bin/sh\n\
                 printf 'agent:%s:%s:%s\\n' \"$(git config --get core.hooksPath)\" \
                 \"$(git config --get user.name)\" \"$GIT_CONFIG_COUNT\" >> '{log}'\n\
                 touch -m -t 203001010000 {TRACKED_FILE}\n\
                 git status --porcelain > /dev/null\n\
                 printf 'agent:done\\n' >> '{log}'\n\
                 exec sleep 600\n",
                log = self.logs.join("agent.log").display()
            ),
        );
        self.harness.profile(
            "git-agent",
            &format!(
                "base = \"shell\"\nprogram = \"/bin/sh\"\nargs = [\"{}\"]\n[env]\n{env}",
                script.display()
            ),
        );
    }

    async fn wait_for_entry(&self, log: &str, entry: &str) {
        wait_until(&format!("{entry} in {log}"), || async {
            self.entries(log)
                .iter()
                .any(|seen| seen == entry)
                .then_some(())
        })
        .await;
    }

    /// Moves the tracked file's mtime in `checkout`, so the next `git status`
    /// there rewrites the index.
    fn stale_index(checkout: &Path, seconds_ahead: u64) {
        let modified = std::time::SystemTime::now()
            + std::time::Duration::from_secs(86_400 * 365 * 10 + seconds_ahead);
        fs::File::options()
            .write(true)
            .open(checkout.join(TRACKED_FILE))
            .expect("open the tracked file")
            .set_modified(modified)
            .expect("move the tracked file's mtime");
    }

    /// `session diff <id>`, which must succeed.
    async fn diffed(&self, id: &str) {
        let (code, diff) = self.harness.json(&["session", "diff", id]).await;
        assert_eq!(code, 0, "{diff}");
    }

    async fn stopped_and_removed(&self, id: &str) {
        let (code, stopped) = self.harness.json(&["session", "stop", id]).await;
        assert_eq!(code, 0, "{stopped}");
        let (code, removed) = self.harness.json(&["session", "rm", id]).await;
        assert_eq!(code, 0, "{removed}");
    }
}

/// Git's own hooks, rows 19 to 21, 23 and 24: with a relative
/// `core.hooksPath`, `core.fsmonitor`, textconv driver and filter drivers
/// naming programs the checkout carries, a switched session runs no hook,
/// fsmonitor or textconv program: not through the daemon's git commands
/// (create, `session diff`, removal), not through the agent's git and not
/// through a host-global script's git. That includes the configured hooks
/// (`hook.<name>.command`, run by git 2.54 or newer), among them one only the
/// agent's own `GIT_CONFIG_COUNT` pairs define. The daemon's git runs no
/// filter program either; the agent's own git applies the configured filters,
/// so its filter runs (count [`SWITCHED_AGENT_COUNT`]) are the only entries
/// the log may hold. The agent still sees its own settings: the pinned
/// settings are appended behind them.
#[tokio::test]
async fn a_switched_session_runs_no_git_hook_its_checkout_carries() {
    let scene = Scene::start(Vec::new(), &[]).await;
    scene.init_git_hook_repo();
    scene.host_git_probe();
    scene.git_agent_profile(SEEDED_GIT_ENV);

    let id = scene
        .created_with_agent("git-agent", "review/git-hooks", true)
        .await;
    scene.wait_for_entry("agent.log", "agent:done").await;
    assert_eq!(
        scene.entries("agent.log").first().map(String::as_str),
        Some(format!("agent:/dev/null:Seeded:{SWITCHED_AGENT_COUNT}").as_str()),
        "the agent's git sees no hook path and keeps its own setting"
    );
    scene
        .wait_for_entry("host.log", "host-git:/dev/null:false")
        .await;

    let inspected = scene.inspected(&id).await;
    let checkout = PathBuf::from(inspected["worktree_path"].as_str().expect("worktree path"));
    Scene::edit_checkout(&checkout, 1);
    scene.diffed(&id).await;
    scene.stopped_and_removed(&id).await;

    let agent_filter_run = |entry: &String| {
        entry.starts_with("filter:") && entry.ends_with(&format!(":{SWITCHED_AGENT_COUNT}"))
    };
    assert_eq!(
        scene
            .entries("git.log")
            .into_iter()
            .filter(|entry| !agent_filter_run(entry))
            .collect::<Vec<_>>(),
        Vec::<String>::new(),
        "no git hook, configured hook, fsmonitor, textconv or daemon-side filter program of the \
         checkout ran"
    );
    scene.harness.stop().await;
}

/// Control of rows 19 to 21 and 23 to 25: the same fixture without the switch
/// runs the checkout's git hook and fsmonitor through the agent's
/// `git status`, the smudge filter through the daemon's checkout, the hook,
/// fsmonitor, textconv and both clean filters through the daemon's git of
/// `session diff`, and a host-global script's git resolves the checkout's hook
/// directory, so the log above is evidence. With git 2.54 or newer it also
/// runs both configured hooks through the agent's git and `review-lint`
/// through the daemon's checkout and diff; with older git, which ignores
/// `hook.*` settings, those checks are skipped and say so.
#[tokio::test]
async fn without_the_switch_the_checkout_git_hooks_run() {
    let scene = Scene::start(Vec::new(), &[]).await;
    scene.init_git_hook_repo();
    scene.host_git_probe();
    scene.git_agent_profile(SEEDED_GIT_ENV);

    let id = scene
        .created_with_agent("git-agent", "review/git-hooks-run", false)
        .await;
    scene.wait_for_entry("agent.log", "agent:done").await;
    assert_eq!(
        scene.entries("agent.log").first().map(String::as_str),
        Some("agent:.githooks:Seeded:3"),
    );
    scene
        .wait_for_entry("host.log", "host-git:.githooks:")
        .await;
    for entry in ["git:post-index-change:3", "fsmonitor:3"] {
        scene.wait_for_entry("git.log", entry).await;
    }
    let config_hooks = pohunek_test_support::git::runs_config_hooks();
    if config_hooks {
        for entry in [
            "config-hook:review-lint:3",
            "config-hook:agent-lint:3",
            "config-hook:review-lint:daemon",
        ] {
            scene.wait_for_entry("git.log", entry).await;
        }
    } else {
        eprintln!(
            "skipping the configured-hook checks: the host git predates {}.{}, which ignores \
             hook.<name>.command",
            pohunek_test_support::git::CONFIG_HOOKS_SINCE.0,
            pohunek_test_support::git::CONFIG_HOOKS_SINCE.1
        );
    }

    assert!(
        scene
            .entries("git.log")
            .iter()
            .any(|entry| entry == "filter:smudge:daemon"),
        "the daemon's checkout ran the smudge filter: {:?}",
        scene.entries("git.log")
    );

    let inspected = scene.inspected(&id).await;
    let checkout = PathBuf::from(inspected["worktree_path"].as_str().expect("worktree path"));
    let count = |entry: &str| {
        scene
            .entries("git.log")
            .iter()
            .filter(|seen| seen.as_str() == entry)
            .count()
    };
    let mut ran_by_diff = vec![
        "git:post-index-change:daemon",
        "fsmonitor:daemon",
        "textconv:daemon",
        "filter:clean:daemon",
        "filter:clean-eq:daemon",
    ];
    if config_hooks {
        ran_by_diff.push("config-hook:review-lint:daemon");
    }
    let before: Vec<_> = ran_by_diff
        .into_iter()
        .map(|entry| (entry, count(entry)))
        .collect();
    Scene::edit_checkout(&checkout, 2);
    scene.diffed(&id).await;
    for (entry, earlier) in before {
        assert!(
            count(entry) > earlier,
            "the diff's git ran {entry}: {:?}",
            scene.entries("git.log")
        );
    }
    scene.stopped_and_removed(&id).await;
    scene.harness.stop().await;
}

/// Row 22: an agent environment that could set `core.hooksPath` back
/// (`GIT_CONFIG_PARAMETERS`), whose `GIT_CONFIG_COUNT` cannot be extended,
/// or in which git cannot list the configured hooks (a pair without its key)
/// refuses the switched create with `git_hooks_env_conflict`, naming no
/// value, and leaves no session or checkout; without the switch the same
/// profiles start.
#[tokio::test]
async fn an_agent_environment_that_could_turn_git_hooks_back_on_refuses_the_switch() {
    let scene = Scene::start(Vec::new(), &[]).await;
    scene.init_repo(&[]);
    for (name, env, value) in [
        (
            "git-params",
            "GIT_CONFIG_PARAMETERS = \"'core.hookspath'='.githooks'\"\n",
            ".githooks",
        ),
        ("git-count", "GIT_CONFIG_COUNT = \"two\"\n", "two"),
        (
            "git-unlisted",
            "GIT_CONFIG_COUNT = \"1\"\nGIT_CONFIG_VALUE_0 = \"keyless-value\"\n",
            "keyless-value",
        ),
    ] {
        scene
            .harness
            .profile(name, &format!("{TOGGLING_PROFILE}[env]\n{env}"));
        let (code, refused) = scene
            .new_with_agent(name, &format!("review/{name}"), true)
            .await;
        assert_ne!(code, 0, "{refused}");
        assert_eq!(
            refused["err"]["code"], "git_hooks_env_conflict",
            "{refused}"
        );
        assert_eq!(refused["err"]["class"], "configuration", "{refused}");
        assert!(
            !refused.to_string().contains(value),
            "the error names no value: {refused}"
        );
        assert_eq!(scene.session_count().await, 0, "no session");
        assert_eq!(scene.worktrees(), 1, "the checkout is rolled back");

        let control = scene
            .created_with_agent(name, &format!("review/{name}-run"), false)
            .await;
        let (code, removed) = scene.harness.json(&["session", "rm", &control]).await;
        assert_eq!(code, 0, "{removed}");
    }
    scene.harness.stop().await;
}

/// Initializes `directory` as a repository with one committed file `f` whose
/// attributes name the `probe` filter and diff drivers.
fn init_probed_repo(directory: &Path) {
    fs::create_dir_all(directory).expect("create the repository");
    git_in(directory, &["-c", "init.defaultBranch=main", "init", "-q"]);
    fs::write(
        directory.join(".gitattributes"),
        "f filter=probe diff=probe\n",
    )
    .expect("write the attributes");
    fs::write(directory.join("f"), "content\n").expect("write the file");
    git_in(directory, &["add", "-A"]);
    git_in(directory, &["commit", "-q", "-m", "content"]);
}

fn git_in(directory: &Path, args: &[&str]) -> String {
    let output = pohunek_test_support::git::command()
        .args(["-c", "protocol.file.allow=always"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(directory)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Gives every file a new modification time, so git reads each one again
/// through its filter.
fn make_stat_dirty(files: &[PathBuf], round: u64) {
    for file in files {
        let time = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(round);
        fs::File::options()
            .write(true)
            .open(file)
            .and_then(|file| file.set_modified(time))
            .expect("set the modification time");
    }
}

/// Filter drivers, hooks and textconv drivers that only a submodule, or a
/// submodule inside it, configures never run for a switched session: not for
/// its diff and not for its removal. Work inside the nested submodule still
/// keeps the worktree.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one session's life: control, diff, held removal and removal in order"
)]
async fn a_switched_session_runs_no_program_a_submodule_configures() {
    let scene = Scene::start(Vec::new(), &[]).await;
    let sources = scene.harness.env.root().join("sources");
    let inner = sources.join("inner");
    let outer = sources.join("outer");
    init_probed_repo(&inner);
    init_probed_repo(&outer);
    git_in(&outer, &["submodule", "add", "-q", path_str(&inner), "n"]);
    git_in(&outer, &["commit", "-q", "-m", "nest"]);
    scene.init_repo(&[]);
    git_in(
        &scene.repo,
        &["submodule", "add", "-q", path_str(&outer), "m"],
    );
    git_in(&scene.repo, &["commit", "-q", "-m", "add the submodule"]);

    // The removal holds a worktree with work only below the session it was
    // asked for, so the switched session is the child of another one.
    let parent = scene
        .harness
        .json(&["session", "new", "--agent", "shell"])
        .await;
    assert_eq!(parent.0, 0, "{}", parent.1);
    let parent = parent.1["ok"]["id"].as_str().expect("parent id").to_owned();
    let repo = path_str(&scene.repo).to_owned();
    let child = scene
        .harness
        .run_with_env(
            &[
                "session",
                "new",
                "--agent",
                "shell",
                "--repo",
                &repo,
                "--branch",
                "review/submodules",
                "--no-repo-hooks",
                "--json",
            ],
            &[
                ("POHUNEK_SESSION_ID", &parent),
                ("POHUNEK_DAEMON_ID", "d-submodules"),
            ],
        )
        .await;
    let child: Value = serde_json::from_slice(&child.stdout).expect("session JSON");
    let id = child["ok"]["id"].as_str().expect("session id").to_owned();
    let worktree = PathBuf::from(
        scene.inspected(&id).await["worktree_path"]
            .as_str()
            .expect("a worktree"),
    );
    git_in(
        &worktree,
        &["submodule", "update", "-q", "--init", "--recursive"],
    );
    let markers = scene.logs.join("markers");
    fs::create_dir_all(&markers).expect("create the marker directory");
    for (name, checkout) in [
        ("outer", worktree.join("m")),
        ("inner", worktree.join("m/n")),
    ] {
        let program = |kind: &str| {
            format!(
                "touch '{}'; cat",
                markers.join(format!("{name}-{kind}")).display()
            )
        };
        git_in(
            &checkout,
            &["config", "filter.probe.clean", &program("filter")],
        );
        git_in(
            &checkout,
            &["config", "diff.probe.textconv", &program("textconv")],
        );
        git_in(
            &checkout,
            &["config", "hook.probe.command", &program("hook")],
        );
        git_in(
            &checkout,
            &["config", "hook.probe.event", "post-index-change"],
        );
    }
    git_in(&worktree, &["config", "diff.submodule", "diff"]);
    let files = [worktree.join("m/f"), worktree.join("m/n/f")];
    let ran = || {
        let mut names: Vec<_> = fs::read_dir(&markers)
            .expect("read the markers")
            .map(|entry| {
                entry
                    .expect("marker")
                    .file_name()
                    .into_string()
                    .expect("name")
            })
            .collect();
        names.sort();
        names
    };
    let clear = || {
        for name in ran() {
            fs::remove_file(markers.join(name)).expect("remove a marker");
        }
    };

    // Control: plain git in the same checkout runs what the submodules name.
    make_stat_dirty(&files, 1);
    git_in(&worktree, &["status", "--porcelain"]);
    for name in ["outer-filter", "inner-filter"] {
        assert!(ran().contains(&name.to_owned()), "{:?}", ran());
    }
    clear();

    make_stat_dirty(&files, 2);
    let diff = scene.harness.run(&["session", "diff", &id]).await;
    assert!(
        diff.status.success(),
        "{}",
        String::from_utf8_lossy(&diff.stderr)
    );
    assert_eq!(ran(), Vec::<String>::new(), "session diff");

    let (code, stopped) = scene.harness.json(&["session", "stop", &id]).await;
    assert_eq!(code, 0, "{stopped}");
    fs::write(&files[1], "work nobody committed\n").expect("edit the nested file");
    let kept = scene
        .harness
        .run(&["session", "rm", &parent, "--with-children"])
        .await;
    let report = String::from_utf8_lossy(&kept.stdout).into_owned();
    assert!(
        report.contains("worktree_held: worktree_uncommitted"),
        "{report}"
    );
    assert_eq!(ran(), Vec::<String>::new(), "the unsaved-work check");

    fs::write(&files[1], "content\n").expect("restore the nested file");
    make_stat_dirty(&files, 3);
    let removed = scene
        .harness
        .run(&["session", "rm", &parent, "--with-children"])
        .await;
    assert!(
        removed.status.success(),
        "{}",
        String::from_utf8_lossy(&removed.stdout)
    );
    assert_eq!(ran(), Vec::<String>::new(), "the removal");
    assert!(!worktree.exists(), "the worktree is gone");
    scene.harness.stop().await;
}
