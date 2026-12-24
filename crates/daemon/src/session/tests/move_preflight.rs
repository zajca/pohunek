//! `handover.check` against a host that can take the session: a registered
//! clone, a runtime package with a `[transfer]` table and an agent program that
//! answers its login check.

// Rust guideline compliant 2026-06-26

use super::*;
use crate::agent::host::{
    BuiltinSource, DefinitionError, RuntimeRegistry, RuntimeSource, SourceTrust,
};
use crate::detect::generic_shell_manifest;
use pohunek_service_config::RequiredHook;
use protocol::{
    HandoverCheckParams, HandoverCheckResult, HandoverHookScript, MoveRequestedBy, PackageDigest,
    RepoHookKind, RepoHookScript,
};

#[derive(Debug)]
struct Source(RuntimeDefinition);

impl RuntimeSource for Source {
    fn trust(&self) -> SourceTrust {
        SourceTrust::Official
    }

    fn load(&self) -> Result<Vec<RuntimeDefinition>, DefinitionError> {
        Ok(vec![self.0.clone()])
    }
}

/// The built-in shell and a runtime a session can move to, run by `program`.
fn movable_host(program: &std::path::Path, trust: &str) -> RuntimeHost {
    let document = format!(
        r#"schema = 1
id = "pohunek.runtime.codex"
version = "1.0.0"
runtime_api = 1
requires = ["transfer-v1"]

[runtime]
id = "codex"
name = "Movable fixture"
program = {program:?}
args = []
detect_manifest = "codex"
prompt_arg = true

[input]
bracketed_paste = true
submit_delay_ms = 0
text_policy = "unrestricted"

[resume]
supported = true
reference_kind = "id"
args = ["resume", "{{reference}}"]

[fork]
supported = true
args = ["fork", "{{reference}}"]

[native_reference]
strategy = "hook"

[integration]
handler = "codex-hook-v1"
hook_schema = "identity-subagent-v1"

[config_home]
env = "CODEX_HOME"
default = ".codex"

[transfer]
handler = "jsonl-file-v1"
dir = "sessions"
file_name = "{{reference}}.jsonl"
folder = "claude-cwd-v1"
id_path = ["id"]
resume_cwd_args = ["--cd", "{{cwd}}"]
login_check = ["auth", "status"]
login_check_conclusive = true

{trust}"#,
        program = program.display().to_string(),
    );
    let definition = RuntimeDefinition::from_toml(
        &document,
        |package| DefinitionOrigin::Package {
            package,
            digest: PackageDigest::parse(crate::agent::host::fixture::PACKAGE_DIGEST)
                .expect("fixture digest"),
        },
        |_name| Ok(Arc::new(generic_shell_manifest().clone())),
    )
    .expect("fixture descriptor");
    let builtin = BuiltinSource::new("/bin/sh");
    let source = Source(definition);
    RuntimeHost::new(RuntimeRegistry::from_sources(&[&builtin, &source]).expect("runtime host"))
}

/// Trust recorded as JSON, beside the config home unless that is relocated.
pub(super) const JSON_TRUST: &str = r#"[transfer.trust]
file = "trust.json"
default_file = ".agent-trust.json"
path = ["projects", "{folder}", "trusted"]
trusted = true
"#;

/// Trust recorded as TOML in the config home.
const TOML_TRUST: &str = r#"[transfer.trust]
file = "config.toml"
path = ["projects", "{folder}", "trust_level"]
trusted = "trusted"
"#;

/// A daemon whose files are below `root`.
fn registry_over(
    root: &std::path::Path,
    host: RuntimeHost,
    agents: PathBuf,
    workers: &mut Option<Workers>,
    configure: impl FnOnce(&mut SessionRegistryConfig),
) -> SessionRegistry {
    let mut config = SessionRegistryConfig {
        shell_command: hermetic_shell(),
        store_path: Some(root.join("metadata.jsonl")),
        worktree_root: Some(root.join("worktrees")),
        agents_dir: Some(agents),
        move_staging_root: Some(root.join("moves")),
        ..SessionRegistryConfig::default()
    };
    // One set of worker directories and one launcher, which holds the workers,
    // for every daemon over these files.
    let (runtime_root, state_root, launcher) = workers
        .get_or_insert_with(|| {
            let (runtime_root, state_root) = test_worker_roots(&config);
            let launcher = Arc::new(crate::runtime::InProcessWorkerLauncher::new(
                runtime_root.clone(),
                state_root.clone(),
            ));
            (runtime_root, state_root, launcher)
        })
        .clone();
    config.supervision = Some(crate::session::test_supervision(&runtime_root, &state_root));
    config.worker_runtime_root = Some(runtime_root);
    config.worker_state_root = Some(state_root);
    config.session_move = true;
    // A scenario of a requested move waits this long for the turn to end.
    config.move_limits.turn_settle = std::time::Duration::from_millis(200);
    configure(&mut config);
    SessionRegistry::new_with_runtimes_and_launcher(
        config,
        host,
        launcher,
        Arc::new(ReadableHost::new()),
    )
}

/// The worker directories of a test host and the launcher that holds its
/// workers.
type Workers = (PathBuf, PathBuf, Arc<dyn crate::runtime::WorkerLauncher>);

/// A target host.
pub(super) struct Target {
    pub(super) registry: SessionRegistry,
    pub(super) root: PathBuf,
    pub(super) repo: PathBuf,
    workers: Option<Workers>,
    /// The login check passes while this file exists.
    login: PathBuf,
}

impl Target {
    pub(super) fn new(tag: &str) -> Self {
        Self::configured(tag, JSON_TRUST, |_| {})
    }

    /// A target with a host `post-create` hook that records each run in
    /// `prepared` and fails while `fail` exists.
    pub(super) fn with_host_post_create(tag: &str, required: bool) -> Self {
        let target = Self::configured(tag, JSON_TRUST, |config| {
            config.config_dir = config
                .store_path
                .as_deref()
                .and_then(std::path::Path::parent)
                .map(|root| root.join("config"));
            if required {
                config.hook_required = vec![RequiredHook::PostCreate];
            }
        });
        let hooks = target.root.join("config/hooks");
        fs::create_dir_all(&hooks).expect("hooks dir");
        write_executable(
            &hooks.join("post-create"),
            &format!(
                "#!/bin/sh\npwd >>'{prepared}'\n[ ! -e '{fail}' ]\n",
                prepared = target.root.join("prepared").display(),
                fail = target.root.join("fail").display()
            ),
        );
        target
    }

    /// A target whose resumed agent shows nothing until [`Self::screen`] says
    /// what, waiting for a first screen no longer than `wait`.
    pub(super) fn holding_its_screen(tag: &str, wait: std::time::Duration) -> Self {
        let target = Self::configured(tag, JSON_TRUST, |config| {
            config.move_limits.first_screen_wait = wait;
        });
        nix::unistd::mkfifo(&target.root.join("screen"), nix::sys::stat::Mode::S_IRWXU)
            .expect("screen pipe");
        target
    }

    /// Has the held agent ask a question (`ask`), show its prompt (`ready`),
    /// end (`exit`) or, for any other word, keep waiting. Returns once the
    /// agent has taken it.
    pub(super) async fn screen(&self, next: &'static str) {
        let pipe = self.root.join("screen");
        tokio::task::spawn_blocking(move || fs::write(pipe, format!("{next}\n")))
            .await
            .expect("join")
            .expect("tell the agent");
    }

    /// Admits the host `host_id`, which the overlay lists as `peer-a`, as a
    /// source of this one.
    pub(super) fn admit(&self, host_id: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        let list = self.root.join("move.toml");
        fs::write(
            &list,
            format!("[[receive]]\nhost_id = \"{host_id}\"\npeer = \"netbird:peer-a\"\n"),
        )
        .expect("write move.toml");
        fs::set_permissions(&list, fs::Permissions::from_mode(0o600)).expect("private move.toml");
    }

    /// A target whose `hooks.required` lists `post-create`.
    pub(super) fn requiring_post_create(tag: &str) -> Self {
        Self::configured(tag, JSON_TRUST, |config| {
            config.hook_required = vec![RequiredHook::PostCreate];
        })
    }

    pub(super) fn configured(
        tag: &str,
        trust: &str,
        configure: impl FnOnce(&mut SessionRegistryConfig),
    ) -> Self {
        let root = temp_dir(tag);
        let login = root.join("logged-in");
        fs::write(&login, "").expect("login marker");
        let program = root.join("agent");
        // A resumed agent says `ready`, which the detection manifest of this
        // host reads as an idle prompt, and keeps what is typed into it.
        // Launched afresh it ends at once, unless `stays` exists.
        // While the `hang` pipe exists, the check reports in on it and then
        // never ends; the pipe stays open as long as any of its processes live.
        write_executable(
            &program,
            &format!(
                "#!/bin/sh\n\
                 case \" $* \" in *' resume '*) echo \"$*\" >>'{resumed}'; \
                 if [ -p '{screen}' ]; then exec 3<>'{screen}'; while read -r next <&3; do case $next in \
                 ask) printf 'action required\\r\\n';; ready) break;; exit) exit 1;; esac; done; \
                 printf '\\033[2J\\033[3J\\033[H'; fi; \
                 printf 'ready\\r\\n'; exec cat >>'{typed}';; esac\n\
                 if [ \"$1 $2\" != \"auth status\" ]; then [ -e '{stays}' ] && exec cat >/dev/null; exit 1; fi\n\
                 if [ -p '{hang}' ]; then exec 3>'{hang}'; printf x >&3; sleep 600 & wait; fi\n\
                 [ -e '{login}' ]\n",
                hang = root.join("hang").display(),
                login = login.display(),
                stays = root.join("stays").display(),
                resumed = root.join("resumed").display(),
                typed = root.join("typed").display(),
                screen = root.join("screen").display()
            ),
        );
        let host = movable_host(&program, trust);

        let agents = root.join("agents");
        fs::create_dir_all(&agents).expect("agents dir");
        fs::write(
            agents.join("needs-secret.toml"),
            format!(
                "base = \"codex\"\npackage = \"pohunek.runtime.codex\"\ndigest = \"{}\"\n\
                 secret_env = [\"EXAMPLE_TOKEN\"]\n",
                crate::agent::host::fixture::PACKAGE_DIGEST,
            ),
        )
        .expect("profile");
        fs::write(
            agents.join("relocated.toml"),
            format!(
                "base = \"codex\"\npackage = \"pohunek.runtime.codex\"\ndigest = \"{}\"\n\
                 [env]\nCODEX_HOME = \"{}\"\n",
                crate::agent::host::fixture::PACKAGE_DIGEST,
                root.join("relocated-home").display(),
            ),
        )
        .expect("profile");

        let mut workers = None;
        let registry = registry_over(&root, host, agents, &mut workers, configure);

        let repo = root.join("clone");
        fs::create_dir(&repo).expect("repo dir");
        git_in(&repo, &["init", "--quiet", "--initial-branch=main"]);
        git_in(
            &repo,
            &["remote", "add", "origin", "git@github.com:acme/app.git"],
        );
        git_in(&repo, &["commit", "--quiet", "--allow-empty", "-m", "seed"]);
        let search_path = registry.search_path_snapshot();
        registry
            .projects()
            .expect("projects")
            .add(&repo, None, None, &search_path)
            .expect("register the clone");

        Self {
            registry,
            root,
            repo,
            workers,
            login,
        }
    }

    /// Replaces the daemon with a new one over the same files, which settles
    /// what the old one left, as a restart does.
    pub(super) async fn restart(&mut self) {
        let report = self.registry.shutdown().await;
        assert!(report.is_quiescent(), "{report:?}");
        for (_, entry) in self.registry.inner.sessions.write().await.drain() {
            entry.cancel_runtime_watchers();
        }
        let host = movable_host(&self.root.join("agent"), JSON_TRUST);
        self.registry = registry_over(
            &self.root,
            host,
            self.root.join("agents"),
            &mut self.workers,
            |_| {},
        );
        self.registry.reconcile_workers().await.expect("reconcile");
    }

    /// The home directory agents of this host launch with: private to the test.
    fn user_home(&self) -> PathBuf {
        let search_path = self.registry.search_path_snapshot();
        let base = self
            .registry
            .launch_base_environment(&search_path)
            .expect("launch environment");
        PathBuf::from(base.get("HOME").expect("HOME"))
    }

    /// The clone as the trust record names it.
    /// Records that the agent trusts the main checkout, in both places its
    /// profiles read.
    pub(super) fn trust_main_checkout(&self) {
        let record = json_trust(&self.main_checkout());
        fs::write(self.user_home().join(".agent-trust.json"), &record).expect("trust");
        let relocated = self.root.join("relocated-home");
        fs::create_dir_all(&relocated).expect("relocated home");
        fs::write(relocated.join("trust.json"), record).expect("trust");
    }

    fn main_checkout(&self) -> String {
        fs::canonicalize(&self.repo)
            .expect("canonical clone")
            .display()
            .to_string()
    }

    fn params(&self) -> HandoverCheckParams {
        HandoverCheckParams {
            filters: Vec::new(),
            move_id: "m-incoming".to_owned(),
            session_id: SessionId("s-incoming".to_owned()),
            source_host_id: "h-b".to_owned(),
            requested_by: MoveRequestedBy::Owner,
            epoch_to: 1,
            repository: "github.com/acme/app".to_owned(),
            branch: "topic".to_owned(),
            head: "0".repeat(40),
            agent: "codex".to_owned(),
            agent_options: BTreeMap::new(),
            launch_args_digest: None,
            unattended: false,
            binding: self
                .registry
                .inner
                .profiles
                .resolve_agent("codex")
                .expect("agent")
                .definition
                .binding()
                .clone(),
            program_version: None,
            size_bytes: 1,
            skip_repo_hooks: false,
            hook_scripts: Vec::new(),
        }
    }

    async fn check(&self, params: HandoverCheckParams) -> HandoverCheckResult {
        self.registry
            .preflight_incoming(&params, "h-a".to_owned(), &self.root.join("moves"))
            .await
            .expect("check")
    }
}

fn blockers(result: &HandoverCheckResult) -> Vec<&str> {
    result
        .blockers
        .iter()
        .map(|finding| finding.code.as_str())
        .collect()
}

fn warnings(result: &HandoverCheckResult) -> Vec<&str> {
    result
        .warnings
        .iter()
        .map(|finding| finding.code.as_str())
        .collect()
}

#[tokio::test]
async fn a_host_that_can_take_the_session_has_no_blocker() {
    let target = Target::new("preflight-ready");

    let ready = target.check(target.params()).await;

    assert_eq!(blockers(&ready), Vec::<&str>::new(), "{ready:?}");
    assert_eq!(ready.branch.as_deref(), Some("topic"));
    assert_eq!(ready.haves.len(), 1);
    assert!(
        warnings(&ready).contains(&"folder_trust_missing"),
        "{ready:?}"
    );
    assert!(
        !warnings(&ready).contains(&"login_unconfirmed"),
        "{ready:?}"
    );
}

#[tokio::test]
async fn what_the_agent_needs_is_missing_or_different() {
    let target = Target::new("preflight-agent");

    fs::remove_file(&target.login).expect("log out");
    let logged_out = target.check(target.params()).await;
    assert_eq!(blockers(&logged_out), ["login_missing"], "{logged_out:?}");
    fs::write(&target.login, "").expect("log in");

    let unknown_option = target
        .check(HandoverCheckParams {
            agent_options: BTreeMap::from([("model".to_owned(), "large".to_owned())]),
            ..target.params()
        })
        .await;
    assert!(
        blockers(&unknown_option).contains(&"agent_unavailable"),
        "{unknown_option:?}"
    );

    let secret = target
        .check(HandoverCheckParams {
            agent: "needs-secret".to_owned(),
            launch_args_digest: Some("sha256:other".to_owned()),
            ..target.params()
        })
        .await;
    assert!(
        blockers(&secret).contains(&"profile_uses_secret_env"),
        "{secret:?}"
    );
    assert!(
        warnings(&secret).contains(&"launch_arguments_differ"),
        "{secret:?}"
    );
}

#[tokio::test]
async fn the_branch_and_the_path_the_session_would_get_are_checked() {
    let target = Target::new("preflight-branch");
    git_in(&target.repo, &["branch", "topic"]);
    git_in(&target.repo, &["checkout", "--quiet", "topic"]);

    let renamed = target.check(target.params()).await;
    assert!(
        warnings(&renamed).contains(&"branch_renamed"),
        "{renamed:?}"
    );
    assert_eq!(renamed.branch.as_deref(), Some("topic-moved-incoming"));

    let long = target
        .check(HandoverCheckParams {
            branch: "b".repeat(200),
            ..target.params()
        })
        .await;
    assert!(blockers(&long).contains(&"cwd_too_long"), "{long:?}");
}

/// The trust findings of a move nobody can answer for.
async fn trust_blockers(target: &Target, agent: &str) -> Vec<String> {
    let answer = target
        .check(HandoverCheckParams {
            unattended: true,
            agent: agent.to_owned(),
            ..target.params()
        })
        .await;
    for blocker in &answer.blockers {
        if blocker.code.starts_with("folder_trust") {
            assert!(
                blocker.detail.contains("run the move in a terminal"),
                "{blocker:?}"
            );
        }
    }
    blockers(&answer)
        .into_iter()
        .filter(|code| code.starts_with("folder_trust"))
        .map(str::to_owned)
        .collect()
}

fn json_trust(folder: &str) -> String {
    serde_json::json!({ "projects": { folder: { "trusted": true } } }).to_string()
}

#[tokio::test]
async fn folder_trust_is_read_for_the_main_checkout_only() {
    let target = Target::new("preflight-trust");
    let record = target.user_home().join(".agent-trust.json");
    assert_eq!(
        trust_blockers(&target, "codex").await,
        ["folder_trust_missing"]
    );

    let parent = target.root.display().to_string();
    fs::write(&record, json_trust(&parent)).expect("trust the parent");
    assert_eq!(
        trust_blockers(&target, "codex").await,
        ["folder_trust_missing"]
    );

    fs::write(&record, json_trust(&target.main_checkout())).expect("trust the checkout");
    assert_eq!(trust_blockers(&target, "codex").await, Vec::<String>::new());

    // A relocated config home has its own record.
    assert_eq!(
        trust_blockers(&target, "relocated").await,
        ["folder_trust_missing"]
    );
    let relocated = target.root.join("relocated-home");
    fs::create_dir_all(&relocated).expect("relocated home");
    fs::write(
        relocated.join("trust.json"),
        json_trust(&target.main_checkout()),
    )
    .expect("trust in the relocated home");
    assert_eq!(
        trust_blockers(&target, "relocated").await,
        Vec::<String>::new()
    );
}

#[tokio::test]
async fn an_unreadable_trust_record_is_unknown_and_stays_on_this_host() {
    let target = Target::new("preflight-trust-broken");
    let record = target.user_home().join(".agent-trust.json");
    let checkout = target.main_checkout();
    for broken in [
        "{\"token\": \"MARKER-SECRET\", \"projects\": ".to_owned(),
        serde_json::json!({ "projects": "MARKER-SECRET" }).to_string(),
        serde_json::json!({ "projects": { checkout.clone(): { "trusted": "MARKER-SECRET" } } })
            .to_string(),
        format!("{} MARKER-SECRET", json_trust(&checkout)),
    ] {
        fs::write(&record, &broken).expect("broken record");
        let answer = target.check(target.params()).await;
        assert!(
            warnings(&answer).contains(&"folder_trust_unknown"),
            "{broken}: {answer:?}"
        );
        assert!(
            !format!("{answer:?}").contains("MARKER-SECRET"),
            "{answer:?}"
        );
    }
    fs::remove_file(&record).expect("remove the record");
    fs::create_dir(&record).expect("a directory in its place");
    assert_eq!(
        trust_blockers(&target, "codex").await,
        ["folder_trust_unknown"]
    );
}

#[tokio::test]
async fn folder_trust_recorded_in_toml_is_read() {
    let target = Target::configured("preflight-trust-toml", TOML_TRUST, |_| {});
    let home = target.user_home().join(".codex");
    fs::create_dir_all(&home).expect("config home");
    let record = |level: &str| {
        fs::write(
            home.join("config.toml"),
            format!(
                "model = \"m\"\n[projects.'{}']\ntrust_level = \"{level}\"\n",
                target.main_checkout()
            ),
        )
        .expect("config");
    };

    record("untrusted");
    assert_eq!(
        trust_blockers(&target, "codex").await,
        ["folder_trust_missing"]
    );
    record("trusted");
    assert_eq!(trust_blockers(&target, "codex").await, Vec::<String>::new());
}

#[tokio::test]
async fn a_hanging_login_check_is_killed_with_every_process_it_started() {
    let target = Target::configured("preflight-login-hang", JSON_TRUST, |config| {
        config.move_login_check_timeout = Duration::from_secs(2);
    });
    let pipe = target.root.join("hang");
    nix::unistd::mkfifo(&pipe, nix::sys::stat::Mode::from_bits_truncate(0o600)).expect("pipe");
    // Opened without blocking before the check, so the check never waits for a
    // reader.
    let reader = rustix::fs::open(
        &pipe,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NONBLOCK,
        rustix::fs::Mode::empty(),
    )
    .expect("open the pipe");

    let answer = target.check(target.params()).await;

    assert_eq!(blockers(&answer), ["login_missing"], "{answer:?}");
    rustix::fs::fcntl_setfl(&reader, rustix::fs::OFlags::empty()).expect("block on reads");
    // The end of the pipe arrives only when the check and its child are gone.
    let said = tokio::task::spawn_blocking(move || {
        let mut said = String::new();
        std::io::Read::read_to_string(&mut fs::File::from(reader), &mut said).map(|_| said)
    })
    .await
    .expect("reader")
    .expect("read the pipe");
    assert_eq!(said, "x");
}

#[tokio::test]
async fn a_move_the_staging_area_or_the_disk_cannot_take_is_blocked() {
    let staging = Target::configured("preflight-staging", JSON_TRUST, |config| {
        config.move_limits.max_staging_bytes = 1_000;
    });
    let moves = staging.root.join("moves/m-other");
    fs::create_dir_all(&moves).expect("staged move");
    fs::File::create(moves.join("part"))
        .and_then(|part| part.set_len(999))
        .expect("staged part");
    let full = staging
        .check(HandoverCheckParams {
            size_bytes: 2,
            skip_repo_hooks: false,
            hook_scripts: Vec::new(),
            ..staging.params()
        })
        .await;
    assert_eq!(blockers(&full), ["staging_full"], "{full:?}");

    let disk = Target::configured("preflight-disk", JSON_TRUST, |config| {
        config.move_limits.max_move_bytes = u64::MAX;
        config.move_limits.max_staging_bytes = u64::MAX;
    });
    let huge = disk
        .check(HandoverCheckParams {
            size_bytes: u64::MAX / 2,
            skip_repo_hooks: false,
            hook_scripts: Vec::new(),
            ..disk.params()
        })
        .await;
    assert_eq!(blockers(&huge), ["disk_full"], "{huge:?}");
}

#[tokio::test]
async fn hook_scripts_of_the_moved_worktree_follow_this_hosts_permission() {
    let target = Target::requiring_post_create("preflight-hooks");
    let moved = |sha256: &str| HandoverCheckParams {
        filters: Vec::new(),
        hook_scripts: vec![HandoverHookScript {
            event: RepoHookKind::PostCreate,
            sha256: Some(sha256.to_owned()),
        }],
        ..target.params()
    };
    let script = "a".repeat(64);

    let refused = target.check(moved(&script)).await;
    assert_eq!(
        blockers(&refused),
        ["hook_required_not_allowed"],
        "{refused:?}"
    );
    assert!(
        warnings(&refused).contains(&"repo_hooks_off"),
        "{refused:?}"
    );

    let projects = target.registry.projects().expect("projects");
    let project = projects.list(&[]).expect("list").remove(0);
    let advice = &refused.blockers[0].detail;
    assert!(
        advice.contains(&format!("`pohunek project hooks {}`", project.id)),
        "{advice}"
    );
    projects
        .answer_hooks(
            &project.id,
            vec![RepoHookScript {
                event: RepoHookKind::PostCreate,
                sha256: script.clone(),
            }],
            true,
            false,
        )
        .expect("allow the script");
    let allowed = target.check(moved(&script)).await;
    assert_eq!(blockers(&allowed), Vec::<&str>::new(), "{allowed:?}");
    assert!(
        !warnings(&allowed).contains(&"repo_hooks_off"),
        "{allowed:?}"
    );

    // Another content of the same script is not what the owner allowed.
    let changed = target.check(moved(&"b".repeat(64))).await;
    assert_eq!(
        blockers(&changed),
        ["hook_required_not_allowed"],
        "{changed:?}"
    );

    // A script the repository of this host holds is judged here.
    let hooks = target.repo.join(".pohunek/hooks");
    fs::create_dir_all(&hooks).expect("hooks dir");
    write_executable(&hooks.join("pre-create"), "#!/bin/sh\n");
    let own = target.check(moved(&script)).await;
    assert_eq!(blockers(&own), Vec::<&str>::new(), "{own:?}");
    assert!(
        own.warnings
            .iter()
            .any(|warning| warning.code == "repo_hooks_off"
                && warning.detail.ends_with("pre-create")),
        "{own:?}"
    );

    let skipped = target
        .check(HandoverCheckParams {
            skip_repo_hooks: true,
            ..target.params()
        })
        .await;
    assert_eq!(blockers(&skipped), ["hook_required_skipped"], "{skipped:?}");
}

/// A moved session starts on the host, which a project that requires a sandbox
/// does not allow.
#[tokio::test]
async fn a_project_that_requires_a_sandbox_takes_no_moved_session() {
    let target = Target::new("preflight-sandbox");
    require_sandbox(&target.repo);

    let checked = target.check(target.params()).await;

    assert_eq!(blockers(&checked), ["sandbox_required"], "{checked:?}");
}

/// Commits the policy file that makes the repository require a sandbox.
pub(super) fn require_sandbox(repo: &std::path::Path) {
    fs::create_dir_all(repo.join(".pohunek")).expect("policy dir");
    fs::write(repo.join(".pohunek/sandbox.toml"), "required = true\n").expect("policy");
    git_in(repo, &["add", ".pohunek/sandbox.toml"]);
    git_in(
        repo,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--quiet",
            "-m",
            "require a sandbox",
        ],
    );
}
