//! Claude recovery through the public control socket and a real worker.

// Rust guideline compliant 2026-10-12

use super::*;

#[path = "loss_groups.rs"]
mod loss_groups;
#[path = "recovery_note.rs"]
mod recovery_note;

const LAUNCH: &str = "fixture-claude-launch";
const CLEAR: &str = "fixture-claude-clear";
const SELECTED: &str = "fixture-claude-selected";
const SOURCE_SPAWNER_SESSION: &str = "s-source-spawner";
const SOURCE_SPAWNER_DAEMON: &str = "d-source-spawner";

async fn listed_sessions(control: &mut Framed<UnixStream, LinesCodec>) -> Vec<SessionInfo> {
    serde_json::from_value(ok_payload(
        exchange(
            control,
            &Request::make("list-batched-activity", method::SESSION_LIST, Value::Null),
        )
        .await,
    ))
    .expect("public session list")
}

fn activity_for<'a>(id: &SessionId, sessions: &'a [SessionInfo]) -> Option<&'a str> {
    sessions
        .iter()
        .find(|session| &session.id == id)
        .expect("session appears in list")
        .native_last_activity_at
        .as_deref()
}

struct ClaudeRig {
    socket: TestSocket,
    control: Framed<UnixStream, LinesCodec>,
    shutdown: oneshot::Sender<()>,
    server: tokio::task::JoinHandle<()>,
    session: SessionInfo,
    argv_log: PathBuf,
    /// One line per agent launch: the session id and the agent's
    /// `GIT_CONFIG_COUNT` and its pairs 0 to 3.
    git_env_log: PathBuf,
    ack_log: PathBuf,
    /// One line per version probe the fixture program answered.
    version_probe_log: PathBuf,
    config_home: PathBuf,
    worker_state_root: PathBuf,
    store_path: PathBuf,
    registry_config: SessionRegistryConfig,
    additional_sessions: Vec<SessionId>,
    _bin: TestDir,
    _state: TestDir,
    cwd: TestDir,
    agents: TestDir,
    _config: TestDir,
}

impl ClaudeRig {
    fn journal_path(&self) -> PathBuf {
        let session_dir = self.worker_state_root.join(self.session.id.0.as_str());
        let mut journals = std::fs::read_dir(&session_dir)
            .expect("read the session's worker journal directory")
            .filter_map(std::result::Result::ok)
            .filter(|entry| entry.path().extension().is_some_and(|name| name == "json"))
            .map(|entry| entry.path())
            .collect::<Vec<_>>();
        journals.sort();
        assert_eq!(journals.len(), 1, "one worker generation: {journals:?}");
        journals.remove(0)
    }

    fn rewrite_durable_worker_id(&self, expected: &str, replacement: &str) {
        let original = std::fs::read(&self.store_path).expect("read durable session store");
        let mut changed = false;
        let lines = original
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| {
                let mut record: serde_json::Value =
                    serde_json::from_slice(line).expect("durable record decodes");
                if record["kind"] == "session"
                    && record["session_id"] == self.session.id.0.as_str()
                    && record["runtime"]["worker_id"] == expected
                {
                    record["runtime"]["worker_id"] = serde_json::json!(replacement);
                    changed = true;
                }
                serde_json::to_vec(&record).expect("durable record serializes")
            })
            .collect::<Vec<_>>();
        assert!(changed, "the durable record names a worker to mismatch");
        let mut rewritten = lines.join(&b'\n');
        rewritten.push(b'\n');
        std::fs::write(&self.store_path, rewritten).expect("rewrite durable session store");
    }

    #[expect(
        clippy::too_many_lines,
        reason = "the rig assembles the fixture agent, profile, hooks and daemon in one place"
    )]
    async fn new(tag: &str) -> Self {
        let bin = temp_dir(&format!("{tag}-bin"));
        let state = temp_dir(&format!("{tag}-state"));
        let cwd = temp_dir(&format!("{tag}-cwd"));
        let agents = temp_dir(&format!("{tag}-agents"));
        let config = temp_dir(&format!("{tag}-config"));
        let config_home = config.join(".claude");
        std::fs::create_dir(&config_home).expect("create fixture Claude home");
        pohunek_daemon::integration::install_claude(&config_home)
            .expect("install managed Claude hook");
        let hook = config_home.join("hooks/pohunek-agent-state.sh");
        let argv_log = state.join("argv.log");
        let git_env_log = state.join("git-env.log");
        let ack_log = state.join("hook-ack.log");
        let version_probe_log = state.join("version-probe.log");
        let script = bin.join("fixture-agent.sh");
        write_executable(
            &script,
            &format!(
                "#!/bin/bash\n\
                 printf '%s\\n' \"$*\" >> {argv:?}\n\
                 printf '%s %s %s %s %s %s %s %s %s %s\\n' \"$POHUNEK_SESSION_ID\" \"${{GIT_CONFIG_COUNT:-}}\" \"${{GIT_CONFIG_KEY_0:-}}\" \"${{GIT_CONFIG_VALUE_0:-}}\" \"${{GIT_CONFIG_KEY_1:-}}\" \"${{GIT_CONFIG_VALUE_1:-}}\" \"${{GIT_CONFIG_KEY_2:-}}\" \"${{GIT_CONFIG_VALUE_2:-}}\" \"${{GIT_CONFIG_KEY_3:-}}\" \"${{GIT_CONFIG_VALUE_3:-}}\" >> {git_env:?}\n\
                 printf '\\033[?2004h'\n\
                 while read -r action source reference; do\n\
                   case \"$action\" in\n\
                     cd) cd \"$source\" ;;
                   report) printf '{{\"session_id\":\"%s\",\"source\":\"%s\"}}' \"$reference\" \"$source\" | /bin/sh {hook:?} session; printf '%s\\n' \"$reference\" >> {ack:?} ;;\n\
                   esac\n\
                 done\n",
                argv = argv_log.display().to_string(),
                git_env = git_env_log.display().to_string(),
                hook = hook.display().to_string(),
                ack = ack_log.display().to_string(),
            ),
        );
        // The agent process is a Bash image named `claude`; the program the
        // profile names answers the official package's version probe and
        // execs that image in place, so the session child keeps its pid.
        let image_dir = bin.join("image");
        std::fs::create_dir(&image_dir).expect("create the fixture agent image directory");
        let image = image_dir.join("claude");
        pohunek_test_support::fs::copy_shell_image("/bin/bash", &image)
            .expect("copy fixture agent executable");
        let program = bin.join("claude");
        write_executable(
            &program,
            &format!(
                "#!/bin/sh\nif [ \"$1\" = --version ]; then echo probe >> {probes:?}; fi\n{}exec {:?} \"$@\"\n",
                official_runtimes::sh_version_answer("claude"),
                image.display().to_string(),
                probes = version_probe_log.display().to_string(),
            ),
        );
        std::fs::write(
            agents.join("claude-fixture.toml"),
            format!(
                "base = \"claude\"\n{}program = \"{}\"\nargs = [\"{}\"]\n[env]\nCLAUDE_CONFIG_DIR = \"{}\"\n",
                official_runtimes::profile_pin("claude"),
                program.display(),
                script.display(),
                config_home.display(),
            ),
        )
        .expect("write Claude host profile");
        let socket = temp_socket(tag);
        let store_path = state.join("metadata.jsonl");
        let registry_config = SessionRegistryConfig {
            shell_command: support::hermetic_shell(),
            store_path: Some(store_path.clone()),
            agents_dir: Some(agents.to_path_buf()),
            host_state_dir: Some(state.join("host-state")),
            ..SessionRegistryConfig::default()
        };
        let (shutdown, server, worker_home) =
            spawn_server_serving_official_runtimes(&socket, "0.0.0", registry_config.clone()).await;
        let worker_state_root = worker_home.join("state/pohunek/workers");
        let mut control = connect(&socket).await;
        let mut params = session_params_in(cwd.to_path_buf());
        "claude-fixture".clone_into(&mut params.agent);
        // The session has a spawner of its own, so a recovery that copied another
        // session's origin would show.
        let create = Request::make(
            "claude-fixture-new",
            method::SESSION_NEW,
            serde_json::to_value(params).expect("serialize params"),
        )
        .with_origin(
            Some(SessionId(SOURCE_SPAWNER_SESSION.to_owned())),
            Some(SOURCE_SPAWNER_DAEMON.to_owned()),
        )
        .expect("valid origin pair");
        let session: SessionInfo =
            serde_json::from_value(ok_payload(exchange(&mut control, &create).await))
                .expect("create fixture Claude session");
        wait_until("fixture agent to start reading its PTY", || async {
            argv_log.exists().then_some(())
        })
        .await;
        Self {
            socket,
            control,
            shutdown,
            server,
            session,
            argv_log,
            git_env_log,
            ack_log,
            version_probe_log,
            config_home,
            worker_state_root,
            store_path,
            registry_config,
            additional_sessions: Vec::new(),
            _bin: bin,
            _state: state,
            cwd,
            agents,
            _config: config,
        }
    }

    async fn report(&mut self, source: &str, reference: &str) {
        let id = self.session.id.clone();
        self.report_for(&id, source, reference).await;
    }

    /// Has the fixture agent of session `id` send the real `SessionStart` hook
    /// for conversation `reference` with `source`, and waits until
    /// `session.inspect` shows it as both the active conversation and the
    /// recovery target.
    ///
    /// The hook reports the active identity and the native reference in
    /// separate fire-and-forget requests with a 0.5 s socket timeout, so on a
    /// loaded host the daemon can record the reference after the hook has
    /// acknowledged and after the active identity shows.
    async fn report_for(&mut self, id: &SessionId, source: &str, reference: &str) {
        let submitted = input_session(
            &mut self.control,
            id,
            &format!("report {source} {reference}"),
        )
        .await;
        assert!(submitted.accepted, "fixture hook command accepted");
        read_file_until(&self.ack_log, reference.as_bytes()).await;
        let control = tokio::sync::Mutex::new(&mut self.control);
        wait_until("Claude hook report to reach session.inspect", || async {
            let mut control = control.lock().await;
            let session = inspect_session(&mut control, id).await;
            (session.active_agent_session_id.as_deref() == Some(reference)
                && session.native_session_id.as_deref() == Some(reference))
            .then_some(())
        })
        .await;
    }

    fn transcript(&self, reference: &str) {
        let project = self.config_home.join("projects/fixture");
        std::fs::create_dir_all(&project).expect("create fixture transcript directory");
        std::fs::write(project.join(format!("{reference}.jsonl")), "{}\n")
            .expect("write fixture transcript");
    }

    async fn start_with_reference(&mut self, reference: &str) -> SessionId {
        let mut params = session_params_in(self.cwd.to_path_buf());
        "claude-fixture".clone_into(&mut params.agent);
        let session: SessionInfo = serde_json::from_value(ok_payload(
            create_session_with_params(&mut self.control, params).await,
        ))
        .expect("create another Claude session");
        let id = session.id;
        self.additional_sessions.push(id.clone());
        let submitted = input_session(
            &mut self.control,
            &id,
            &format!("report startup {reference}"),
        )
        .await;
        assert!(submitted.accepted, "fixture hook command accepted");
        let control = tokio::sync::Mutex::new(&mut self.control);
        wait_until(
            "another Claude hook report to reach session.inspect",
            || async {
                let mut control = control.lock().await;
                let session = inspect_session(&mut control, &id).await;
                (session.active_agent_session_id.as_deref() == Some(reference)).then_some(())
            },
        )
        .await;
        id
    }

    async fn stop(&mut self, id: &SessionId) -> SessionInfo {
        let request = Request::make(
            "claude-recovery-stop",
            method::SESSION_STOP,
            serde_json::to_value(id).expect("serialize session id"),
        );
        ok_payload(exchange(&mut self.control, &request).await);
        // The worker persists its acknowledged journal after the stop answer;
        // a later journal edit must not race that write.
        let session_dir = self.worker_state_root.join(id.0.as_str());
        wait_until("every worker journal to be acknowledged", || async {
            let journals = std::fs::read_dir(&session_dir)
                .ok()?
                .filter_map(std::result::Result::ok)
                .map(|entry| entry.path())
                .filter(|path| path.extension().is_some_and(|name| name == "json"))
                .collect::<Vec<_>>();
            journals
                .iter()
                .all(|path| {
                    std::fs::read(path)
                        .ok()
                        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                        .is_some_and(|journal| journal["terminal_acknowledged"] == true)
                })
                .then_some(())
        })
        .await;
        inspect_session(&mut self.control, id).await
    }

    async fn resume(&mut self) -> Response {
        let id = self.session.id.clone();
        self.resume_session(&id).await
    }

    async fn resume_session(&mut self, id: &SessionId) -> Response {
        let request = Request::make(
            "claude-recovery-resume",
            method::SESSION_RESUME,
            serde_json::to_value(id).expect("serialize session id"),
        );
        exchange(&mut self.control, &request).await
    }

    /// Stops the daemon and starts a new one over the same store, profiles and
    /// socket path, as a daemon restart does.
    ///
    /// Boxed: the rig holds the session registry, whose future grew past
    /// the `large_futures` limit with the deferred initial prompt state.
    async fn restarted(self) -> Self {
        Box::pin(async move {
            let Self {
                socket,
                control,
                shutdown,
                server,
                ..
            } = self;
            drop(control);
            let _ = shutdown.send(());
            server.await.expect("control server stops");
            let (shutdown, server, worker_home) = respawn_server_serving_official_runtimes(
                &socket,
                "0.0.0",
                self.registry_config.clone(),
            )
            .await;
            let control = connect(&socket).await;
            Self {
                socket,
                control,
                shutdown,
                server,
                worker_state_root: worker_home.join("state/pohunek/workers"),
                ..self
            }
        })
        .await
    }

    /// Stops the daemon and leaves the sessions as they are.
    async fn stop_daemon(self) {
        drop(self.control);
        let _ = self.shutdown.send(());
        self.server.await.expect("control server stops");
    }

    async fn finish(mut self, child: Option<SessionId>) {
        for id in child
            .into_iter()
            .chain(self.additional_sessions.clone())
            .chain(std::iter::once(self.session.id.clone()))
        {
            self.stop(&id).await;
            let request = Request::make(
                "claude-recovery-remove",
                method::SESSION_REMOVE,
                serde_json::to_value(&id).expect("serialize session id"),
            );
            ok_payload(exchange(&mut self.control, &request).await);
        }
        let _ = self.shutdown.send(());
        self.server.await.expect("control server stops");
        let _ = self.socket;
    }
}

/// Boxed: the rig holds the session registry, whose future grew past the
/// `large_futures` limit with the deferred initial prompt state.
async fn assert_conversation_switch(source: &str, selected: &str) {
    Box::pin(async move {
        let mut rig = ClaudeRig::new(&format!("claude-{source}-recovery")).await;
        rig.transcript(LAUNCH);
        rig.transcript(selected);
        rig.report("startup", LAUNCH).await;
        rig.report(source, selected).await;
        let id = rig.session.id.clone();
        rig.stop(&id).await;
        let resumed = rig.resume().await;
        let argv = read_file_until(&rig.argv_log, b"--resume").await;
        rig.finish(None).await;

        assert!(resumed.is_ok(), "verified Claude conversation is resumable");
        assert!(
            String::from_utf8_lossy(&argv).contains(&format!("--resume {selected}")),
            "recovery must launch the selected Claude conversation; argv log: {}",
            String::from_utf8_lossy(&argv)
        );
    })
    .await;
}

/// A session created by reference outside every repository keeps holding the
/// reference after a stop and resume in the same daemon run.
#[tokio::test]
async fn a_resumed_by_reference_session_keeps_its_reference_outside_every_repository() {
    let mut rig = ClaudeRig::new("claude-reference-resume").await;
    let repo = init_git_repo();
    let add = Request::make(
        "claude-reference-add",
        method::PROJECT_ADD,
        serde_json::json!({ "path": repo.cwd() }),
    );
    let project: ProjectInfo =
        serde_json::from_value(ok_payload(exchange(&mut rig.control, &add).await))
            .expect("project info");
    let second = rig.cwd.join("second");
    std::fs::create_dir(&second).expect("create the second directory");
    let mut params = session_params_in(rig.cwd.to_path_buf());
    "claude-fixture".clone_into(&mut params.agent);
    params.project = Some(project.id.clone());
    params.cwd = Some(rig.cwd.to_path_buf());
    let session: SessionInfo = serde_json::from_value(ok_payload(
        create_session_with_params(&mut rig.control, params).await,
    ))
    .expect("create the by-reference session");
    let id = session.id;
    rig.additional_sessions.push(id.clone());
    rig.transcript(LAUNCH);
    rig.report_for(&id, "startup", LAUNCH).await;
    rig.stop(&id).await;
    ok_payload(rig.resume_session(&id).await);

    let submitted = input_session(&mut rig.control, &id, &format!("cd {}", second.display())).await;
    assert!(submitted.accepted, "fixture cd command accepted");
    let target = second.canonicalize().expect("canonical second directory");
    let control = tokio::sync::Mutex::new(&mut rig.control);
    let moved = wait_until("the daemon to observe the new directory", || async {
        let mut control = control.lock().await;
        let info = inspect_session(&mut control, &id).await;
        (info.cwd == target).then_some(info)
    })
    .await;
    rig.finish(None).await;

    assert_eq!(
        moved.project_id.as_deref(),
        Some(project.id.as_str()),
        "the resumed session still holds its reference"
    );
}

/// `session.new` with `params`, decoded with its replay marker.
async fn keyed_create(
    control: &mut Framed<UnixStream, LinesCodec>,
    params: &Value,
) -> protocol::SessionNewResult {
    let request = Request::make("claude-keyed-new", method::SESSION_NEW, params.clone());
    serde_json::from_value(ok_payload(exchange(control, &request).await))
        .expect("session.new result")
}

/// A recovered session keeps the idempotency key of its creating request, in
/// memory and in the record the recovery writes.
#[tokio::test]
async fn a_recovered_session_keeps_the_key_of_its_creating_request() {
    let mut rig = ClaudeRig::new("claude-key-resume").await;
    let mut params =
        serde_json::to_value(session_params_in(rig.cwd.to_path_buf())).expect("serialize params");
    params["agent"] = serde_json::json!("claude-fixture");
    params["client_request_id"] = serde_json::json!("req-recovered");
    let created = keyed_create(&mut rig.control, &params).await;
    let id = created.session.id.clone();
    rig.additional_sessions.push(id.clone());
    rig.transcript(LAUNCH);
    rig.report_for(&id, "startup", LAUNCH).await;
    rig.stop(&id).await;
    ok_payload(rig.resume_session(&id).await);

    let replay = keyed_create(&mut rig.control, &params).await;
    assert_eq!(
        replay.replayed,
        Some(true),
        "the recovered session holds the key"
    );
    assert_eq!(replay.session.id, id);

    rig.stop(&id).await;
    let mut rig = rig.restarted().await;
    let after_restart = keyed_create(&mut rig.control, &params).await;
    assert_eq!(
        after_restart.replayed,
        Some(true),
        "the recovery wrote the key to the durable record"
    );
    assert_eq!(after_restart.session.id, id);
    rig.stop_daemon().await;
}

/// A session started with `skip_repo_hooks` keeps the switch through a resume,
/// which rebuilds the session from its resume binding, and through a daemon
/// restart after it (#2366). Its directory is a repository that configures a
/// hook (`hook.resume-lint.command`); both launches turn it off by name.
#[tokio::test]
async fn a_resumed_session_keeps_skipping_the_repository_hooks() {
    let mut rig = ClaudeRig::new("claude-skip-resume").await;
    for args in [
        &["init", "-q"][..],
        &["config", "hook.resume-lint.command", "true"],
        &["config", "hook.resume-lint.event", "post-index-change"],
    ] {
        let status = pohunek_test_support::git::command()
            .arg("-C")
            .arg(rig.cwd.to_path_buf())
            .args(args)
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?}");
    }
    let mut params =
        serde_json::to_value(session_params_in(rig.cwd.to_path_buf())).expect("serialize params");
    params["agent"] = serde_json::json!("claude-fixture");
    params["skip_repo_hooks"] = serde_json::json!(true);
    let created = keyed_create(&mut rig.control, &params).await;
    assert!(
        created.session.skip_repo_hooks,
        "the create records the switch"
    );
    let id = created.session.id.clone();
    rig.additional_sessions.push(id.clone());
    rig.transcript(LAUNCH);
    rig.report_for(&id, "startup", LAUNCH).await;
    rig.stop(&id).await;
    ok_payload(rig.resume_session(&id).await);

    let resumed = inspect_session(&mut rig.control, &id).await;
    assert!(resumed.skip_repo_hooks, "the relaunch keeps the switch");
    // Both launches of the switched agent get git's hooks turned off; the
    // rig's own session, started without the switch, does not. Each launch
    // appends its line when the fixture script starts, which is after the
    // launch request is answered, so wait for the relaunch's line.
    let log_path = rig.git_env_log.clone();
    let recorded_lines = |session: &SessionId| {
        std::fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .filter(|line| line.split(' ').next() == Some(session.0.as_str()))
            .count()
    };
    wait_until("the relaunched agent to record its git env", || async {
        (recorded_lines(&id) >= 2 && recorded_lines(&rig.session.id) >= 1).then_some(())
    })
    .await;
    let launches = std::fs::read_to_string(&rig.git_env_log).expect("read the git env log");
    let of = |session: &SessionId| {
        launches
            .lines()
            .filter(|line| line.split(' ').next() == Some(session.0.as_str()))
            .map(|line| line.split_once(' ').map_or("", |(_, rest)| rest).to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        of(&id),
        vec![
            "4 core.hooksPath /dev/null core.fsmonitor false hook.resume-lint.event  \
             hook.resume-lint.enabled false";
            2
        ],
        "create and relaunch: {launches}"
    );
    assert_eq!(of(&rig.session.id), vec![" ".repeat(8)], "{launches}");

    rig.stop(&id).await;
    let mut rig = rig.restarted().await;
    let after_restart = inspect_session(&mut rig.control, &id).await;
    assert!(
        after_restart.skip_repo_hooks,
        "the recovery wrote the switch to the durable record"
    );
    rig.stop_daemon().await;
}

/// A session that has captured a native id keeps a metadata edit in its durable
/// session record.
#[tokio::test]
async fn metadata_set_on_a_native_bound_session_is_written_to_its_durable_record() {
    let mut rig = ClaudeRig::new("claude-metadata-durable").await;
    rig.transcript(LAUNCH);
    rig.report("startup", LAUNCH).await;
    let id = rig.session.id.clone();

    super::session_metadata::set_edited_key(&mut rig.control, &id).await;
    super::session_metadata::assert_native_session_edit_is_durable(&rig.store_path, &id);
    rig.finish(None).await;
}

/// A metadata edit of a native-bound session is part of the durable record the
/// next daemon adopts the session from.
#[tokio::test]
async fn metadata_set_on_a_native_bound_session_survives_a_restart() {
    let mut rig = ClaudeRig::new("claude-metadata-restart").await;
    rig.transcript(LAUNCH);
    rig.report("startup", LAUNCH).await;
    let id = rig.session.id.clone();
    super::session_metadata::set_edited_key(&mut rig.control, &id).await;
    rig.stop(&id).await;

    let mut rig = rig.restarted().await;
    let adopted = inspect_session(&mut rig.control, &id).await;
    super::session_metadata::assert_native_session_edit_is_durable(&rig.store_path, &id);
    rig.stop_daemon().await;

    super::session_metadata::assert_edit_survived(&adopted);
}

#[tokio::test]
async fn claude_clear_recovery_selects_the_verified_new_conversation() {
    assert_conversation_switch("clear", CLEAR).await;
}

#[tokio::test]
async fn claude_in_session_resume_selects_the_verified_conversation() {
    assert_conversation_switch("resume", SELECTED).await;
}

#[tokio::test]
async fn claude_public_inspect_and_list_show_verified_transcript_activity() {
    let mut rig = ClaudeRig::new("claude-public-activity").await;
    rig.transcript(LAUNCH);
    rig.transcript(CLEAR);
    let transcript = rig
        .config_home
        .join("projects/fixture")
        .join(format!("{CLEAR}.jsonl"));
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&transcript)
        .expect("open selected transcript");
    file.set_times(
        std::fs::FileTimes::new()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000)),
    )
    .expect("set fixture transcript activity");
    rig.report("startup", LAUNCH).await;
    rig.report("clear", CLEAR).await;

    let inspected = inspect_session(&mut rig.control, &rig.session.id).await;
    let listed: Vec<SessionInfo> = serde_json::from_value(ok_payload(
        exchange(
            &mut rig.control,
            &Request::make("list-native-activity", method::SESSION_LIST, Value::Null),
        )
        .await,
    ))
    .expect("public session list");
    let listed = listed
        .into_iter()
        .find(|session| session.id == rig.session.id)
        .expect("listed Claude session");
    assert_eq!(inspected.native_session_id.as_deref(), Some(CLEAR));
    assert_eq!(listed.native_session_id.as_deref(), Some(CLEAR));
    assert_eq!(
        inspected.native_last_activity_at.as_deref(),
        Some("2023-11-14T22:13:20Z")
    );
    assert_eq!(
        listed.native_last_activity_at,
        inspected.native_last_activity_at
    );
    assert_ne!(
        inspected.native_last_activity_at.as_deref(),
        Some(inspected.updated_at.as_str())
    );

    std::fs::remove_file(transcript).expect("remove selected transcript");
    let missing = inspect_session(&mut rig.control, &rig.session.id).await;
    let listed_missing: Vec<SessionInfo> = serde_json::from_value(ok_payload(
        exchange(
            &mut rig.control,
            &Request::make("list-missing-activity", method::SESSION_LIST, Value::Null),
        )
        .await,
    ))
    .expect("public session list after removal");
    rig.finish(None).await;
    assert_eq!(missing.native_session_id.as_deref(), Some(CLEAR));
    assert_eq!(missing.native_last_activity_at, None);
    assert_eq!(listed_missing[0].native_last_activity_at, None);
}

#[tokio::test]
async fn claude_list_reads_multiple_targets_in_one_large_store_without_following_symlinks() {
    const FILLER_FILES: usize = 1_024;
    let mut rig = ClaudeRig::new("claude-batched-activity").await;
    let project = rig.config_home.join("projects/fixture");
    std::fs::create_dir_all(&project).expect("create fixture transcript directory");
    for index in 0..FILLER_FILES {
        std::fs::write(project.join(format!("unrelated-{index}.jsonl")), "{}\n")
            .expect("populate shared transcript store");
    }
    rig.transcript(LAUNCH);
    rig.transcript(CLEAR);
    for (reference, seconds) in [(LAUNCH, 1_700_000_000), (CLEAR, 1_700_000_100)] {
        std::fs::File::options()
            .write(true)
            .open(project.join(format!("{reference}.jsonl")))
            .expect("open transcript to set activity")
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds)),
            )
            .expect("set transcript activity");
    }
    let outside = rig.config_home.join("outside-conversation.jsonl");
    std::fs::write(&outside, "{}\n").expect("write outside transcript");
    std::os::unix::fs::symlink(&outside, project.join(format!("{SELECTED}.jsonl")))
        .expect("link transcript outside the store");
    rig.report("startup", LAUNCH).await;
    let clear_id = rig.start_with_reference(CLEAR).await;
    let symlink_id = rig.start_with_reference(SELECTED).await;
    let listed = listed_sessions(&mut rig.control).await;
    assert_eq!(
        activity_for(&rig.session.id, &listed),
        Some("2023-11-14T22:13:20Z")
    );
    assert_eq!(
        activity_for(&clear_id, &listed),
        Some("2023-11-14T22:15:00Z")
    );
    assert_eq!(activity_for(&symlink_id, &listed), None);

    std::fs::remove_file(project.join(format!("{CLEAR}.jsonl")))
        .expect("remove one transcript after the first list");
    let listed_again = listed_sessions(&mut rig.control).await;
    assert_eq!(
        activity_for(&rig.session.id, &listed_again),
        Some("2023-11-14T22:13:20Z")
    );
    assert_eq!(activity_for(&clear_id, &listed_again), None);
    assert_eq!(activity_for(&symlink_id, &listed_again), None);
    rig.finish(None).await;
}

fn pi_descriptor(program: &std::path::Path) -> String {
    format!(
        "schema = 1\nid = \"acme.runtime.pi\"\nversion = \"1.0.0\"\nruntime_api = 1\n\
         [runtime]\nid = \"pi\"\nname = \"Pi fixture\"\nprogram = {program:?}\nargs = []\n\
         detect_manifest = \"detect.toml\"\nprompt_arg = true\n\
         [input]\nbracketed_paste = false\nsubmit_delay_ms = 0\ntext_policy = \"unrestricted\"\n\
         [resume]\nsupported = true\nreference_kind = \"id\"\nargs = [\"--session\", \"{{reference}}\"]\n\
         [fork]\nsupported = true\nargs = [\"--fork\", \"{{reference}}\"]\n\
         [native_reference]\nstrategy = \"assigned\"\nlaunch_args = [\"--session-id\", \"{{reference}}\"]\n\
         [native_reference.existence]\ncheck = \"file\"\nroot_env = \"PI_CODING_AGENT_DIR\"\n\
         dir = \"sessions\"\nfile_name = \"_{{reference}}.jsonl\"\nname_match = \"ends_with\"\nmax_depth = 1\n",
        program = program.display().to_string(),
    )
}

fn pi_archive_from_descriptor(descriptor: String) -> (Vec<u8>, package::PackageDigest) {
    let archive = package::build_archive(
        &[
            package::ArchiveEntry {
                path: "runtime.toml".to_owned(),
                contents: descriptor.into_bytes(),
                executable: false,
            },
            package::ArchiveEntry {
                path: "detect.toml".to_owned(),
                contents: b"[[rules]]\nid = \"ready\"\nstate = \"idle\"\npriority = 100\nregion = \"whole_recent\"\nany = [{ contains = \"ready\" }]\n".to_vec(),
                executable: false,
            },
        ],
        &package::Limits::DEFAULT,
    )
    .expect("build fixture Pi package");
    let digest = package::read_archive(&archive, &package::Limits::DEFAULT)
        .expect("read fixture Pi package")
        .digest()
        .clone();
    (archive, digest)
}

fn pi_archive(program: &std::path::Path) -> (Vec<u8>, package::PackageDigest) {
    pi_archive_from_descriptor(pi_descriptor(program))
}

async fn install_pi_archive(
    control: &mut Framed<UnixStream, LinesCodec>,
    archive_path: &std::path::Path,
    digest: &package::PackageDigest,
) {
    let installed = exchange(
        control,
        &Request::make(
            "install-pi-batch-package",
            method::PACKAGE_INSTALL,
            serde_json::json!({
                "archive_path": archive_path,
                "trust": { "kind": "explicit_digest", "digest": digest },
                "enable": true,
                "select": true,
                "dry_run": false
            }),
        ),
    )
    .await;
    ok_payload(installed);
}

async fn assert_invalid_pi_descriptors_are_refused(
    control: &mut Framed<UnixStream, LinesCodec>,
    state: &std::path::Path,
    program: &std::path::Path,
) {
    let baseline: protocol::PackageListResult = serde_json::from_value(ok_payload(
        exchange(
            control,
            &Request::make("list-before-invalid-pi", method::PACKAGE_LIST, Value::Null),
        )
        .await,
    ))
    .expect("list installed package");
    let valid = pi_descriptor(program);
    let path_hook = valid
        .replace("reference_kind = \"id\"", "reference_kind = \"path\"")
        .replace(
            "strategy = \"assigned\"\nlaunch_args = [\"--session-id\", \"{reference}\"]",
            "strategy = \"hook\"",
        );
    assert_ne!(path_hook, valid, "path-kind hook descriptor differs");
    assert!(path_hook.contains("strategy = \"hook\""));
    assert!(!path_hook.contains("launch_args"));
    let deep_scan = valid.replace("max_depth = 1", "max_depth = 9");
    assert_ne!(deep_scan, valid, "invalid scan depth differs");
    let store_env_without_depth = valid.replace(
        "max_depth = 1\n",
        "max_depth = 1\nstore_env = \"PI_CODING_AGENT_SESSION_DIR\"\n",
    );
    assert_ne!(store_env_without_depth, valid, "store variable added");
    let positional_relocating_arg = valid.replace(
        "max_depth = 1\n",
        "max_depth = 1\nrelocating_args = [\"sessions\"]\n",
    );
    assert_ne!(
        positional_relocating_arg, valid,
        "relocating argument added"
    );
    let escaping_setting = valid.replace(
        "max_depth = 1\n",
        "max_depth = 1\nrelocating_settings = [{ base = \"cwd\", path = \"../settings.json\", key = \"sessionDir\" }]\n",
    );
    assert_ne!(escaping_setting, valid, "relocating setting added");
    for (name, descriptor) in [
        ("path-hook", path_hook),
        ("deep-scan", deep_scan),
        ("store-env-without-depth", store_env_without_depth),
        ("positional-relocating-arg", positional_relocating_arg),
        ("escaping-setting", escaping_setting),
    ] {
        let (archive, digest) = pi_archive_from_descriptor(descriptor);
        let archive_path = state.join(format!("invalid-{name}.tar.zst"));
        std::fs::write(&archive_path, archive).expect("write invalid fixture package");
        let response = exchange(
            control,
            &Request::make(
                name,
                method::PACKAGE_INSTALL,
                serde_json::json!({
                    "archive_path": archive_path,
                    "trust": { "kind": "explicit_digest", "digest": digest },
                    "enable": true,
                    "select": true,
                    "dry_run": false
                }),
            ),
        )
        .await;
        let Err(error) = response.into_result() else {
            panic!("invalid {name} descriptor must be rejected");
        };
        assert_eq!(error.code, "package_descriptor_invalid", "{name}");
    }
    let after: protocol::PackageListResult = serde_json::from_value(ok_payload(
        exchange(
            control,
            &Request::make("list-after-invalid-pi", method::PACKAGE_LIST, Value::Null),
        )
        .await,
    ))
    .expect("list packages after refused installs");
    assert_eq!(
        after, baseline,
        "refused installs cannot mutate the registry"
    );
}

fn write_pi_transcripts(config_home: &std::path::Path, sessions: &[SessionInfo]) -> PathBuf {
    let project = config_home.join("sessions/project");
    std::fs::create_dir_all(&project).expect("create Pi session store");
    for (index, seconds) in [(0, 1_700_000_000), (1, 1_700_000_100)] {
        let reference = sessions[index]
            .native_session_id
            .as_deref()
            .expect("Pi assigned ID");
        let transcript = project.join(format!("2026-10-10T0{index}_{reference}.jsonl"));
        std::fs::write(&transcript, "{}\n").expect("write Pi transcript");
        std::fs::File::options()
            .write(true)
            .open(&transcript)
            .expect("open Pi transcript")
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds)),
            )
            .expect("set Pi transcript activity");
    }
    let outside = config_home.join("outside.jsonl");
    std::fs::write(&outside, "{}\n").expect("write outside transcript");
    std::os::unix::fs::symlink(
        &outside,
        project.join(format!(
            "2026-10-10T02_{}.jsonl",
            sessions[2]
                .native_session_id
                .as_deref()
                .expect("Pi assigned ID")
        )),
    )
    .expect("link outside transcript");
    project
}

async fn list_with_unreadable_pi_transcript(
    control: &mut Framed<UnixStream, LinesCodec>,
    config_home: &std::path::Path,
    project: &std::path::Path,
    sessions: &[SessionInfo],
) -> (Vec<SessionInfo>, SessionInfo) {
    let first_reference = sessions[0]
        .native_session_id
        .as_deref()
        .expect("Pi assigned ID");
    let first_name = format!("2026-10-10T00_{first_reference}.jsonl");
    let inaccessible = config_home.join("sessions").join(&first_name);
    std::fs::rename(project.join(&first_name), &inaccessible)
        .expect("move first transcript ahead of the project directory");
    std::fs::write(project.join(&first_name), "{}\n")
        .expect("create later duplicate of the unreadable transcript");
    std::fs::set_permissions(
        &inaccessible,
        <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o000),
    )
    .expect("make first transcript unreadable");
    // The guard restores the transcript's mode on every exit path, so a
    // panic in the exchange below cannot leave it unreadable for the fixture.
    let _transcript_mode = pohunek_test_support::fs::ModeRestoreOnDrop::new(&inaccessible);
    let listed = listed_sessions(control).await;
    let inspected = inspect_session(control, &sessions[1].id).await;
    (listed, inspected)
}

async fn list_with_unreadable_pi_directory(
    control: &mut Framed<UnixStream, LinesCodec>,
    config_home: &std::path::Path,
    project: &std::path::Path,
    session: &SessionInfo,
) -> (Vec<SessionInfo>, PathBuf) {
    let root = config_home.join("sessions");
    let blocked = root.join("blocked");
    let healthy = root.join("healthy");
    std::fs::create_dir(&blocked).expect("create unreadable sibling before the healthy one");
    std::fs::create_dir(&healthy).expect("create healthy sibling");
    let reference = session
        .native_session_id
        .as_deref()
        .expect("Pi assigned ID");
    let name = format!("2026-10-10T01_{reference}.jsonl");
    let transcript = healthy.join(&name);
    std::fs::rename(project.join(name), &transcript)
        .expect("move healthy transcript behind unreadable sibling");
    std::fs::set_permissions(
        &blocked,
        <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o000),
    )
    .expect("make sibling directory unreadable");
    // The guard restores the sibling directory on every exit path, so a
    // panic in the exchange below cannot leave it undeletable.
    let _blocked_mode = pohunek_test_support::fs::ModeRestoreOnDrop::new(&blocked);
    let listed = listed_sessions(control).await;
    (listed, transcript)
}

#[tokio::test]
async fn pi_package_list_batches_suffix_matches_and_ignores_symlinks() {
    let bin = temp_dir("pi-batch-bin");
    let state = temp_dir("pi-batch-state");
    let cwd = temp_dir("pi-batch-cwd");
    let agents = temp_dir("pi-batch-agents");
    let config = temp_dir("pi-batch-config");
    let program = bin.join("pi-fixture.sh");
    write_executable(
        &program,
        "#!/bin/sh\nprintf '\\033[?2004h'\nwhile IFS= read -r line; do :; done\n",
    );
    let (archive, digest) = pi_archive(&program);
    let archive_path = state.join("pi.tar.zst");
    std::fs::write(&archive_path, archive).expect("write fixture Pi archive");
    let config_home = config.join("pi");
    std::fs::create_dir(&config_home).expect("create Pi config home");
    std::fs::write(
        agents.join("pi-fixture.toml"),
        format!(
            "base = \"pi\"\npackage = \"acme.runtime.pi\"\ndigest = \"{digest}\"\n\
             [env]\nPI_CODING_AGENT_DIR = \"{}\"\n",
            config_home.display()
        ),
    )
    .expect("write pinned Pi profile");
    let socket = temp_socket("pi-batch-activity");
    let registry_config = SessionRegistryConfig {
        shell_command: support::hermetic_shell(),
        store_path: Some(state.join("metadata.jsonl")),
        agents_dir: Some(agents.to_path_buf()),
        plugins_dir: Some(state.join("plugins")),
        host_state_dir: Some(state.join("host-state")),
        ..SessionRegistryConfig::default()
    };
    let (shutdown, server, _worker_home) =
        spawn_server_with_config(&socket, "0.0.0", registry_config).await;
    let mut control = connect(&socket).await;
    install_pi_archive(&mut control, &archive_path, &digest).await;
    assert_invalid_pi_descriptors_are_refused(&mut control, &state, &program).await;
    let mut sessions = Vec::new();
    for _ in 0..3 {
        let mut params = session_params_in(cwd.to_path_buf());
        "pi-fixture".clone_into(&mut params.agent);
        let session: SessionInfo = serde_json::from_value(ok_payload(
            create_session_with_params(&mut control, params).await,
        ))
        .expect("create package-backed Pi session");
        assert!(
            session.native_session_id.is_some(),
            "Pi gets an assigned ID"
        );
        sessions.push(session);
    }
    let project = write_pi_transcripts(&config_home, &sessions);
    let listed = listed_sessions(&mut control).await;
    let inspected = inspect_session(&mut control, &sessions[0].id).await;
    let (listed_unreadable, inspected_healthy) =
        list_with_unreadable_pi_transcript(&mut control, &config_home, &project, &sessions).await;
    let (listed_unreadable_directory, second_transcript) =
        list_with_unreadable_pi_directory(&mut control, &config_home, &project, &sessions[1]).await;
    std::fs::remove_file(second_transcript).expect("remove Pi transcript");
    let listed_missing = listed_sessions(&mut control).await;
    for session in &sessions {
        let request = Request::make(
            "remove-pi-batch-session",
            method::SESSION_REMOVE,
            serde_json::to_value(&session.id).expect("serialize session id"),
        );
        ok_payload(exchange(&mut control, &request).await);
    }
    let _ = shutdown.send(());
    server.await.expect("Pi control server stops");

    assert_eq!(
        activity_for(&sessions[0].id, &listed),
        Some("2023-11-14T22:13:20Z")
    );
    assert_eq!(
        activity_for(&sessions[1].id, &listed),
        Some("2023-11-14T22:15:00Z")
    );
    assert_eq!(activity_for(&sessions[2].id, &listed), None);
    assert_eq!(activity_for(&sessions[0].id, &listed_unreadable), None);
    assert_eq!(
        activity_for(&sessions[1].id, &listed_unreadable),
        Some("2023-11-14T22:15:00Z"),
        "one unreadable transcript cannot hide another session's activity"
    );
    assert_eq!(
        inspected_healthy.native_last_activity_at.as_deref(),
        Some("2023-11-14T22:15:00Z")
    );
    assert_eq!(
        activity_for(&sessions[1].id, &listed_unreadable_directory),
        Some("2023-11-14T22:15:00Z"),
        "one unreadable directory cannot hide a healthy sibling"
    );
    assert_eq!(
        inspected.native_last_activity_at,
        activity_for(&sessions[0].id, &listed).map(str::to_owned)
    );
    assert_eq!(activity_for(&sessions[1].id, &listed_missing), None);
}

/// [`pi_descriptor`] whose existence check also declares Pi's session-dir
/// variable, flag and settings.
fn pi_relocating_descriptor(program: &std::path::Path) -> String {
    pi_descriptor(program).replace(
        "max_depth = 1\n",
        "max_depth = 1\nstore_env = \"PI_CODING_AGENT_SESSION_DIR\"\nstore_max_depth = 0\n\
         relocating_args = [\"--session-dir\"]\n\
         relocating_settings = [\n  { base = \"root\", path = \"settings.json\", key = \"sessionDir\" },\n  \
         { base = \"cwd\", path = \".pi/settings.json\", key = \"sessionDir\" },\n]\n",
    )
}

/// Creates a session of `profile` in `cwd` and returns the response.
async fn new_pi_session(
    control: &mut Framed<UnixStream, LinesCodec>,
    profile: &str,
    cwd: &std::path::Path,
) -> Response {
    let mut params = session_params_in(cwd.to_path_buf());
    profile.clone_into(&mut params.agent);
    create_session_with_params(control, params).await
}

/// Asserts that `response` refuses a launch whose Pi keeps its sessions
/// elsewhere, naming the variable that would resolve it.
fn assert_store_relocated(response: Response, case: &str) {
    let error = err_payload(response);
    assert_eq!(
        error.code, "agent_native_store_relocated",
        "{case}: {error:?}"
    );
    assert!(
        error
            .recover
            .as_deref()
            .is_some_and(|hint| hint.contains("PI_CODING_AGENT_SESSION_DIR")),
        "{case}: the hint names the store variable: {error:?}"
    );
}

/// Writes the Pi profiles of the relocation scenario: `pi-settings` (agent
/// settings name another session dir), `pi-flag` (the profile passes
/// `--session-dir`) and `pi-store` (the variable names `store`).
fn write_relocation_profiles(
    agents: &std::path::Path,
    digest: &package::PackageDigest,
    config_home: &std::path::Path,
    store: &std::path::Path,
) {
    let profile = |args: &str, session_dir: bool| {
        let variable = if session_dir {
            format!("PI_CODING_AGENT_SESSION_DIR = \"{}\"\n", store.display())
        } else {
            String::new()
        };
        format!(
            "base = \"pi\"\npackage = \"acme.runtime.pi\"\ndigest = \"{digest}\"\n{args}\
             [env]\nPI_CODING_AGENT_DIR = \"{}\"\n{variable}",
            config_home.display()
        )
    };
    let flag = format!("args = [\"--session-dir\", \"{}\"]\n", store.display());
    for (name, contents) in [
        ("pi-settings", profile("", false)),
        ("pi-flag", profile(&flag, true)),
        ("pi-store", profile("", true)),
    ] {
        std::fs::write(agents.join(format!("{name}.toml")), contents)
            .expect("write pinned Pi profile");
    }
}

/// Writes the session file of `reference` directly in `store`, with a fixed
/// modification time.
fn write_flat_transcript(store: &std::path::Path, reference: &str) {
    let transcript = store.join(format!("2026-10-12T00-00-00-000Z_{reference}.jsonl"));
    std::fs::write(&transcript, "{}\n").expect("write Pi transcript");
    std::fs::File::options()
        .write(true)
        .open(&transcript)
        .expect("open Pi transcript")
        .set_times(
            std::fs::FileTimes::new().set_modified(
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000),
            ),
        )
        .expect("set Pi transcript activity");
}

/// Stops `id`, resumes it, then stops and removes it; returns the resume
/// outcome.
async fn resume_and_remove(
    control: &mut Framed<UnixStream, LinesCodec>,
    id: &SessionId,
) -> Result<Value, protocol::ProtocolError> {
    let request = |name: &str, method: &str| {
        Request::make(
            name,
            method,
            serde_json::to_value(id).expect("serialize session id"),
        )
    };
    ok_payload(exchange(control, &request("pi-store-stop", method::SESSION_STOP)).await);
    let resumed = exchange(control, &request("pi-store-resume", method::SESSION_RESUME))
        .await
        .into_result();
    ok_payload(exchange(control, &request("pi-store-stop", method::SESSION_STOP)).await);
    ok_payload(exchange(control, &request("pi-store-remove", method::SESSION_REMOVE)).await);
    resumed
}

#[tokio::test]
async fn pi_package_store_relocation_is_refused_at_launch_and_followed_through_the_variable() {
    let bin = temp_dir("pi-store-bin");
    let state = temp_dir("pi-store-state");
    let cwd = temp_dir("pi-store-cwd");
    let agents = temp_dir("pi-store-agents");
    let config = temp_dir("pi-store-config");
    let program = bin.join("pi-fixture.sh");
    write_executable(
        &program,
        "#!/bin/sh\nprintf '\\033[?2004h'\nwhile IFS= read -r line; do :; done\n",
    );
    let (archive, digest) = pi_archive_from_descriptor(pi_relocating_descriptor(&program));
    let archive_path = state.join("pi.tar.zst");
    std::fs::write(&archive_path, archive).expect("write fixture Pi archive");
    let config_home = config.join("pi");
    let store = config.join("pi-sessions");
    std::fs::create_dir(&config_home).expect("create Pi agent dir");
    std::fs::create_dir(&store).expect("create Pi session dir");
    std::fs::write(
        config_home.join("settings.json"),
        "\u{feff}{\"sessionDir\": \"/elsewhere\"}",
    )
    .expect("write settings naming another session dir");
    write_relocation_profiles(&agents, &digest, &config_home, &store);
    let socket = temp_socket("pi-store-relocation");
    let registry_config = SessionRegistryConfig {
        shell_command: support::hermetic_shell(),
        store_path: Some(state.join("metadata.jsonl")),
        agents_dir: Some(agents.to_path_buf()),
        plugins_dir: Some(state.join("plugins")),
        host_state_dir: Some(state.join("host-state")),
        ..SessionRegistryConfig::default()
    };
    let (shutdown, server, _worker_home) =
        spawn_server_with_config(&socket, "0.0.0", registry_config).await;
    let mut control = connect(&socket).await;
    install_pi_archive(&mut control, &archive_path, &digest).await;

    // Pi would keep the sessions in the settings' directory, or in the flag's.
    let refused_by_settings = new_pi_session(&mut control, "pi-settings", &cwd).await;
    let refused_by_flag = new_pi_session(&mut control, "pi-flag", &cwd).await;
    let left_by_refusals = listed_sessions(&mut control).await;

    // The variable wins over the settings in Pi, and the check follows it.
    let session: SessionInfo = serde_json::from_value(ok_payload(
        new_pi_session(&mut control, "pi-store", &cwd).await,
    ))
    .expect("create Pi session with a session dir");
    write_flat_transcript(
        &store,
        session
            .native_session_id
            .as_deref()
            .expect("Pi gets an assigned ID"),
    );
    let listed = listed_sessions(&mut control).await;
    let resumed = resume_and_remove(&mut control, &session.id).await;
    let _ = shutdown.send(());
    server.await.expect("Pi control server stops");

    assert_store_relocated(refused_by_settings, "sessionDir in the agent settings");
    assert_store_relocated(refused_by_flag, "--session-dir in the profile args");
    assert!(
        left_by_refusals.is_empty(),
        "a refused launch leaves no session: {left_by_refusals:?}"
    );
    assert_eq!(
        activity_for(&session.id, &listed),
        Some("2023-11-14T22:13:20Z"),
        "the activity lookup reads the variable's directory"
    );
    resumed.expect("the session resumes from the variable's directory");
}

#[tokio::test]
async fn pi_package_settings_written_after_launch_refuse_resume() {
    let bin = temp_dir("pi-moved-bin");
    let state = temp_dir("pi-moved-state");
    let cwd = temp_dir("pi-moved-cwd");
    let agents = temp_dir("pi-moved-agents");
    let config = temp_dir("pi-moved-config");
    let program = bin.join("pi-fixture.sh");
    write_executable(
        &program,
        "#!/bin/sh\nprintf '\\033[?2004h'\nwhile IFS= read -r line; do :; done\n",
    );
    let (archive, digest) = pi_archive_from_descriptor(pi_relocating_descriptor(&program));
    let archive_path = state.join("pi.tar.zst");
    std::fs::write(&archive_path, archive).expect("write fixture Pi archive");
    let config_home = config.join("pi");
    std::fs::create_dir(&config_home).expect("create Pi agent dir");
    std::fs::write(
        agents.join("pi-plain.toml"),
        format!(
            "base = \"pi\"\npackage = \"acme.runtime.pi\"\ndigest = \"{digest}\"\n\
             [env]\nPI_CODING_AGENT_DIR = \"{}\"\n",
            config_home.display()
        ),
    )
    .expect("write pinned Pi profile");
    let socket = temp_socket("pi-moved-store");
    let registry_config = SessionRegistryConfig {
        shell_command: support::hermetic_shell(),
        store_path: Some(state.join("metadata.jsonl")),
        agents_dir: Some(agents.to_path_buf()),
        plugins_dir: Some(state.join("plugins")),
        host_state_dir: Some(state.join("host-state")),
        ..SessionRegistryConfig::default()
    };
    let (shutdown, server, _worker_home) =
        spawn_server_with_config(&socket, "0.0.0", registry_config).await;
    let mut control = connect(&socket).await;
    install_pi_archive(&mut control, &archive_path, &digest).await;
    let session: SessionInfo = serde_json::from_value(ok_payload(
        new_pi_session(&mut control, "pi-plain", &cwd).await,
    ))
    .expect("create Pi session in the default store");
    let project = config_home.join("sessions/--project--");
    std::fs::create_dir_all(&project).expect("create the default store");
    std::fs::write(
        project.join(format!(
            "2026-10-12T00-00-00-000Z_{}.jsonl",
            session
                .native_session_id
                .as_deref()
                .expect("Pi gets an assigned ID")
        )),
        "{}\n",
    )
    .expect("write Pi transcript");
    // The project now tells Pi to keep its sessions somewhere else.
    std::fs::create_dir(cwd.join(".pi")).expect("create project settings dir");
    std::fs::write(
        cwd.join(".pi/settings.json"),
        r#"{"sessionDir": "/elsewhere"}"#,
    )
    .expect("write project settings");
    let resumed = resume_and_remove(&mut control, &session.id).await;
    let _ = shutdown.send(());
    server.await.expect("Pi control server stops");

    assert_recovery_refused(
        &resumed.expect_err("resume after a project sessionDir is refused"),
        "resume after a project sessionDir",
    );
}

/// Asserts that a resume was refused because a setting moves the
/// store, with a hint to undo what changed since the launch: remove the
/// setting, or restore the variable the launch had.
fn assert_recovery_refused(error: &protocol::ProtocolError, case: &str) {
    assert_eq!(
        error.code, "agent_native_store_relocated",
        "{case}: {error:?}"
    );
    let hint = error.recover.as_deref().unwrap_or_default();
    assert!(
        hint.contains("remove the setting")
            && hint.contains("restore PI_CODING_AGENT_SESSION_DIR to the absolute path")
            && !hint.contains("added after"),
        "{case}: {error:?}"
    );
}

#[tokio::test]
async fn pi_package_session_dir_variable_removed_before_resume_is_named_in_the_refusal() {
    let bin = temp_dir("pi-unset-bin");
    let state = temp_dir("pi-unset-state");
    let cwd = temp_dir("pi-unset-cwd");
    let agents = temp_dir("pi-unset-agents");
    let config = temp_dir("pi-unset-config");
    let program = bin.join("pi-fixture.sh");
    write_executable(
        &program,
        "#!/bin/sh\nprintf '\\033[?2004h'\nwhile IFS= read -r line; do :; done\n",
    );
    let (archive, digest) = pi_archive_from_descriptor(pi_relocating_descriptor(&program));
    let archive_path = state.join("pi.tar.zst");
    std::fs::write(&archive_path, archive).expect("write fixture Pi archive");
    let config_home = config.join("pi");
    let store = config.join("pi-sessions");
    std::fs::create_dir(&config_home).expect("create Pi agent dir");
    std::fs::create_dir(&store).expect("create Pi session dir");
    // The settings name another directory; the variable wins at launch.
    std::fs::write(
        config_home.join("settings.json"),
        r#"{"sessionDir": "/elsewhere"}"#,
    )
    .expect("write settings naming another session dir");
    write_relocation_profiles(&agents, &digest, &config_home, &store);
    let socket = temp_socket("pi-unset-variable");
    let registry_config = SessionRegistryConfig {
        shell_command: support::hermetic_shell(),
        store_path: Some(state.join("metadata.jsonl")),
        agents_dir: Some(agents.to_path_buf()),
        plugins_dir: Some(state.join("plugins")),
        host_state_dir: Some(state.join("host-state")),
        ..SessionRegistryConfig::default()
    };
    let (shutdown, server, _worker_home) =
        spawn_server_with_config(&socket, "0.0.0", registry_config).await;
    let mut control = connect(&socket).await;
    install_pi_archive(&mut control, &archive_path, &digest).await;
    let session: SessionInfo = serde_json::from_value(ok_payload(
        new_pi_session(&mut control, "pi-store", &cwd).await,
    ))
    .expect("create Pi session with a session dir");
    write_flat_transcript(
        &store,
        session
            .native_session_id
            .as_deref()
            .expect("Pi gets an assigned ID"),
    );
    let request = |name: &str, method: &str, params: Value| Request::make(name, method, params);
    let id = serde_json::to_value(&session.id).expect("serialize session id");
    ok_payload(
        exchange(
            &mut control,
            &request("pi-unset-stop", method::SESSION_STOP, id.clone()),
        )
        .await,
    );
    // The profile loses the variable; the owner accepts the edited profile.
    std::fs::write(
        agents.join("pi-store.toml"),
        format!(
            "base = \"pi\"\npackage = \"acme.runtime.pi\"\ndigest = \"{digest}\"\n\
             [env]\nPI_CODING_AGENT_DIR = \"{}\"\n",
            config_home.display()
        ),
    )
    .expect("rewrite the profile without the variable");
    let resumed = exchange(
        &mut control,
        &request(
            "pi-unset-resume",
            method::SESSION_RESUME,
            serde_json::json!({ "session_id": session.id, "accept_profile_change": true }),
        ),
    )
    .await;
    ok_payload(
        exchange(
            &mut control,
            &request("pi-unset-remove", method::SESSION_REMOVE, id),
        )
        .await,
    );
    let _ = shutdown.send(());
    server.await.expect("Pi control server stops");

    assert_recovery_refused(
        &err_payload(resumed),
        "resume after the variable left the profile",
    );
}

#[tokio::test]
async fn claude_missing_transcript_refuses_before_a_new_worker_generation() {
    let mut rig = ClaudeRig::new("claude-missing-transcript").await;
    rig.report("startup", LAUNCH).await;
    let id = rig.session.id.clone();
    let stopped = rig.stop(&id).await;
    let argv_before = std::fs::read(&rig.argv_log).expect("initial launch argv");
    let response = rig.resume().await;
    let after = inspect_session(&mut rig.control, &id).await;
    let argv_after = std::fs::read(&rig.argv_log).expect("argv after recovery attempt");
    rig.finish(None).await;

    let Err(error) = response.into_result() else {
        panic!("missing transcript must refuse recovery");
    };
    assert_eq!(error.code, "agent_native_reference_missing");
    assert_eq!(after.runtime, stopped.runtime);
    assert_eq!(argv_after, argv_before, "missing transcript cannot launch");
}

#[tokio::test]
async fn claude_symlinked_transcript_refuses_resume_before_launch() {
    let mut rig = ClaudeRig::new("claude-symlinked-transcript").await;
    let project = rig.config_home.join("projects/fixture");
    std::fs::create_dir_all(&project).expect("create fixture transcript directory");
    let outside = rig.config_home.join("other-conversation.jsonl");
    std::fs::write(&outside, "{}\n").expect("write decoy transcript");
    std::os::unix::fs::symlink(&outside, project.join(format!("{LAUNCH}.jsonl")))
        .expect("link decoy transcript");
    rig.report("startup", LAUNCH).await;
    let unverified = inspect_session(&mut rig.control, &rig.session.id).await;
    assert_eq!(unverified.native_last_activity_at, None);
    let id = rig.session.id.clone();
    let stopped = rig.stop(&id).await;
    let argv_before = std::fs::read(&rig.argv_log).expect("initial launch argv");
    let response = rig.resume().await;
    let after = inspect_session(&mut rig.control, &id).await;
    let argv_after = std::fs::read(&rig.argv_log).expect("argv after recovery attempt");
    rig.finish(None).await;

    let Err(error) = response.into_result() else {
        panic!("symlinked transcript must refuse recovery");
    };
    assert_eq!(error.code, "agent_native_reference_missing");
    assert_eq!(after.runtime, stopped.runtime);
    assert_eq!(argv_after, argv_before, "symlink cannot launch recovery");
}

impl ClaudeRig {
    /// Rewrites the completed generation journal's native-reference claim into
    /// a newer conversation switch of the session's launch process that the
    /// durable record has not imported.
    ///
    /// A healthy worker journals only launch-verified claims, and a live
    /// daemon imports verified ones, so a newer switch claim that persists in
    /// the journal while the record keeps the older target is not producible
    /// through the hook path alone: recovery must refuse the state the issue
    /// observed across daemon lateness and lost resumes.
    ///
    /// The claim keeps the provider, reference kind and process identity of
    /// the journaled startup report, so it reads as journal-shaped evidence;
    /// only its sequence is moved past every accepted report and its
    /// conversation is switched.
    ///
    /// hermetic-allowed: #421 journal evidence is private to the session's
    /// real worker state root inside this fixture.
    fn rejournal_newer_switch(&mut self, reference: &str) {
        let journal = self.journal_path();
        let raw = std::fs::read(&journal).expect("read the terminal worker journal");
        let mut value: serde_json::Value =
            serde_json::from_slice(&raw).expect("the journal the worker wrote is valid JSON");
        let claim = value
            .get_mut("native_reference_claim")
            .and_then(serde_json::Value::as_object_mut)
            .expect("the verified startup report is journaled as a native reference");
        assert!(
            claim.get("sequence").is_some_and(|sequence| {
                sequence
                    .as_u64()
                    .is_some_and(|sequence| sequence < u64::MAX)
            }),
            "the startup report places the switch after the accepted ordering: {claim:?}"
        );
        claim.insert("sequence".into(), serde_json::json!(u64::MAX));
        claim.insert("native_reference".into(), serde_json::json!(reference));
        std::fs::write(
            &journal,
            serde_json::to_vec(&value).expect("journal serializes"),
        )
        .expect("write the journal with the newer switch claim");
        // Keep the journal file owner-private as the trusted reader requires.
        std::fs::set_permissions(
            &journal,
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o600),
        )
        .expect("restore journal permissions");
    }
}

#[tokio::test]
async fn claude_newer_unverified_switch_claim_must_not_resume_the_older_verified_target() {
    let mut rig = ClaudeRig::new("claude-unverified-switch").await;
    rig.transcript(LAUNCH);
    rig.report("startup", LAUNCH).await;
    let id = rig.session.id.clone();
    let stopped = rig.stop(&id).await;
    let argv_before = std::fs::read(&rig.argv_log).expect("initial launch argv");
    rig.rejournal_newer_switch(SELECTED);
    let response = rig.resume().await;
    let after = inspect_session(&mut rig.control, &id).await;
    let argv_after = std::fs::read(&rig.argv_log).expect("argv after recovery attempt");
    rig.finish(None).await;

    let Err(error) = response.into_result() else {
        panic!("a newer unverified switch claim must refuse recovery");
    };
    assert_eq!(error.code, "native_identity_uncertain");
    assert_eq!(
        after
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.worker_instance_id.as_deref()),
        stopped
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.worker_instance_id.as_deref()),
        "the refusal must not create a new worker generation"
    );
    assert_eq!(
        argv_after, argv_before,
        "recovery must not relaunch into the older verified target or into the switch"
    );
}

async fn assert_unavailable_journal_refuses_recovery(
    tag: &str,
    rewrite: impl FnOnce(&[u8]) -> Vec<u8>,
) {
    let mut rig = ClaudeRig::new(tag).await;
    rig.transcript(LAUNCH);
    rig.report("startup", LAUNCH).await;
    let id = rig.session.id.clone();
    let stopped = rig.stop(&id).await;
    let journal = rig.journal_path();
    let original = std::fs::read(&journal).expect("read exact worker generation journal");
    std::fs::write(&journal, rewrite(&original)).expect("rewrite worker journal evidence");
    let argv_before = std::fs::read(&rig.argv_log).expect("initial launch argv");

    let resume = rig.resume().await;
    let after = inspect_session(&mut rig.control, &id).await;
    let argv_after = std::fs::read(&rig.argv_log).expect("argv after refused recovery");
    std::fs::write(&journal, original).expect("restore worker journal for cleanup");
    let sessions = listed_sessions(&mut rig.control).await;
    rig.finish(None).await;

    let Err(error) = resume.into_result() else {
        panic!("unavailable generation evidence must refuse resume");
    };
    assert_eq!(error.code, "native_identity_evidence_unavailable");
    assert!(error.recover.is_some(), "recovery must offer a retry hint");
    assert_eq!(sessions.len(), 1, "refused resume cannot register a child");
    assert_eq!(
        after.runtime, stopped.runtime,
        "resume cannot mint a generation"
    );
    assert_eq!(
        argv_after, argv_before,
        "neither request can launch an agent"
    );
}

#[tokio::test]
async fn claude_corrupt_exact_generation_journal_refuses_resume() {
    Box::pin(assert_unavailable_journal_refuses_recovery(
        "claude-corrupt-recovery-journal",
        |_original| b"{ invalid journal".to_vec(),
    ))
    .await;
}

#[tokio::test]
async fn claude_mismatched_generation_instance_refuses_resume() {
    Box::pin(assert_unavailable_journal_refuses_recovery(
        "claude-mismatched-recovery-journal",
        |original| {
            let mut journal: serde_json::Value =
                serde_json::from_slice(original).expect("real worker journal decodes");
            journal["runtime_id"] = serde_json::json!("different-worker-instance");
            serde_json::to_vec(&journal).expect("mismatched journal serializes")
        },
    ))
    .await;
}

#[tokio::test]
async fn claude_mismatched_durable_worker_refuses_resume() {
    let mut rig = ClaudeRig::new("claude-mismatched-durable-worker").await;
    rig.transcript(LAUNCH);
    rig.report("startup", LAUNCH).await;
    let id = rig.session.id.clone();
    let stopped = rig.stop(&id).await;
    let original_worker = stopped
        .runtime
        .as_ref()
        .and_then(|runtime| runtime.worker_id.as_deref())
        .expect("stopped runtime names its worker")
        .to_owned();
    rig.rewrite_durable_worker_id(&original_worker, "different-worker");
    let argv_before = std::fs::read(&rig.argv_log).expect("initial launch argv");

    let resume = rig.resume().await;
    let after = inspect_session(&mut rig.control, &id).await;
    let argv_after = std::fs::read(&rig.argv_log).expect("argv after refused recovery");
    if !resume.is_ok() {
        rig.rewrite_durable_worker_id("different-worker", &original_worker);
    }
    let sessions = listed_sessions(&mut rig.control).await;
    rig.finish(None).await;

    let Err(error) = resume.into_result() else {
        panic!("mismatched durable worker must refuse resume");
    };
    assert_eq!(error.code, "native_identity_evidence_unavailable");
    assert_eq!(sessions.len(), 1, "refused resume cannot register a child");
    assert_eq!(
        after.runtime, stopped.runtime,
        "resume cannot mint a generation"
    );
    assert_eq!(
        argv_after, argv_before,
        "neither request can launch an agent"
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "the scenario is one sequence: install, create, stop, move the store, judge, resume"
)]
async fn pi_package_relocated_store_is_judged_would_lose_as_resume_refuses_it() {
    let bin = temp_dir("pi-judged-bin");
    let state = temp_dir("pi-judged-state");
    let cwd = temp_dir("pi-judged-cwd");
    let agents = temp_dir("pi-judged-agents");
    let config = temp_dir("pi-judged-config");
    let program = bin.join("pi-fixture.sh");
    write_executable(
        &program,
        "#!/bin/sh\nprintf '\\033[?2004h'\nwhile IFS= read -r line; do :; done\n",
    );
    let (archive, digest) = pi_archive_from_descriptor(pi_relocating_descriptor(&program));
    let archive_path = state.join("pi.tar.zst");
    std::fs::write(&archive_path, archive).expect("write fixture Pi archive");
    let config_home = config.join("pi");
    std::fs::create_dir(&config_home).expect("create Pi agent dir");
    std::fs::write(
        agents.join("pi-plain.toml"),
        format!(
            "base = \"pi\"\npackage = \"acme.runtime.pi\"\ndigest = \"{digest}\"\n\
             [env]\nPI_CODING_AGENT_DIR = \"{}\"\n",
            config_home.display()
        ),
    )
    .expect("write pinned Pi profile");
    let socket = temp_socket("pi-judged-store");
    let registry_config = SessionRegistryConfig {
        shell_command: support::hermetic_shell(),
        store_path: Some(state.join("metadata.jsonl")),
        agents_dir: Some(agents.to_path_buf()),
        plugins_dir: Some(state.join("plugins")),
        host_state_dir: Some(state.join("host-state")),
        ..SessionRegistryConfig::default()
    };
    let (shutdown, server, _worker_home) =
        spawn_server_with_config(&socket, "0.0.0", registry_config).await;
    let mut control = connect(&socket).await;
    install_pi_archive(&mut control, &archive_path, &digest).await;
    let session: SessionInfo = serde_json::from_value(ok_payload(
        new_pi_session(&mut control, "pi-plain", &cwd).await,
    ))
    .expect("create Pi session in the default store");
    let project = config_home.join("sessions/--project--");
    std::fs::create_dir_all(&project).expect("create the default store");
    std::fs::write(
        project.join(format!(
            "2026-10-12T00-00-00-000Z_{}.jsonl",
            session
                .native_session_id
                .as_deref()
                .expect("Pi gets an assigned ID")
        )),
        "{}\n",
    )
    .expect("write Pi transcript");
    let id = serde_json::to_value(&session.id).expect("serialize session id");
    ok_payload(
        exchange(
            &mut control,
            &Request::make("pi-judged-stop", method::SESSION_STOP, id.clone()),
        )
        .await,
    );
    // The project moves the store after the session stopped; the profile is unchanged.
    std::fs::create_dir(cwd.join(".pi")).expect("create project settings dir");
    std::fs::write(
        cwd.join(".pi/settings.json"),
        r#"{"sessionDir": "/elsewhere"}"#,
    )
    .expect("write project settings");
    let report = pohunek_daemon::session::upgrade_preflight::run_with(
        &pohunek_daemon::session::upgrade_preflight::PreflightInputs {
            store_path: state.join("metadata.jsonl"),
            worker_state_root: state.join("no-workers"),
            plugins_dir: state.join("plugins"),
        },
        &pohunek_daemon::session::upgrade_preflight::PreflightOptions {
            probe_budget: pohunek_service_config::preflight::PROBE_BUDGET,
            probe_clock: pohunek_daemon::capabilities::ProbeClock::default(),
            entry: std::time::Instant::now(),
            release: None,
            profiles_dir: Some(agents.to_path_buf()),
            host_state_dir: Some(state.join("host-state")),
            launch: Ok(pohunek_daemon::runtime::LaunchEnvironment::subprocess_default()),
        },
        &pohunek_daemon::procwatch::HostInspector::new(),
    );
    let resumed = exchange(
        &mut control,
        &Request::make(
            "pi-judged-resume",
            method::SESSION_RESUME,
            serde_json::json!({ "session_id": session.id }),
        ),
    )
    .await;
    let _ = shutdown.send(());
    server.await.expect("Pi control server stops");

    let judged = report
        .stopped_sessions
        .iter()
        .find(|verdict| verdict.session_id == session.id.0)
        .expect("the stopped session is judged");
    let refusal = err_payload(resumed);
    assert_eq!(
        judged.verdict,
        pohunek_service_config::preflight::Verdict::WouldLoseRecovery
    );
    assert_eq!(judged.code, "agent_native_store_relocated", "{judged:?}");
    assert_eq!(judged.code, refusal.code, "{refusal:?}");
}

/// A hook-admitted `approval_required` attention record for `session`, shaped
/// like the handler harness `attention_for`: provider `claude` with the
/// session's `attention:<id>` dedupe key, so the create takes the coordinator
/// debounce path.
fn attention_params(session: &SessionId, seq: u32) -> NotificationCreateParams {
    NotificationCreateParams {
        source: NotificationSource {
            provider: "claude".to_owned(),
            provider_event: "Notification.permission_prompt".to_owned(),
            host_local_source_id: format!("claude-approval-{session}-{seq}", session = session.0),
        },
        kind: NotificationKind::ApprovalRequired,
        severity: NotificationSeverity::ActionRequired,
        title: "Approval required".to_owned(),
        body: "Claude is waiting for approval.".to_owned(),
        metadata: BTreeMap::from([
            ("provider".to_owned(), "claude".to_owned()),
            (
                "provider_event".to_owned(),
                "Notification.permission_prompt".to_owned(),
            ),
        ]),
        session_id: Some(session.clone()),
        agent_kind: None,
        source_id: Some(format!(
            "claude:{session}:approval:{seq}",
            session = session.0
        )),
        dedupe_key: Some(format!("attention:{session}", session = session.0)),
        project_id: None,
        retryable_admission: false,
    }
}

/// Take a `session.wait_turn` cursor at the current end of the journal: a 1 ms
/// wait always times out and returns its cursor, so a later wait with `after`
/// set to it observes events recorded after this point even when the flush
/// ran before the later wait was registered.
async fn flush_cursor(
    control: &mut Framed<UnixStream, LinesCodec>,
    session: &SessionId,
    tag: &str,
) -> String {
    let request = Request::make(
        tag,
        method::SESSION_WAIT_TURN,
        serde_json::json!({
            "session_ids": [session],
            "until": ["turn_completed"],
            "timeout_ms": 1,
        }),
    );
    let timed_out: Value = serde_json::from_value(ok_payload(
        pohunek_test_support::wait::guard("take a wait_turn cursor", exchange(control, &request))
            .await,
    ))
    .expect("the 1 ms wait times out with a cursor");
    assert_eq!(timed_out["reason"], "timeout");
    timed_out["cursor"]
        .as_str()
        .expect("the timeout carries a cursor")
        .to_owned()
}

/// Wait until the coordinator flushes `session`'s debounced attention: the
/// turn signal the flush journals fires a `session.wait_turn` on the
/// attention kind, with no inbox record when the session is isolated. A
/// sibling without a flagged ancestor commits a record instead, with the
/// same event. `until` selects which side this wait observes. `after` is a
/// cursor taken before the matching create, so the wait returns the flush
/// event even when the flush recorded it before this wait was registered.
async fn wait_for_attention_flush(
    control: &mut Framed<UnixStream, LinesCodec>,
    session: &SessionId,
    until: &str,
    seq: u32,
    isolated: bool,
    after: &str,
) {
    let request = Request::make(
        &format!("isolation-flush-{seq}"),
        method::SESSION_WAIT_TURN,
        serde_json::json!({
            "session_ids": [session],
            "until": [until],
            "after": after,
        }),
    );
    let done: Value = serde_json::from_value(ok_payload(
        pohunek_test_support::wait::guard(
            "the attention flush to journal the child's turn",
            exchange(control, &request),
        )
        .await,
    ))
    .expect("the flush journals a turn for the attention");
    assert_eq!(done["reason"], "event");
    assert_eq!(done["event"]["kind"], until);
    if isolated {
        assert!(
            done["event"].get("notification_id").is_none(),
            "the withheld record names no inbox record: {:?}",
            done["event"]
        );
    } else {
        assert!(
            done["event"].get("notification_id").is_some(),
            "the control record names its inbox record: {:?}",
            done["event"]
        );
    }
}

/// An unflagged session's attention commits an inbox record: the positive
/// control that proves the coordinator still commits non-isolated attention
/// (run after resume only). The sibling's own `wait_turn` event proves its
/// flush; like the child's, the wait carries a cursor taken before the
/// create so a flush that ran early still resolves it.
async fn assert_control_attention_surfaced(
    control: &mut Framed<UnixStream, LinesCodec>,
    sibling: &SessionId,
) {
    let cursor = flush_cursor(control, sibling, "isolation-cursor-sibling-1").await;
    create_notification(control, attention_params(sibling, 1)).await;
    wait_for_attention_flush(control, sibling, "approval_required", 1, false, &cursor).await;
    let inbox = list_notifications(control, NotificationListParams::default()).await;
    assert_eq!(
        inbox.notifications.len(),
        1,
        "the unflagged sibling's attention reaches the inbox: {:?}",
        inbox.notifications
    );
    assert_eq!(inbox.notifications[0].session_id.as_ref(), Some(sibling));
}

/// A flagged parent still isolates its child after a real `session.resume`
/// (#2166 I6): the flag survives stop and resume, the child's attention stays
/// withheld, and `session.list` still reports the child as isolated by the
/// parent. Each flush is observed through that session's own `session.wait_turn`
/// event, never sleeps: the cursor is taken before each create, so a flush
/// that ran before the wait was registered still resolves it. The unflagged
/// sibling below runs after resume only and shows the coordinator still
/// commits non-isolated attention.
#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "The resume scenario keeps create, flag-survival, control and re-check assertions in one auditable flow."
)]
async fn a_flagged_parent_still_isolates_its_child_after_session_resume() {
    let mut rig = ClaudeRig::new("claude-isolation-resume").await;
    let mut params = session_params_in(rig.cwd.to_path_buf());
    "claude-fixture".clone_into(&mut params.agent);
    params.metadata = BTreeMap::from([(
        protocol::ATTENTION_CHILDREN_METADATA_KEY.to_owned(),
        protocol::ATTENTION_CHILDREN_ISOLATE.to_owned(),
    )]);
    let parent: SessionInfo = serde_json::from_value(ok_payload(
        create_session_with_params(&mut rig.control, params).await,
    ))
    .expect("create the flagged parent");
    rig.additional_sessions.push(parent.id.clone());
    rig.transcript(LAUNCH);
    rig.report_for(&parent.id, "startup", LAUNCH).await;

    let mut child_params = session_params_in(rig.cwd.to_path_buf());
    "claude-fixture".clone_into(&mut child_params.agent);
    let child_request = Request::make(
        "claude-isolation-child-new",
        method::SESSION_NEW,
        serde_json::to_value(child_params).expect("serialize child params"),
    )
    .with_origin(
        Some(parent.id.clone()),
        Some(SOURCE_SPAWNER_DAEMON.to_owned()),
    )
    .expect("valid child origin pair");
    let child: SessionInfo =
        serde_json::from_value(ok_payload(exchange(&mut rig.control, &child_request).await))
            .expect("create the child of the flagged parent");
    rig.additional_sessions.push(child.id.clone());

    // A sibling under no flagged ancestor: its attention commits after
    // resume, the positive control showing the coordinator still commits
    // non-isolated attention.
    let mut sibling_params = session_params_in(rig.cwd.to_path_buf());
    "claude-fixture".clone_into(&mut sibling_params.agent);
    let sibling: SessionInfo = serde_json::from_value(ok_payload(
        create_session_with_params(&mut rig.control, sibling_params).await,
    ))
    .expect("create the unflagged control sibling");
    rig.additional_sessions.push(sibling.id.clone());

    // The child's own wait_turn event proves its flush; the cursor is taken
    // before the create so an early flush still resolves the wait.
    let cursor = flush_cursor(&mut rig.control, &child.id, "isolation-cursor-child-1").await;
    create_notification(&mut rig.control, attention_params(&child.id, 1)).await;
    wait_for_attention_flush(
        &mut rig.control,
        &child.id,
        "approval_required",
        1,
        true,
        &cursor,
    )
    .await;
    let inbox = list_notifications(&mut rig.control, NotificationListParams::default()).await;
    assert!(
        inbox.notifications.is_empty(),
        "the isolated child's attention is withheld: {:?}",
        inbox.notifications
    );
    let listed = listed_sessions(&mut rig.control).await;
    let row = listed
        .iter()
        .find(|session| session.id == child.id)
        .expect("the isolated child is listed");
    assert_eq!(
        row.attention_isolated_by.as_ref(),
        Some(&parent.id),
        "the child is isolated by its flagged parent"
    );

    rig.stop(&parent.id).await;
    ok_payload(rig.resume_session(&parent.id).await);
    let resumed = inspect_session(&mut rig.control, &parent.id).await;
    assert_eq!(
        resumed
            .metadata
            .get(protocol::ATTENTION_CHILDREN_METADATA_KEY),
        Some(&protocol::ATTENTION_CHILDREN_ISOLATE.to_owned()),
        "the flag survives stop and resume"
    );

    // The sibling commits its own record after resume; then the child's own
    // wait_turn event proves the second flush, so the child's empty inbox
    // means withheld, not slow.
    assert_control_attention_surfaced(&mut rig.control, &sibling.id).await;
    let cursor = flush_cursor(&mut rig.control, &child.id, "isolation-cursor-child-2").await;
    create_notification(&mut rig.control, attention_params(&child.id, 2)).await;
    wait_for_attention_flush(
        &mut rig.control,
        &child.id,
        "approval_required",
        2,
        true,
        &cursor,
    )
    .await;
    let inbox = list_notifications(&mut rig.control, NotificationListParams::default()).await;
    assert_eq!(
        inbox.notifications.len(),
        1,
        "only the control sibling's attention is listed: {:?}",
        inbox.notifications
    );
    assert_eq!(
        inbox.notifications[0].session_id.as_ref(),
        Some(&sibling.id)
    );
    let listed = listed_sessions(&mut rig.control).await;
    let row = listed
        .iter()
        .find(|session| session.id == child.id)
        .expect("the isolated child is still listed");
    assert_eq!(
        row.attention_isolated_by.as_ref(),
        Some(&parent.id),
        "the child is still isolated by its resumed parent"
    );
    rig.finish(None).await;
}
