//! `handover.check` against a host that can take the session: a registered
//! clone, a runtime package with a `[transfer]` table and an agent program that
//! answers its login check.

// Rust guideline compliant 2026-06-26

use super::*;
use crate::agent::host::{
    BuiltinSource, DefinitionError, RuntimeRegistry, RuntimeSource, SourceTrust,
};
use crate::detect::generic_shell_manifest;
use protocol::{HandoverCheckParams, HandoverCheckResult, MoveRequestedBy, PackageDigest};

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
fn movable_host(program: &std::path::Path) -> RuntimeHost {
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
login_check = ["auth", "status"]
login_check_conclusive = true
"#,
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

/// A target host.
struct Target {
    registry: SessionRegistry,
    root: PathBuf,
    repo: PathBuf,
    /// The login check passes while this file exists.
    login: PathBuf,
}

impl Target {
    fn new(tag: &str) -> Self {
        let root = temp_dir(tag);
        let login = root.join("logged-in");
        fs::write(&login, "").expect("login marker");
        let program = root.join("agent");
        write_executable(
            &program,
            &format!(
                "#!/bin/sh\n[ \"$1 $2\" = \"auth status\" ] && [ -e '{}' ]\n",
                login.display()
            ),
        );
        let host = movable_host(&program);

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

        let mut config = SessionRegistryConfig {
            shell_command: hermetic_shell(),
            store_path: Some(root.join("metadata.jsonl")),
            worktree_root: Some(root.join("worktrees")),
            agents_dir: Some(agents),
            ..SessionRegistryConfig::default()
        };
        let (runtime_root, state_root) = test_worker_roots(&config);
        config.supervision = Some(crate::session::test_supervision(&runtime_root, &state_root));
        config.worker_runtime_root = Some(runtime_root.clone());
        config.worker_state_root = Some(state_root.clone());
        let launcher: Arc<dyn crate::runtime::WorkerLauncher> = Arc::new(
            crate::runtime::InProcessWorkerLauncher::new(runtime_root, state_root),
        );
        let registry = SessionRegistry::new_with_runtimes_and_launcher(
            config,
            host,
            launcher,
            Arc::new(ReadableHost::new()),
        );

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
            login,
        }
    }

    fn params(&self) -> HandoverCheckParams {
        HandoverCheckParams {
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
        warnings(&ready).contains(&"folder_trust_unknown"),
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
