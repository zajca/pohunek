//! Repository hook scripts run only once the owner allows them, against a real
//! daemon and the real `pohunek` binary.
//!
//! Every host-global script appends its event to `host.log`, which is the
//! positive control that an event fired. Every repository script appends
//! `repo:<event>:<tag> <$0>` to `repo.log` when it runs.

// Rust guideline compliant 2026-06-26

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use pohunek_service_config::RequiredHook;
use pohunek_test_support::wait::wait_until;
use serde_json::Value;

#[path = "support/plugin_harness.rs"]
mod plugin_harness;

pub(crate) use plugin_harness::path_str;
use plugin_harness::Harness;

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

/// How long [`rpc`] waits for an answer.
const RPC_DEADLINE: std::time::Duration = std::time::Duration::from_secs(60);

/// An agent over the shell that keeps reporting progress (OSC 9;4) on and
/// off, so its activity keeps changing and the agent-state hook keeps firing.
/// Each phase outlasts the 700 ms after which the detector publishes a changed
/// state at the latest; a shorter one may never be shown.
const TOGGLING_PROFILE: &str = r#"base = "shell"
program = "/bin/sh"
args = ["-c", 'while :; do printf "\033]9;4;3\007"; sleep 1.0; printf "\033]9;4;0\007"; sleep 1.0; done']
"#;

/// A scenario's daemon, its fixture repository and the two hook logs.
pub(crate) struct Scene {
    harness: Harness,
    pub(crate) repo: PathBuf,
    logs: PathBuf,
}

impl Scene {
    /// The hermetic environment of the daemon.
    pub(crate) fn env(&self) -> &pohunek_test_support::env::TestEnv {
        &self.harness.env
    }

    pub(crate) async fn session_count(&self) -> usize {
        self.ok(&["session", "list"])
            .await
            .as_array()
            .expect("sessions")
            .len()
    }

    /// Removes every session and stops the daemon.
    pub(crate) async fn stop_all(self) {
        self.harness.stop().await;
    }

    pub(crate) async fn start(required: Vec<RequiredHook>, host_events: &[&str]) -> Self {
        let harness = Harness::start_durable_with_host_hooks(required).await;
        let logs = harness.env.root().join("hook-logs");
        fs::create_dir_all(&logs).expect("create the hook log directory");
        harness.profile("toggler", TOGGLING_PROFILE);
        let repo = harness.env.root().join("checkout");
        let scene = Self {
            harness,
            repo,
            logs,
        };
        for event in host_events {
            write_script(
                &scene.harness.host_hooks_dir().join(event),
                &format!(
                    "#!/bin/sh\necho \"$POHUNEK_HOOK_EVENT\" >> '{}'\n",
                    scene.logs.join("host.log").display()
                ),
            );
        }
        scene
    }

    /// A repository script that records its event, `tag` and `$0`.
    pub(crate) fn script(&self, event: &str, tag: &str) -> String {
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"repo:{event}:{tag} $0\" >> '{}'\n",
            self.logs.join("repo.log").display()
        )
    }

    /// A script file of the repository for every event.
    fn all_scripts(&self, tag: &str) -> Vec<(String, String)> {
        EVENTS
            .iter()
            .map(|event| (format!(".pohunek/hooks/{event}"), self.script(event, tag)))
            .collect()
    }

    pub(crate) fn init_repo(&self, files: &[(String, String)]) {
        fs::create_dir_all(&self.repo).expect("create the repository");
        self.git(&["-c", "init.defaultBranch=main", "init", "-q"]);
        self.git(&["config", "user.email", "test@example.com"]);
        self.git(&["config", "user.name", "Test"]);
        self.git(&["config", "commit.gpgsign", "false"]);
        fs::write(self.repo.join("README.md"), "init\n").expect("write README");
        self.commit(files, "initial");
    }

    pub(crate) fn commit(&self, files: &[(String, String)], message: &str) {
        for (relative, body) in files {
            let path = self.repo.join(relative);
            fs::create_dir_all(path.parent().expect("script parent")).expect("create directory");
            write_script(&path, body);
        }
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", message]);
    }

    pub(crate) fn git(&self, args: &[&str]) -> String {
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

    fn log(&self, name: &str) -> Vec<String> {
        match fs::read_to_string(self.logs.join(name)) {
            Ok(text) => text.lines().map(str::to_owned).collect(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => panic!("read {name}: {error}"),
        }
    }

    /// The repository-script entries of `event`, without their `$0`.
    pub(crate) fn ran(&self, event: &str) -> Vec<String> {
        let prefix = format!("repo:{event}:");
        self.log("repo.log")
            .iter()
            .filter_map(|line| line.strip_prefix(&prefix))
            .map(|rest| rest.split_once(' ').expect("tag and $0").0.to_owned())
            .collect()
    }

    fn host_count(&self, event: &str) -> usize {
        self.log("host.log")
            .iter()
            .filter(|line| *line == event)
            .count()
    }

    /// Waits until the host script of `event` ran `more` times beyond `seen`.
    async fn wait_for_host(&self, event: &str, seen: usize, more: usize) {
        wait_until(&format!("the host {event} hook"), || async {
            (self.host_count(event) >= seen + more).then_some(())
        })
        .await;
    }

    /// Waits until the repository script of `event` with `tag` ran.
    pub(crate) async fn wait_for_repo(&self, event: &str, tag: &str) {
        wait_until(&format!("the repository {event} hook {tag}"), || async {
            self.ran(event)
                .iter()
                .any(|entry| entry == tag)
                .then_some(())
        })
        .await;
    }

    pub(crate) async fn ok(&self, args: &[&str]) -> Value {
        let (code, document) = self.harness.json(args).await;
        assert_eq!(code, 0, "{args:?}: {document}");
        document["ok"].clone()
    }

    pub(crate) async fn project_add(&self) -> String {
        let repo = path_str(&self.repo).to_owned();
        self.ok(&["project", "add", &repo]).await["id"]
            .as_str()
            .expect("project id")
            .to_owned()
    }

    async fn allow(&self, project: &str) -> Value {
        self.ok(&["project", "hooks", project, "--yes"]).await
    }

    async fn allow_from(&self, project: &str, checkout: &str) -> Value {
        self.ok(&["project", "hooks", project, "--checkout", checkout, "--yes"])
            .await
    }

    /// Restarts the daemon over its store written back as schema 24, the way
    /// the first start after an upgrade finds it. Running sessions survive.
    pub(crate) async fn upgraded(self) -> Self {
        let Self {
            harness,
            repo,
            logs,
        } = self;
        let root = harness.env.root().to_path_buf();
        let surviving = harness.shut_down().await;
        let store = find_store(&root);
        let text = fs::read_to_string(&store).expect("read the store");
        assert!(text.contains("\"schema_version\":"), "{text}");
        let mut previous = String::new();
        for line in text.lines() {
            let mut record: Value = serde_json::from_str(line).expect("a store line");
            record["schema_version"] = 24.into();
            previous.push_str(&record.to_string());
            previous.push('\n');
        }
        fs::write(&store, previous).expect("write the previous schema");
        // The step the daemon binary runs before it builds its session registry.
        pohunek_daemon::store::Store::new(store)
            .migrate_to_current()
            .expect("migrate the store");
        Self {
            harness: Harness::start_over(surviving).await,
            repo,
            logs,
        }
    }

    /// How many scripts the permission of the only project names.
    fn allowed(&self) -> usize {
        let store = find_store(self.harness.env.root());
        fs::read_to_string(store)
            .expect("read the store")
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("a store line"))
            .filter(|record| record["kind"] == "project")
            .map(|record| record["allowed_hooks"].as_array().map_or(0, Vec::len))
            .sum()
    }

    /// `session new` of the toggling agent in a worktree on `branch`.
    pub(crate) async fn new_on(&self, branch: &str, extra: &[&str]) -> (i32, Value) {
        let repo = path_str(&self.repo).to_owned();
        let mut args = vec![
            "session", "new", "--agent", "toggler", "--repo", &repo, "--branch", branch,
        ];
        args.extend_from_slice(extra);
        self.harness.json(&args).await
    }

    /// Any command through the harness, with its exit status.
    pub(crate) async fn harness_json(&self, args: &[&str]) -> (i32, Value) {
        self.harness.json(args).await
    }

    pub(crate) async fn created_on(&self, branch: &str) -> Value {
        let (code, created) = self.new_on(branch, &[]).await;
        assert_eq!(code, 0, "{created}");
        created["ok"].clone()
    }

    /// `session new` of the toggling agent in a worktree of the repository
    /// `repo`, on `branch` started from `main`.
    async fn created_from(&self, repo: &str, branch: &str) -> Value {
        self.ok(&[
            "session",
            "new",
            "--agent",
            "toggler",
            "--repo",
            repo,
            "--branch",
            branch,
            "--base-branch",
            "main",
        ])
        .await
    }

    /// `session new` of the toggling agent in `directory` itself.
    async fn created_in(&self, directory: &Path) -> Value {
        let directory = path_str(directory).to_owned();
        self.ok(&["session", "new", "--agent", "toggler", "--cwd", &directory])
            .await
    }

    pub(crate) async fn worktree_of(&self, id: &str) -> String {
        self.ok(&["session", "inspect", id]).await["worktree_path"]
            .as_str()
            .expect("a worktree session")
            .to_owned()
    }

    /// Stops the session. Where the host has a `session-stop` script, waits
    /// for it, so the event has fired when this returns.
    async fn stop(&self, id: &str) {
        let stops = self.host_count("session-stop");
        self.ok(&["session", "stop", id]).await;
        if self.harness.host_hooks_dir().join("session-stop").is_file() {
            self.wait_for_host("session-stop", stops, 1).await;
        }
    }

    async fn stop_and_remove(&self, id: &str) {
        self.stop(id).await;
        self.ok(&["session", "rm", id]).await;
    }
}

fn write_script(path: &Path, body: &str) {
    fs::write(path, body).expect("write the hook script");
    fs::set_permissions(path, fs::Permissions::from_mode(SCRIPT_MODE)).expect("script mode");
}

fn id_of(created: &Value) -> String {
    created["id"].as_str().expect("session id").to_owned()
}

/// The project and checkout of each command a line names.
fn answer_commands(detail: &str) -> Vec<(String, String)> {
    detail
        .split("pohunek project hooks ")
        .skip(1)
        .map(|command| {
            let mut words = command.split(' ');
            let project = words.next().expect("project id").to_owned();
            assert_eq!(words.next(), Some("--checkout"), "{detail}");
            let checkout = words.next().expect("a checkout").to_owned();
            (project, checkout)
        })
        .collect()
}

/// The hook warnings of a `session new` answer, message then detail.
fn notices(created: &Value) -> Vec<(String, String)> {
    created["warnings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|warning| warning["kind"] == "hook")
        .map(|warning| {
            let text = |key: &str| warning[key].as_str().unwrap_or_default().to_owned();
            (text("message"), text("detail"))
        })
        .collect()
}

/// Rows 1 and 2: nothing of a fresh project's scripts runs; once allowed, the
/// script of every event runs with its own path as `$0`.
#[tokio::test]
async fn scripts_of_every_event_run_only_once_allowed() {
    let scene = Scene::start(Vec::new(), &EVENTS).await;
    scene.init_repo(&scene.all_scripts("v1"));

    let off = scene.created_on("feature/off").await;
    scene.wait_for_host("agent-state", 0, 2).await;
    scene.stop_and_remove(&id_of(&off)).await;
    for event in EVENTS {
        assert!(scene.host_count(event) > 0, "the host {event} hook ran");
    }
    assert_eq!(scene.log("repo.log"), Vec::<String>::new());

    let project = scene.project_add().await;
    let allowed = scene.allow(&project).await;
    let mut names: Vec<&str> = allowed["scripts"]
        .as_array()
        .expect("the scripts")
        .iter()
        .filter(|script| script["state"] == "allowed")
        .filter_map(|script| script["event"].as_str())
        .collect();
    names.sort_unstable();
    let mut events = EVENTS;
    events.sort_unstable();
    assert_eq!(names, events);
    let on = scene.created_on("feature/on").await;
    let worktree = scene.worktree_of(&id_of(&on)).await;
    scene.wait_for_repo("agent-state", "v1").await;
    scene.stop(&id_of(&on)).await;
    // The removal deletes the directory the repository script starts in.
    scene.wait_for_repo("session-stop", "v1").await;
    scene.ok(&["session", "rm", &id_of(&on)]).await;
    for event in EVENTS {
        scene.wait_for_repo(event, "v1").await;
    }
    let script = format!("{worktree}/.pohunek/hooks/post-create");
    assert!(
        scene
            .log("repo.log")
            .contains(&format!("repo:post-create:v1 {script}")),
        "{:?}",
        scene.log("repo.log")
    );
    scene.harness.stop().await;
}

/// Rows 3, 4 and 10: while a session runs, a new script is off, a changed one
/// is off until it is restored, and declining turns the next event off.
#[tokio::test]
async fn a_running_session_follows_the_permission_and_the_content() {
    let scene = Scene::start(Vec::new(), &["agent-state", "session-stop"]).await;
    let stop = (
        ".pohunek/hooks/session-stop".to_owned(),
        scene.script("session-stop", "v1"),
    );
    scene.init_repo(&[stop]);
    let project = scene.project_add().await;
    scene.allow(&project).await;
    let created = scene.created_on("feature/live").await;
    let worktree = PathBuf::from(scene.worktree_of(&id_of(&created)).await);
    let hook = worktree.join(".pohunek/hooks/agent-state");
    // The next host entry may belong to a firing that read the file before;
    // by the third, one whole firing has run with the file as it is now.
    let settle = || async {
        let seen = scene.host_count("agent-state");
        scene.wait_for_host("agent-state", seen, 3).await;
    };

    write_script(&hook, &scene.script("agent-state", "v1"));
    settle().await;
    assert_eq!(scene.ran("agent-state"), Vec::<String>::new(), "new script");

    let directory = path_str(&worktree).to_owned();
    scene.allow_from(&project, &directory).await;
    scene.wait_for_repo("agent-state", "v1").await;

    write_script(&hook, &scene.script("agent-state", "v2"));
    settle().await;
    assert!(!scene.ran("agent-state").contains(&"v2".to_owned()));

    write_script(&hook, &scene.script("agent-state", "v1"));
    let before = scene.ran("agent-state").len();
    wait_until("the restored script", || async {
        (scene.ran("agent-state").len() > before).then_some(())
    })
    .await;

    // Decline what the session's own checkout holds.
    let review = scene
        .ok(&["project", "hooks", &project, "--checkout", &directory])
        .await;
    let hooks: Vec<Value> = review["scripts"]
        .as_array()
        .expect("scripts")
        .iter()
        .map(|script| serde_json::json!({"event": script["event"], "sha256": script["sha256"]}))
        .collect();
    rpc(
        &scene,
        "project.answer_hooks",
        serde_json::json!({"reference": project, "hooks": hooks, "allow": false}),
    )
    .await
    .expect("record the answer");
    settle().await;
    let revoked = scene.ran("agent-state").len();
    settle().await;
    assert_eq!(scene.ran("agent-state").len(), revoked);
    scene.stop_and_remove(&id_of(&created)).await;
    assert_eq!(scene.ran("session-stop"), Vec::<String>::new());
    scene.harness.stop().await;
}

/// Rows 5, 8 and 9: a script left in the main checkout does not run in the
/// next session there, allowed bytes do not run under another event, and the
/// legacy setup script is a `post-create` script.
#[tokio::test]
async fn the_permission_names_an_event_and_its_content() {
    let scene = Scene::start(Vec::new(), &["post-create", "session-start"]).await;
    let setup = (
        ".pohunek/setup".to_owned(),
        scene.script("post-create", "legacy"),
    );
    scene.init_repo(&[setup]);
    let project = scene.project_add().await;

    let off = scene.created_on("feature/legacy-off").await;
    assert_eq!(scene.ran("post-create"), Vec::<String>::new());
    scene.stop_and_remove(&id_of(&off)).await;
    scene.allow(&project).await;
    let on = scene.created_on("feature/legacy-on").await;
    assert_eq!(scene.ran("post-create"), ["legacy"]);
    scene.stop_and_remove(&id_of(&on)).await;

    let hooks = scene.repo.join(".pohunek/hooks");
    fs::create_dir_all(&hooks).expect("create the hook directory");
    write_script(
        &hooks.join("session-start"),
        &scene.script("post-create", "legacy"),
    );
    let seen = scene.host_count("session-start");
    let in_place = scene.created_in(&scene.repo).await;
    scene.wait_for_host("session-start", seen, 1).await;
    scene.stop_and_remove(&id_of(&in_place)).await;
    assert_eq!(scene.ran("post-create"), ["legacy"], "another event");
    scene.harness.stop().await;
}

/// A start that is not asked leaves a branch's scripts off, and its line names
/// the checkout to answer for; answering there also covers the main checkout's
/// `pre-create`, which the next create then runs. A create from a linked
/// worktree takes `pre-create` from it, and the line names it too.
#[tokio::test]
async fn a_start_that_is_not_asked_names_the_command_for_a_branch() {
    let scene = Scene::start(Vec::new(), &["pre-create", "post-create"]).await;
    let scripts = |tag: &str| {
        ["pre-create", "post-create"]
            .map(|event| (format!(".pohunek/hooks/{event}"), scene.script(event, tag)))
    };
    scene.init_repo(&[]);
    scene.git(&["checkout", "-q", "-b", "other"]);
    scene.commit(&scripts("branch"), "branch hooks");
    scene.git(&["checkout", "-q", "main"]);
    scene.commit(&scripts("main"), "main hooks");

    let created = scene.created_on("other").await;
    assert_eq!(scene.ran("pre-create"), Vec::<String>::new());
    assert_eq!(scene.ran("post-create"), Vec::<String>::new());
    let worktree = scene.worktree_of(&id_of(&created)).await;
    let (message, detail) = notices(&created).remove(0);
    assert_eq!(
        message,
        "Repository scripts are off until you allow them: pre-create, post-create."
    );
    let commands = answer_commands(&detail);
    assert_eq!(commands.len(), 1, "{detail}");
    let (project, checkout) = commands[0].clone();
    assert_eq!(checkout, worktree, "{detail}");

    scene.allow_from(&project, &worktree).await;
    scene.stop_and_remove(&id_of(&created)).await;
    let next = scene.created_on("third").await;
    assert_eq!(scene.ran("pre-create"), ["main"]);
    scene.stop_and_remove(&id_of(&next)).await;

    let linked = scene.harness.env.root().join("linked");
    let linked = path_str(&linked).to_owned();
    scene.git(&["worktree", "add", "-q", "-b", "linked-source", &linked]);
    write_script(
        &Path::new(&linked).join(".pohunek/hooks/pre-create"),
        &scene.script("pre-create", "linked"),
    );

    let from_linked = scene.created_from(&linked, "fourth").await;
    assert_eq!(scene.ran("pre-create"), ["main"], "the linked one is off");
    let new_worktree = scene.worktree_of(&id_of(&from_linked)).await;
    let (_, detail) = notices(&from_linked).remove(0);
    let commands = answer_commands(&detail);
    let checkouts: Vec<&str> = commands.iter().map(|(_, dir)| dir.as_str()).collect();
    assert_eq!(
        checkouts,
        [new_worktree.as_str(), linked.as_str()],
        "{detail}"
    );
    for (project, checkout) in &commands {
        scene.allow_from(project, checkout).await;
    }
    scene.stop_and_remove(&id_of(&from_linked)).await;
    let allowed = scene.created_from(&linked, "fifth").await;
    assert_eq!(scene.ran("pre-create"), ["main", "linked"]);
    assert_eq!(notices(&allowed), Vec::new());
    scene.stop_and_remove(&id_of(&allowed)).await;
    scene.harness.stop().await;
}

/// Row 7: after a second version is allowed, the worktree of the first still
/// runs its own `pre-remove`.
#[tokio::test]
async fn an_earlier_allowed_version_stays_allowed() {
    let scene = Scene::start(Vec::new(), &["pre-remove"]).await;
    let remove = |tag: &str| {
        [(
            ".pohunek/hooks/pre-remove".to_owned(),
            scene.script("pre-remove", tag),
        )]
    };
    scene.init_repo(&remove("v1"));
    let project = scene.project_add().await;
    scene.allow(&project).await;
    let first = scene.created_on("feature/first").await;
    scene.commit(&remove("v2"), "second version");
    scene.allow(&project).await;
    assert_eq!(scene.allowed(), 2);

    scene.ok(&["session", "stop", &id_of(&first)]).await;
    scene.ok(&["session", "rm", &id_of(&first)]).await;
    assert_eq!(scene.ran("pre-remove"), ["v1"]);
    scene.harness.stop().await;
}

/// The line comes with every start until the scripts are answered, gives the
/// reason of a script that can never run, and never shows for a session that
/// skips the repository layer.
#[tokio::test]
async fn every_start_says_which_scripts_are_off_until_they_are_answered() {
    let scene = Scene::start(Vec::new(), &["post-create"]).await;
    let script = |tag: &str| {
        [(
            ".pohunek/hooks/post-create".to_owned(),
            scene.script("post-create", tag),
        )]
    };
    scene.init_repo(&script("v1"));

    let first = scene.created_on("feature/a").await;
    assert_eq!(notices(&first).len(), 1, "{first}");
    let second = scene.created_on("feature/b").await;
    assert_eq!(notices(&second).len(), 1, "{second}");
    scene.commit(&script("v2"), "changed");
    let third = scene.created_on("feature/c").await;
    assert_eq!(notices(&third).len(), 1, "{third}");
    scene.commit(
        &[(
            ".pohunek/hooks/post-create".to_owned(),
            "-e\ntrue\n".to_owned(),
        )],
        "cannot run",
    );
    let unusable = scene.created_on("feature/unusable").await;
    let (message, detail) = notices(&unusable).remove(0);
    assert!(
        message.starts_with("Repository scripts that cannot run: .pohunek/hooks/post-create")
            && message.contains("starts with '-' or '+'"),
        "{message}"
    );
    assert_eq!(detail, "", "no command answers it");
    scene.ok(&["session", "rm", &id_of(&unusable)]).await;
    scene.commit(&script("v2"), "runs again");

    let project = scene.project_add().await;
    scene.allow(&project).await;
    let (code, skipped) = scene.new_on("feature/d", &["--no-repo-hooks"]).await;
    assert_eq!(code, 0, "{skipped}");
    assert_eq!(notices(&skipped["ok"]), Vec::new());
    assert_eq!(scene.ran("post-create"), Vec::<String>::new());
    for created in [&first, &second, &third, &skipped["ok"]] {
        scene.ok(&["session", "rm", &id_of(created)]).await;
    }
    scene.harness.stop().await;
}

/// A required `post-create` that is not allowed fails a create that is not
/// asked, with and without a host script, before anything is made; after an
/// answer the retry succeeds.
#[tokio::test]
async fn a_required_script_that_is_not_allowed_fails_the_create() {
    for host_events in [&[][..], &["post-create"][..]] {
        let scene = Scene::start(vec![RequiredHook::PostCreate], host_events).await;
        scene.init_repo(&[(
            ".pohunek/hooks/post-create".to_owned(),
            scene.script("post-create", "v1"),
        )]);

        let (code, refused) = scene.new_on("feature/required", &[]).await;
        assert_ne!(code, 0, "{refused}");
        assert_eq!(
            refused["err"]["code"], "hook_required_not_allowed",
            "{refused}"
        );
        assert_eq!(refused["err"]["class"], "configuration", "{refused}");
        assert_eq!(scene.log("host.log"), Vec::<String>::new(), "host script");
        assert_eq!(scene.log("repo.log"), Vec::<String>::new());
        assert_eq!(scene.git(&["worktree", "list"]).lines().count(), 1);
        assert_eq!(scene.git(&["branch", "--list", "feature/required"]), "");
        assert_eq!(scene.git(&["for-each-ref", "refs/pohunek"]), "");

        let project = scene.project_add().await;
        let recover = refused["err"]["recover"].as_str().expect("a hint");
        let head = scene.git(&["rev-parse", "HEAD"]);
        assert!(
            recover.contains(&format!("pohunek project hooks {project} --commit {head}")),
            "{recover}"
        );
        scene.allow(&project).await;
        let retried = scene.created_on("feature/required").await;
        assert_eq!(scene.ran("post-create"), ["v1"]);
        scene.ok(&["session", "rm", &id_of(&retried)]).await;
        scene.harness.stop().await;
    }
}

/// Row 16: the scripts of a plain folder never run and no notice shows.
#[tokio::test]
async fn a_folder_outside_every_project_runs_no_script() {
    let scene = Scene::start(Vec::new(), &["session-start"]).await;
    let folder = scene.harness.env.root().join("plain-folder");
    fs::create_dir_all(folder.join(".pohunek/hooks")).expect("create the folder");
    write_script(
        &folder.join(".pohunek/hooks/session-start"),
        &scene.script("session-start", "plain"),
    );

    let created = scene.created_in(&folder).await;
    scene.wait_for_host("session-start", 0, 1).await;
    assert_eq!(notices(&created), Vec::new());
    scene.stop_and_remove(&id_of(&created)).await;
    assert_eq!(scene.ran("session-start"), Vec::<String>::new());
    scene.harness.stop().await;
}

/// Rows 18 and 19: `add`, `rename` and new sessions keep the permission;
/// removing the project drops it.
#[tokio::test]
async fn the_permission_lives_as_long_as_the_project_record() {
    let scene = Scene::start(Vec::new(), &["post-create"]).await;
    scene.init_repo(&[(
        ".pohunek/hooks/post-create".to_owned(),
        scene.script("post-create", "v1"),
    )]);
    let project = scene.project_add().await;
    scene.allow(&project).await;

    scene.project_add().await;
    scene.ok(&["project", "rename", &project, "renamed"]).await;
    let created = scene.created_on("feature/kept").await;
    assert_eq!(scene.ran("post-create"), ["v1"]);
    assert_eq!(scene.allowed(), 1);
    scene.stop_and_remove(&id_of(&created)).await;

    scene.ok(&["project", "rm", &project]).await;
    assert_eq!(scene.project_add().await, project);
    assert_eq!(scene.allowed(), 0);
    scene.harness.stop().await;
}

/// `project hooks` names why a script cannot run and records nothing for it,
/// only shows without a terminal, and writes script text with its control
/// characters escaped.
#[tokio::test]
async fn project_hooks_shows_scripts_safely_and_records_nothing_that_cannot_run() {
    let scene = Scene::start(Vec::new(), &[]).await;
    scene.init_repo(&[]);
    let project = scene.project_add().await;
    let hooks = scene.repo.join(".pohunek/hooks");
    fs::create_dir_all(&hooks).expect("create the hook directory");
    let hook = hooks.join("post-create");

    let oversized = "#".repeat(64 * 1024 + 1);
    for (body, reason) in [
        (oversized.as_str(), "is larger than"),
        ("true\0", "holds a NUL byte"),
        ("-e\ntrue\n", "starts with '-' or '+'"),
    ] {
        write_script(&hook, body);
        let review = scene.ok(&["project", "hooks", &project, "--yes"]).await;
        let script = &review["scripts"][0];
        assert_eq!(script["state"], "unusable", "{review}");
        let why = script["reason"].as_str().expect("a reason");
        assert!(why.contains(reason), "{why}");
    }
    assert_eq!(scene.allowed(), 0);

    write_script(&hook, "#!/bin/sh\necho '\u{1b}[2J'\n");
    let asked = scene.harness.run(&["project", "hooks", &project]).await;
    assert!(asked.status.success());
    let shown = String::from_utf8(asked.stdout).expect("UTF-8 output");
    assert!(shown.contains("2 lines, new"), "{shown}");
    assert!(shown.contains("\\u{1b}[2J"), "{shown}");
    assert!(!shown.contains('\u{1b}'), "{shown:?}");
    assert!(
        String::from_utf8_lossy(&asked.stderr).contains("Nothing was changed"),
        "{}",
        String::from_utf8_lossy(&asked.stderr)
    );
    assert_eq!(scene.allowed(), 0);
    scene.harness.stop().await;
}

/// Row 22: with nothing allowed, git's own hooks and filter drivers that the
/// repository configures run as before.
#[tokio::test]
async fn git_hooks_and_filters_do_not_depend_on_the_permission() {
    let scene = Scene::start(Vec::new(), &[]).await;
    let attributes = (
        ".gitattributes".to_owned(),
        "*.md filter=probe\n".to_owned(),
    );
    let hook = (
        ".husky/post-checkout".to_owned(),
        scene.script("post-checkout", "husky"),
    );
    scene.init_repo(&[attributes, hook]);
    scene.git(&["config", "core.hooksPath", ".husky"]);
    let smudge = format!(
        "echo smudge >> '{}'; cat",
        scene.logs.join("smudge.log").display()
    );
    scene.git(&["config", "filter.probe.smudge", &smudge]);

    let created = scene.created_on("feature/git").await;
    assert!(!scene.ran("post-checkout").is_empty(), "the git hook ran");
    assert!(!scene.log("smudge.log").is_empty(), "the filter ran");
    scene.ok(&["session", "rm", &id_of(&created)]).await;
    scene.harness.stop().await;
}

/// A daemon over a schema-24 store adopts the running session, whose
/// repository scripts keep running without a question, as does a new session.
#[tokio::test]
async fn scripts_in_use_keep_running_after_the_upgrade() {
    let scene = Scene::start(Vec::new(), &["agent-state", "session-stop"]).await;
    scene.init_repo(&[(
        ".pohunek/hooks/agent-state".to_owned(),
        scene.script("agent-state", "v1"),
    )]);
    let created = scene.created_on("feature/upgrade").await;
    let id = id_of(&created);

    let scene = scene.upgraded().await;

    let seen = scene.host_count("agent-state");
    scene.wait_for_host("agent-state", seen, 2).await;
    let project = scene.ok(&["session", "inspect", &id]).await["project_id"]
        .as_str()
        .expect("project id")
        .to_owned();
    let inspected = scene.ok(&["session", "inspect", &id]).await;
    assert_eq!(inspected["project_id"], project.as_str(), "{inspected}");
    assert_eq!(scene.allowed(), 1);
    scene.wait_for_repo("agent-state", "v1").await;
    let next = scene.created_on("feature/after").await;
    assert_eq!(notices(&next), Vec::new());
    scene.stop_and_remove(&id_of(&next)).await;
    scene.stop_and_remove(&id).await;
    scene.harness.stop().await;
}

/// The raw answer of one control request.
async fn rpc(scene: &Scene, method: &str, params: Value) -> Result<Value, protocol::ProtocolError> {
    // A raw request has the short deadline of an ordinary one; a start runs git
    // and hooks, and clients give it far longer.
    let options = pohunek_client::ClientOptions::default().with_request_timeout(RPC_DEADLINE);
    let mut client =
        pohunek_client::Client::connect_local_with_options(scene.harness.socket(), options)
            .await
            .expect("connect to the daemon");
    let request = protocol::Request::new("hook-question", method, params).expect("a request");
    match client.request(&request).await {
        Ok(value) => Ok(value),
        Err(pohunek_client::ClientError::Protocol(error)) => Err(error),
        Err(error) => panic!("{method}: {error}"),
    }
}

/// A start that asks is refused before any hook, branch, checkout, ref or
/// session exists, with the scripts it asks about; after the answer the same
/// request, request key included, creates one session that runs them.
#[tokio::test]
async fn a_start_that_asks_leaves_nothing_behind_and_its_retry_creates_one_session() {
    let scene = Scene::start(Vec::new(), &["pre-create", "post-create"]).await;
    let scripts = ["pre-create", "post-create"]
        .map(|event| (format!(".pohunek/hooks/{event}"), scene.script(event, "v1")));
    scene.init_repo(&scripts);
    let request = serde_json::json!({
        "agent": "toggler",
        "repo": scene.repo,
        "branch": "feature/asked",
        "cols": 80,
        "rows": 24,
        "client_request_id": "asked-once",
        "ask_repo_hooks": true,
    });

    let refused = rpc(&scene, "session.new", request.clone())
        .await
        .expect_err("a question");
    assert_eq!(refused.code, "hook_answer_needed", "{refused:?}");
    let review = refused
        .details
        .and_then(|details| details.hook_review)
        .expect("the scripts");
    let asked: Vec<&str> = review
        .scripts
        .iter()
        .map(|script| script.event.as_str())
        .collect();
    assert_eq!(asked, ["pre-create", "post-create"]);
    assert_eq!(scene.log("host.log"), Vec::<String>::new());
    assert_eq!(scene.log("repo.log"), Vec::<String>::new());
    assert_eq!(scene.git(&["worktree", "list"]).lines().count(), 1);
    assert_eq!(scene.git(&["branch", "--list", "feature/asked"]), "");
    assert_eq!(scene.git(&["for-each-ref", "refs/pohunek"]), "");
    let sessions = scene.ok(&["session", "list"]).await;
    assert_eq!(sessions.as_array().map(Vec::len), Some(0), "{sessions}");

    let hooks: Vec<Value> = review
        .scripts
        .iter()
        .map(|script| serde_json::json!({"event": script.event, "sha256": script.sha256}))
        .collect();
    let answer = serde_json::json!({
        "reference": review.project_id,
        "hooks": hooks,
        "allow": true,
    });
    rpc(&scene, "project.answer_hooks", answer)
        .await
        .expect("record the answer");
    let created = rpc(&scene, "session.new", request.clone())
        .await
        .expect("the retry");
    assert_eq!(scene.ran("pre-create"), ["v1"]);
    assert_eq!(scene.ran("post-create"), ["v1"]);
    let replayed = rpc(&scene, "session.new", request)
        .await
        .expect("a replay of the key");
    assert_eq!(replayed["id"], created["id"]);
    let sessions = scene.ok(&["session", "list"]).await;
    assert_eq!(sessions.as_array().map(Vec::len), Some(1), "{sessions}");
    scene.harness.stop().await;
}

/// The daemon's metadata store below `root`.
fn find_store(root: &Path) -> PathBuf {
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory).into_iter().flatten().flatten() {
            let path = entry.path();
            if path
                .file_name()
                .is_some_and(|name| name == "metadata.jsonl")
            {
                return path;
            }
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                pending.push(path);
            }
        }
    }
    panic!("no metadata store below {}", root.display());
}
