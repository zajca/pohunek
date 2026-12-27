//! Version-probe, wrapper-profile, mise-shim, and multicall-link tests for
//! the official Codex runtime package (moved out of `codex_package.rs` for the
//! file-size ratchet, #2702).

use super::*;

/// Writes an executable `codex` into a directory of its own below `root` that
/// answers `--version` with `banner` and otherwise idles, and returns its path.
pub(super) fn write_fake_codex(root: &Path, directory: &str, banner: &str) -> PathBuf {
    write_fake_codex_exiting(root, directory, banner, 0)
}

/// [`write_fake_codex`] whose `--version` exits with `status`.
fn write_fake_codex_exiting(root: &Path, directory: &str, banner: &str, status: u8) -> PathBuf {
    let path = root.join(directory).join("codex");
    fs::create_dir_all(root.join(directory)).expect("create the fake codex directory");
    write_executable(
        &path,
        format!("#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then\n  echo '{banner}'\n  exit {status}\nfi\nexec sleep 600\n"),
    )
    .expect("write the fake codex");
    path
}

/// How the version check must classify a fake `codex`.
#[derive(Debug, Clone)]
enum ProbeVerdict {
    /// The banner names this version, outside the locked supported range.
    OutOfRange(&'static str),
    /// The banner names a pre-release of the locked minimum release: it sorts
    /// below the minimum, although the release it leads to is supported.
    PrereleaseBelowMin(String),
    /// The banner is not the declared `codex-cli {version}` line.
    Unparseable,
    /// The probe itself fails.
    Failed,
}

impl ProbeVerdict {
    /// The fragments the launch refusal message and the doctor detail must
    /// hold, from the compatibility lock's supported range.
    fn expected(&self) -> Vec<String> {
        let lock = read_lock();
        let min = lock["supported"]["min"].as_str().expect("lock min");
        let range = format!(
            "[{}, {})",
            min,
            lock["supported"]["below"].as_str().expect("lock below")
        );
        match self {
            Self::OutOfRange(version) => vec![format!("reports version {version}"), range],
            Self::PrereleaseBelowMin(version) => vec![
                format!("reports version {version}"),
                format!("a pre-release of {min}"),
                format!("supported minimum {min}"),
            ],
            Self::Unparseable => vec!["does not match its runtime's declared format".to_owned()],
            Self::Failed => vec![],
        }
    }
}

/// The version probe the package declares decides every launch of `codex`, on
/// the executable the profile names: only the supported release starts. A
/// refused launch and `pohunek doctor` name the parsed release and the
/// supported range, or that the output did not parse, and never echo the
/// banner itself.
#[tokio::test]
#[allow(clippy::too_many_lines, reason = "one exhaustive launch matrix")]
async fn the_package_version_probe_refuses_an_unsupported_codex_and_starts_the_supported_one() {
    let fixture = Fixture::start().await;
    let root = fixture.harness.env.root().to_path_buf();
    let release = locked_release();
    let unsupported = [
        (
            "codex-cli 0.159.9".to_owned(),
            0,
            ProbeVerdict::OutOfRange("0.159.9"),
        ),
        // A different major than `min` (0) is refused (#2917); 1.0.0 is a
        // different major than `min` too, so it stays refused here.
        (
            "codex-cli 1.0.0".to_owned(),
            0,
            ProbeVerdict::OutOfRange("1.0.0"),
        ),
        (
            "codex-cli 2.0.0".to_owned(),
            0,
            ProbeVerdict::OutOfRange("2.0.0"),
        ),
        // The whole pre-release line of the first unsupported release is
        // outside the range, because the release it leads to is (#2674).
        (
            "codex-cli 1.0.0-alpha.1".to_owned(),
            0,
            ProbeVerdict::OutOfRange("1.0.0-alpha.1"),
        ),
        // A pre-release of the minimum release sorts below it: the refusal says
        // the suffix alone decides it, not a broken wrapper (#2674).
        (
            format!("codex-cli {release}-alpha.1"),
            0,
            ProbeVerdict::PrereleaseBelowMin(format!("{release}-alpha.1")),
        ),
        (
            format!("codex-cli {release}-"),
            0,
            ProbeVerdict::Unparseable,
        ),
        (format!("codex {release}"), 0, ProbeVerdict::Unparseable),
        ("unreadable".to_owned(), 0, ProbeVerdict::Unparseable),
        (format!("codex-cli {release}"), 3, ProbeVerdict::Failed),
    ];
    for (index, (banner, status, verdict)) in unsupported.iter().enumerate() {
        let profile = format!("fake-unsupported-{index}");
        let program = write_fake_codex_exiting(&root, &profile, banner, *status);
        fixture.write_profile(&profile, Some(&program));

        let entry = fixture.inventory_entry(&profile).await;
        assert_eq!(entry["supported"], false, "{banner:?}: {entry}");
        let (code, refused) = fixture.launch(&profile, "refused").await;
        assert_eq!(code, 1, "{banner:?}: {refused}");
        assert_eq!(
            refused["err"]["code"], "agent_runtime_unsupported",
            "{banner:?}: {refused}"
        );
        let message = refused["err"]["msg"].as_str().expect("refusal message");
        if matches!(verdict, ProbeVerdict::Failed) {
            assert!(
                message.starts_with(
                    "the selected agent executable did not pass this daemon's version check"
                ),
                "{refused}"
            );
            assert!(refused["err"]["recover"].is_null(), "{refused}");
        } else {
            for fragment in verdict.expected() {
                assert!(message.contains(&fragment), "{fragment:?}: {refused}");
            }
            let recover = refused["err"]["recover"]
                .as_str()
                .unwrap_or_else(|| panic!("the refusal carries a recover hint: {refused}"));
            if matches!(verdict, ProbeVerdict::PrereleaseBelowMin(_)) {
                assert!(
                    !recover.contains("wrapper"),
                    "a pre-release refusal is not a wrapper problem: {refused}"
                );
            }
        }
        if matches!(verdict, ProbeVerdict::Unparseable) {
            assert!(!refused.to_string().contains(banner.as_str()), "{refused}");
        }
    }

    let doctor = fixture.harness.run(&["doctor", "--json"]).await;
    let doctor: Value = serde_json::from_slice(&doctor.stdout).expect("doctor JSON");
    for (index, (banner, _, verdict)) in unsupported.iter().enumerate() {
        let name = format!("agent_profile_fake-unsupported-{index}");
        let check = doctor["ok"]["checks"]
            .as_array()
            .expect("doctor checks")
            .iter()
            .find(|check| check["name"] == name.as_str())
            .unwrap_or_else(|| panic!("doctor reports {name}: {doctor}"));
        assert_eq!(check["status"], "fail", "{check}");
        let detail = check["detail"].as_str().expect("doctor detail");
        if matches!(verdict, ProbeVerdict::Failed) {
            assert!(detail.contains("version probe failed"), "{check}");
        } else {
            for fragment in verdict.expected() {
                assert!(detail.contains(&fragment), "{fragment:?}: {check}");
            }
        }
        if matches!(verdict, ProbeVerdict::PrereleaseBelowMin(_)) {
            assert!(
                !detail.contains("wrapper"),
                "a pre-release detail is not a wrapper problem: {check}"
            );
        }
        if matches!(verdict, ProbeVerdict::Unparseable) {
            assert!(!detail.contains(banner.as_str()), "{check}");
        }
    }

    // The locked release and a later 0.x release, the one a host's Codex
    // auto-update installed (`codex-cli 0.166.1`), both launch, and so does the
    // build channel the ChatGPT desktop app bundles, which reports a pre-release
    // of a later release (`codex-cli 0.171.0-alpha.13.2`, #2674).
    for (index, version) in [release.as_str(), "0.166.1", "0.171.0-alpha.13.2"]
        .into_iter()
        .enumerate()
    {
        let profile = format!("fake-supported-{index}");
        let program = write_fake_codex(&root, &profile, &format!("codex-cli {version}"));
        fixture.write_profile(&profile, Some(&program));
        let entry = fixture.inventory_entry(&profile).await;
        assert_eq!(entry["supported"], true, "{entry}");
        assert_eq!(entry["version"], version, "{entry}");
        let (code, launched) = fixture.launch(&profile, "accepted").await;
        assert_eq!(code, 0, "{launched}");
        let id = launched["ok"]["id"]
            .as_str()
            .expect("session id")
            .to_owned();
        assert_eq!(launched["ok"]["agent_base"], "codex");
        fixture.stop(&id).await;
    }
    fixture.finish().await;
}

/// The recovery guidance a refused wrapper profile must carry (issue #1196):
/// the probe runs the program with only the package's probe arguments, so a
/// wrapper `program` must answer them itself, without the profile's fixed
/// arguments. Launch refusals and doctor details for unparseable and failed
/// probes carry it; raw probe output never appears.
#[cfg(target_os = "linux")]
fn assert_wrapper_guidance(text: &str, context: &str) {
    for fragment in [
        "wrapper",
        "version-probe arguments",
        "profile's fixed arguments",
    ] {
        assert!(
            text.contains(fragment),
            "{context} must tell the operator {fragment:?}: {text:?}"
        );
    }
}

/// Where the wrapper script named `directory` logs its invocations, one
/// space-joined argv per line.
#[cfg(target_os = "linux")]
fn wrapper_argv_log(root: &Path, directory: &str) -> PathBuf {
    root.join(format!("wrapper-{directory}.log"))
}

/// Writes the fake Codex a wrapper delegates to: a script whose interpreter
/// is a copy of `/bin/sh` named for the provider (the worker admits the
/// process as the launch process of a hook claim by its executable name),
/// which logs its argv, answers `--version` with `banner`, reports
/// `reference` through the real hook endpoint of its worker when launched,
/// and then idles.
#[cfg(target_os = "linux")]
fn write_wrapper_agent(root: &Path, directory: &str, banner: &str, reference: &str) -> PathBuf {
    let interpreter = root.join("fake-codex-sh");
    if !interpreter.exists() {
        copy_shell_image("/bin/sh", &interpreter)
            .expect("copy the shell image for the fake agent interpreter");
    }
    let reporter = write_identity_reporter(root);
    let path = root.join(directory).join("codex");
    fs::create_dir_all(path.parent().expect("the fake agent directory"))
        .expect("create the fake agent directory");
    write_executable(
        &path,
        format!(
            "#!{interpreter}\nprintf '%s\\n' \"$*\" >> '{agent_log}'\nif [ \"$1\" = \"--version\" ]; then\n  echo '{banner}'\n  exit 0\nfi\npython3 '{reporter}' '{reference}' '{report_log}'\nwhile :; do sleep 600; done\n",
            interpreter = path_str(&interpreter),
            agent_log = root.join(format!("agent-{directory}.log")).display(),
            reporter = reporter.display(),
            report_log = root.join("hook-report.log").display(),
        ),
    )
    .expect("write the fake agent a wrapper delegates to");
    path
}

/// Writes the installed agent for the mise shim scenarios: the same shape
/// as [`write_wrapper_agent`], but its probe and launch lines also log
/// `HOME`, so the mise scenarios can assert the probe of the manager-named
/// executable ran in the daemon's private `pohunek-run-` sandbox and not
/// under the fixture HOME.
#[cfg(target_os = "linux")]
fn write_mise_agent(root: &Path, directory: &str, banner: &str, reference: &str) -> PathBuf {
    let interpreter = root.join("fake-codex-sh");
    if !interpreter.exists() {
        copy_shell_image("/bin/sh", &interpreter)
            .expect("copy the shell image for the fake agent interpreter");
    }
    let reporter = write_identity_reporter(root);
    let path = root.join(directory).join("codex");
    fs::create_dir_all(path.parent().expect("the fake agent directory"))
        .expect("create the fake agent directory");
    write_executable(
        &path,
        format!(
            "#!{interpreter}\nprintf '%s home=%s\\n' \"$*\" \"$HOME\" >> '{agent_log}'\nif [ \"$1\" = \"--version\" ]; then\n  echo '{banner}'\n  exit 0\nfi\npython3 '{reporter}' '{reference}' '{report_log}'\nwhile :; do sleep 600; done\n",
            interpreter = path_str(&interpreter),
            agent_log = root.join(format!("agent-{directory}.log")).display(),
            reporter = reporter.display(),
            report_log = root.join("hook-report.log").display(),
        ),
    )
    .expect("write the fake installed agent");
    path
}

/// Writes the Python script a fake agent runs to report a native reference
/// through the real hook endpoint of its worker: the claim names the parent
/// process (the launch process) and the reference, exactly as a provider
/// hook does, and appends the worker's reply to `hook-report.log`.
#[cfg(target_os = "linux")]
fn write_identity_reporter(root: &Path) -> PathBuf {
    let path = root.join("identity-reporter.py");
    fs::write(
        &path,
        r#"
import json, os, socket, sys, time
from datetime import datetime, timedelta, timezone

pid = os.getppid()
with open(f"/proc/{pid}/stat", encoding="ascii") as handle:
    start_identity = int(handle.read().rsplit(")", 1)[1].split()[19])
request = {
    "type": "identity_report",
    "runtime_id": os.environ["POHUNEK_WORKER_INSTANCE_ID"],
    "provider": "codex",
    "pid": pid,
    "start_identity": start_identity,
    "sequence": time.clock_gettime_ns(time.CLOCK_MONOTONIC),
    "expires_at": (datetime.now(timezone.utc) + timedelta(seconds=30))
    .isoformat()
    .replace("+00:00", "Z"),
    "reference_kind": "id",
    "native_reference": sys.argv[1],
}
client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
client.connect(os.environ["POHUNEK_WORKER_SOCKET_PATH"])
client.sendall((json.dumps(request) + "\n").encode())
received = b""
while b"\n" not in received:
    chunk = client.recv(4096)
    if not chunk:
        raise RuntimeError(f"worker closed the socket before a full response line: {received!r}")
    received += chunk
client.close()
reply = json.loads(received.split(b"\n", 1)[0])
with open(sys.argv[2], "a", encoding="utf-8") as handle:
    handle.write(json.dumps(reply) + "\n")
"#,
    )
    .expect("write the identity reporter");
    path
}

/// Writes a direnv-style dispatch wrapper for the agent `target`: with the
/// profile's fixed arguments `exec <dir> <target>` it dispatches the agent
/// the way `direnv exec` would. `answers_the_probe` selects the conforming
/// version branch; `false` writes the wrapper that answers the package's
/// probe with its own version instead, which the daemon cannot parse.
#[cfg(target_os = "linux")]
fn write_direnv_wrapper(
    root: &Path,
    directory: &str,
    target: &Path,
    answers_the_probe: bool,
) -> PathBuf {
    let version_branch = if answers_the_probe {
        format!("exec '{target}' --version", target = target.display())
    } else {
        "echo '2.38.2'\n  exit 0".to_owned()
    };
    let log = wrapper_argv_log(root, directory);
    let path = root.join(directory).join("wrapper");
    fs::create_dir_all(path.parent().expect("the wrapper directory"))
        .expect("create the wrapper directory");
    write_executable(
        &path,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{log}'\nif [ \"$1\" = \"--version\" ]; then\n  {version_branch}\nfi\nif [ \"$1\" = \"exec\" ] && [ \"$3\" = '{target}' ]; then\n  shift 3\n  exec '{target}' \"$@\"\nfi\necho 'unexpected dispatch arguments' >&2\nexit 64\n",
            log = log.display(),
            target = target.display(),
        ),
    )
    .expect("write the direnv-style wrapper");
    path
}

/// Writes a forwarding bridge for the agent `target`: with the profile's
/// fixed argument `<target>` it forwards every further argument to the
/// agent. `answers_the_probe` selects the conforming version branch;
/// `false` writes the bridge that treats the probe argument as the agent
/// path and fails the probe.
#[cfg(target_os = "linux")]
fn write_bridge_wrapper(
    root: &Path,
    directory: &str,
    target: &Path,
    answers_the_probe: bool,
) -> PathBuf {
    let version_branch = if answers_the_probe {
        format!(
            "if [ \"$1\" = \"--version\" ]; then\n  exec '{target}' --version\nfi\n",
            target = target.display()
        )
    } else {
        String::new()
    };
    let log = wrapper_argv_log(root, directory);
    let path = root.join(directory).join("wrapper");
    fs::create_dir_all(path.parent().expect("the wrapper directory"))
        .expect("create the wrapper directory");
    write_executable(
        &path,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{log}'\n{version_branch}target=$1\nshift\nexec \"$target\" \"$@\"\n",
            log = log.display(),
        ),
    )
    .expect("write the forwarding bridge");
    path
}

/// A wrapper profile (a `program` whose fixed arguments name the agent it
/// wraps) launches and resumes when the wrapper answers the package's
/// version probe itself: the probe runs the program with only the package's
/// probe arguments — never the fixed arguments or the profile environment —
/// the launch and the resume keep the fixed arguments, and the native
/// reference arrives through the real worker hook handshake.
#[cfg(target_os = "linux")]
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one integration scenario asserts the wrapper probe contract at the launch boundary"
)]
async fn a_conforming_wrapper_profile_launches_and_resumes_with_its_fixed_arguments() {
    let fixture = Fixture::start().await;
    let root = fixture.harness.env.root().to_path_buf();
    let cwd = fixture.harness.env.cwd().to_path_buf();
    let release = locked_release();

    let dispatch_agent = write_wrapper_agent(
        &root,
        "dispatch-agent",
        &format!("codex-cli {release}"),
        "wrapper-conversation-0",
    );
    let dispatch_wrapper = write_direnv_wrapper(&root, "dispatch-wrapper", &dispatch_agent, true);
    let bridge_agent = write_wrapper_agent(
        &root,
        "bridge-agent",
        &format!("codex-cli {release}"),
        "wrapper-conversation-1",
    );
    let bridge_wrapper = write_bridge_wrapper(&root, "bridge-wrapper", &bridge_agent, true);
    fixture.write_profile_with_args(
        "wrapper-dispatch-ok",
        Some(&dispatch_wrapper),
        &[
            "exec".to_owned(),
            cwd.display().to_string(),
            dispatch_agent.display().to_string(),
        ],
    );
    fixture.write_profile_with_args(
        "wrapper-bridge-ok",
        Some(&bridge_wrapper),
        &[bridge_agent.display().to_string()],
    );

    // The inventory probes the wrappers and reports the agent release.
    for profile in ["wrapper-dispatch-ok", "wrapper-bridge-ok"] {
        let entry = fixture.inventory_entry(profile).await;
        assert_eq!(entry["supported"], true, "{entry}");
        assert_eq!(entry["version"], release, "{entry}");
    }

    // Both wrappers launch.
    let mut sessions = Vec::new();
    for (profile, directory, agent, reference) in [
        (
            "wrapper-dispatch-ok",
            "dispatch-wrapper",
            &dispatch_agent,
            "wrapper-conversation-0",
        ),
        (
            "wrapper-bridge-ok",
            "bridge-wrapper",
            &bridge_agent,
            "wrapper-conversation-1",
        ),
    ] {
        let (code, launched) = fixture.launch(profile, "wrapper").await;
        assert_eq!(code, 0, "{launched}");
        let id = launched["ok"]["id"]
            .as_str()
            .expect("session id")
            .to_owned();
        sessions.push((directory, agent.display().to_string(), reference, id));
    }

    // The probe ran each wrapper with only the package's probe arguments,
    // and the launch kept the profile's fixed arguments. A returned launch is
    // not log readiness: the wrapper logs its argv only when the worker runs
    // it, which can trail the launch command, so wait for the exact launch
    // line and treat a missing or partially written log as pending.
    for (directory, launch_line) in [
        (
            "dispatch-wrapper",
            format!(
                "exec {} {} {NO_DAEMON}",
                cwd.display(),
                dispatch_agent.display()
            ),
        ),
        (
            "bridge-wrapper",
            format!("{} {NO_DAEMON}", bridge_agent.display()),
        ),
    ] {
        let log = wait_until("the wrapper's launch argv entry", || async {
            let log = fs::read_to_string(wrapper_argv_log(&root, directory)).ok()?;
            log.lines()
                .any(|line| line.starts_with(&launch_line))
                .then_some(log)
        })
        .await;
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(
            lines.first(),
            Some(&"--version"),
            "the probe passes only the package's probe arguments: {log}"
        );
        assert!(
            lines
                .iter()
                .all(|line| !line.contains("--version") || *line == "--version"),
            "no probe invocation carries the fixed arguments: {log}"
        );
        assert!(
            lines.iter().any(|line| line.starts_with(&launch_line)),
            "the launch kept the profile's fixed arguments: {log}"
        );
    }

    // The hook handshake reported each conversation, and the resume keeps
    // the fixed arguments and the reference intact.
    for (directory, agent, reference, id) in sessions {
        let reported = wait_until("the hook-reported native reference", || async {
            let (code, inspected) = fixture.harness.json(&["session", "inspect", &id]).await;
            assert_eq!(code, 0, "{inspected}");
            inspected["ok"]["native_session_id"]
                .is_string()
                .then(|| inspected["ok"].clone())
        })
        .await;
        assert_eq!(
            reported["native_session_id"], reference,
            "the wrapper's agent reported the conversation: {reported}"
        );
        fixture.stop(&id).await;
        let (code, resumed) = fixture.harness.json(&["session", "resume", &id]).await;
        assert_eq!(code, 0, "{resumed}");
        // The dispatch wrapper sees the fixed arguments ahead of the resume
        // arguments; the bridge sees the agent path ahead of them. A returned
        // resume and the reported reference are not log readiness: the wrapper
        // and the agent log their argv only when the worker runs them, which
        // can trail the resume command, so wait for the exact resume lines and
        // treat a missing or partially written log as pending.
        // The launch injects `-c hooks=...` between `--no-daemon` and the
        // native resume arguments.
        let resumed_prefix = match directory {
            "dispatch-wrapper" => format!("exec {} {agent} {NO_DAEMON} -c hooks=", cwd.display()),
            _ => format!("{agent} {NO_DAEMON} -c hooks="),
        };
        let resumed_suffix = format!(" resume {reference}");
        let resumed_line =
            |line: &str| line.starts_with(&resumed_prefix) && line.ends_with(&resumed_suffix);
        let log = wait_until("the wrapper's resume argv entry", || async {
            let log = fs::read_to_string(wrapper_argv_log(&root, directory)).ok()?;
            log.lines().any(resumed_line).then_some(log)
        })
        .await;
        assert!(
            log.lines().any(resumed_line),
            "the resume kept the fixed arguments and the reference: {log}"
        );
        let agent_directory = match directory {
            "dispatch-wrapper" => "dispatch-agent",
            _ => "bridge-agent",
        };
        let agent_resumed_prefix = format!("{NO_DAEMON} -c hooks=");
        let agent_resumed_line =
            |line: &str| line.starts_with(&agent_resumed_prefix) && line.ends_with(&resumed_suffix);
        let agent_log = wait_until("the agent's resume argv entry", || async {
            let log = fs::read_to_string(root.join(format!("agent-{agent_directory}.log"))).ok()?;
            log.lines().any(agent_resumed_line).then_some(log)
        })
        .await;
        assert!(
            agent_log.lines().any(agent_resumed_line),
            "the wrapper dispatched the resume to the agent: {agent_log}"
        );
        fixture.stop(&id).await;
    }

    // Doctor probes the wrappers through the same package and reports the
    // profiles ready.
    let doctor = fixture.harness.run(&["doctor", "--json"]).await;
    let doctor: Value = serde_json::from_slice(&doctor.stdout).expect("doctor JSON");
    for name in [
        "agent_profile_wrapper-dispatch-ok",
        "agent_profile_wrapper-bridge-ok",
    ] {
        let check = doctor["ok"]["checks"]
            .as_array()
            .expect("doctor checks")
            .iter()
            .find(|check| check["name"] == name)
            .unwrap_or_else(|| panic!("doctor reports {name}: {doctor}"));
        assert_eq!(check["status"], "ok", "{check}");
    }
    fixture.finish().await;
}

/// A wrapper profile whose program cannot answer the package's version probe
/// is refused at `session new` and at `session resume`, and `pohunek doctor`
/// fails its check, each naming the wrapper requirement in its recovery
/// guidance — the probe runs the program with only the package's probe
/// arguments, without the profile's fixed arguments — and never echoing the
/// raw output. A release outside the supported range stays a distinct
/// refusal without the wrapper guidance.
#[cfg(target_os = "linux")]
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one integration scenario asserts the refusals, the doctor details and the resume refusals of the wrapper probe contract"
)]
async fn a_wrapper_that_cannot_answer_the_version_probe_is_refused_with_wrapper_guidance() {
    let fixture = Fixture::start().await;
    let root = fixture.harness.env.root().to_path_buf();
    let cwd = fixture.harness.env.cwd().to_path_buf();
    let release = locked_release();

    let target = write_fake_codex(&root, "wrapper-target", &format!("codex-cli {release}"));
    let ahead = write_fake_codex(&root, "wrapper-ahead", "codex-cli 2.0.0");
    let banner = write_direnv_wrapper(&root, "banner", &target, false);
    let failing = write_bridge_wrapper(&root, "failing", &target, false);
    let ranging = write_direnv_wrapper(&root, "ranging", &ahead, true);
    fixture.write_profile_with_args(
        "wrapper-dispatch-banner",
        Some(&banner),
        &[
            "exec".to_owned(),
            cwd.display().to_string(),
            target.display().to_string(),
        ],
    );
    fixture.write_profile_with_args(
        "wrapper-bridge-nonzero",
        Some(&failing),
        &[target.display().to_string()],
    );
    fixture.write_profile_with_args(
        "wrapper-dispatch-range",
        Some(&ranging),
        &[
            "exec".to_owned(),
            cwd.display().to_string(),
            ahead.display().to_string(),
        ],
    );

    for (profile, verdict) in [
        ("wrapper-dispatch-banner", ProbeVerdict::Unparseable),
        ("wrapper-bridge-nonzero", ProbeVerdict::Failed),
        ("wrapper-dispatch-range", ProbeVerdict::OutOfRange("2.0.0")),
    ] {
        let entry = fixture.inventory_entry(profile).await;
        assert_eq!(entry["supported"], false, "{entry}");
        let (code, refused) = fixture.launch(profile, "refused").await;
        assert_eq!(code, 1, "{refused}");
        assert_eq!(
            refused["err"]["code"], "agent_runtime_unsupported",
            "{refused}"
        );
        let message = refused["err"]["msg"].as_str().expect("refusal message");
        for fragment in verdict.expected() {
            assert!(message.contains(&fragment), "{fragment:?}: {refused}");
        }
        let recover = refused["err"]["recover"].as_str().unwrap_or("");
        match verdict {
            ProbeVerdict::OutOfRange(_) => assert!(
                !recover.contains("wrapper"),
                "out of range keeps its own guidance: {refused}"
            ),
            ProbeVerdict::PrereleaseBelowMin(_) => {
                unreachable!("no wrapper dispatch reports a pre-release")
            }
            ProbeVerdict::Unparseable => assert_wrapper_guidance(recover, "the launch refusal"),
            ProbeVerdict::Failed => {
                assert!(refused["err"]["recover"].is_null(), "{refused}");
                assert_wrapper_guidance(message, "the failed launch refusal");
            }
        }
        if matches!(verdict, ProbeVerdict::Unparseable) {
            assert!(!refused.to_string().contains("2.38.2"), "{refused}");
        }
    }

    let doctor = fixture.harness.run(&["doctor", "--json"]).await;
    let doctor: Value = serde_json::from_slice(&doctor.stdout).expect("doctor JSON");
    for (name, verdict) in [
        (
            "agent_profile_wrapper-dispatch-banner",
            ProbeVerdict::Unparseable,
        ),
        ("agent_profile_wrapper-bridge-nonzero", ProbeVerdict::Failed),
        (
            "agent_profile_wrapper-dispatch-range",
            ProbeVerdict::OutOfRange("2.0.0"),
        ),
    ] {
        let check = doctor["ok"]["checks"]
            .as_array()
            .expect("doctor checks")
            .iter()
            .find(|check| check["name"] == name)
            .unwrap_or_else(|| panic!("doctor reports {name}: {doctor}"));
        assert_eq!(check["status"], "fail", "{check}");
        let detail = check["detail"].as_str().expect("doctor detail");
        for fragment in verdict.expected() {
            assert!(detail.contains(&fragment), "{fragment:?}: {check}");
        }
        match verdict {
            ProbeVerdict::OutOfRange(_) => assert!(
                !detail.contains("wrapper"),
                "out of range keeps its own detail: {check}"
            ),
            _ => assert_wrapper_guidance(detail, "the doctor detail"),
        }
        if matches!(verdict, ProbeVerdict::Unparseable) {
            assert!(!detail.contains("2.38.2"), "{check}");
        }
    }

    // A conforming wrapper launches and holds a native reference; once only
    // the wrapper's probe behavior changes, resume refuses with the same
    // guidance.
    let resume_agent = write_wrapper_agent(
        &root,
        "resume-agent",
        &format!("codex-cli {release}"),
        "wrapper-conversation-2",
    );
    let resume_wrapper = write_direnv_wrapper(&root, "resume-wrapper", &resume_agent, true);
    fixture.write_profile_with_args(
        "wrapper-dispatch-resume",
        Some(&resume_wrapper),
        &[
            "exec".to_owned(),
            cwd.display().to_string(),
            resume_agent.display().to_string(),
        ],
    );
    let (code, launched) = fixture.launch("wrapper-dispatch-resume", "resumable").await;
    assert_eq!(code, 0, "{launched}");
    let id = launched["ok"]["id"]
        .as_str()
        .expect("session id")
        .to_owned();
    let reported = wait_until("the hook-reported native reference", || async {
        let (code, inspected) = fixture.harness.json(&["session", "inspect", &id]).await;
        assert_eq!(code, 0, "{inspected}");
        inspected["ok"]["native_session_id"]
            .is_string()
            .then(|| inspected["ok"].clone())
    })
    .await;
    assert_eq!(
        reported["native_session_id"], "wrapper-conversation-2",
        "{reported}"
    );
    fixture.stop(&id).await;
    write_direnv_wrapper(&root, "resume-wrapper", &resume_agent, false);
    let (code, refused) = fixture.harness.json(&["session", "resume", &id]).await;
    assert_eq!(code, 1, "{refused}");
    assert_eq!(
        refused["err"]["code"], "agent_runtime_unsupported",
        "{refused}"
    );
    assert!(
        refused["err"]["msg"]
            .as_str()
            .expect("refusal message")
            .contains("does not match its runtime's declared format"),
        "{refused}"
    );
    assert_wrapper_guidance(
        refused["err"]["recover"].as_str().unwrap_or(""),
        "the resume refusal",
    );
    assert!(!refused.to_string().contains("2.38.2"), "{refused}");

    // The same for a forwarding bridge whose probe fails.
    let bridge_agent = write_wrapper_agent(
        &root,
        "resume-bridge-agent",
        &format!("codex-cli {release}"),
        "wrapper-conversation-3",
    );
    let bridge_wrapper = write_bridge_wrapper(&root, "resume-bridge", &bridge_agent, true);
    fixture.write_profile_with_args(
        "wrapper-bridge-resume",
        Some(&bridge_wrapper),
        &[bridge_agent.display().to_string()],
    );
    let (code, launched) = fixture.launch("wrapper-bridge-resume", "bridged").await;
    assert_eq!(code, 0, "{launched}");
    let id = launched["ok"]["id"]
        .as_str()
        .expect("session id")
        .to_owned();
    let reported = wait_until("the hook-reported native reference", || async {
        let (code, inspected) = fixture.harness.json(&["session", "inspect", &id]).await;
        assert_eq!(code, 0, "{inspected}");
        inspected["ok"]["native_session_id"]
            .is_string()
            .then(|| inspected["ok"].clone())
    })
    .await;
    assert_eq!(
        reported["native_session_id"], "wrapper-conversation-3",
        "{reported}"
    );
    fixture.stop(&id).await;
    write_bridge_wrapper(&root, "resume-bridge", &bridge_agent, false);
    let (code, refused) = fixture.harness.json(&["session", "resume", &id]).await;
    assert_eq!(code, 1, "{refused}");
    assert_eq!(
        refused["err"]["code"], "agent_runtime_unsupported",
        "{refused}"
    );
    let message = refused["err"]["msg"].as_str().expect("refusal message");
    assert!(
        message
            .starts_with("the selected agent executable did not pass this daemon's version check"),
        "{refused}"
    );
    assert!(refused["err"]["recover"].is_null(), "{refused}");
    assert_wrapper_guidance(message, "the failed resume refusal");
    fixture.finish().await;
}

/// Writes a fake mise manager plus one installed `codex` below `home`.
///
/// `home/mise` is a shell script dispatching on its own basename like the
/// real mise does (`MISE_BIN_NAME = filename(ARGV0)`): under the `mise`
/// basename it answers `which <name>` from the install files below the
/// lookup's `HOME` (offline, no install), and any other basename execs its
/// install file the same way. Like real mise it walks from its working
/// directory up to `/` first: a `.tool-versions` naming `codex <uninstalled>`
/// makes the lookup fail the way an uninstalled project pin does. The shim
/// is `home/shims/codex -> ../mise`. Each profile's `program` is the
/// absolute shim path. `home/mise.log` records one line per manager and shim
/// invocation, so the scenario asserts the lookup ran offline under the
/// fixture HOME and the launch execed the shim. Everything lives below the
/// fixture `HOME` so every ancestor of the trust-checked lookup chain is
/// owner-controlled; the daemon lookup still starts in `/`, so project
/// config in directories the lookup would otherwise walk through cannot
/// change the selection.
#[cfg(target_os = "linux")]
fn write_fake_mise(root: &Path, home: &Path, release: &str) -> PathBuf {
    let interpreter = root.join("fake-codex-sh");
    if !interpreter.exists() {
        copy_shell_image("/bin/sh", &interpreter)
            .expect("copy the shell image for the fake mise interpreter");
    }
    let mise = home.join("mise");
    write_executable(
        &mise,
        format!(
            "#!{interpreter}\nlog='{log}'\nname=\"${{0##*/}}\"\nif [ \"$name\" = mise ]; then\n  if [ \"$1\" = which ]; then\n    printf 'which %s offline=%s auto=%s home=%s cwd=%s\\n' \"$2\" \"$MISE_OFFLINE\" \"$MISE_AUTO_INSTALL\" \"$HOME\" \"$PWD\" >> \"$log\"\n    dir=\"$PWD\"\n    while :; do\n      if [ -f \"$dir/.tool-versions\" ] && grep -q '^codex ' \"$dir/.tool-versions\"; then\n        echo \"codex is not installed\" >&2\n        exit 1\n      fi\n      [ \"$dir\" = / ] && break\n      dir=\"${{dir%/*}}\"\n      [ -z \"$dir\" ] && dir=/\n    done\n    target=\"$HOME/.local/share/fakemise/installs/$2\"\n    if [ -f \"$target\" ]; then\n      cat \"$target\"\n      exit 0\n    fi\n    echo \"$2 is not installed\" >&2\n    exit 1\n  fi\n  echo 'mise 2026.11.0 linux-x64 (fake)'\n  exit 0\nfi\nprintf 'shim %s %s home=%s\\n' \"$name\" \"$*\" \"$HOME\" >> \"$log\"\ntarget=\"$HOME/.local/share/fakemise/installs/$name\"\nexec \"$(cat \"$target\")\" \"$@\"\n",
            interpreter = path_str(&interpreter),
            log = home.join("mise.log").display(),
        ),
    )
    .expect("write the fake mise manager");
    // The installed tool reports the installed release through the real
    // hook endpoint of its worker like a provider hook does. Its
    // interpreter is a shell copy named for the provider, so the worker
    // admits the process as the launch process of the claim by its
    // executable name. The probe and launch lines also log HOME, so the
    // scenarios assert the probe ran in the private sandbox.
    let agent = write_mise_agent(
        root,
        "mise-agent",
        &format!("codex-cli {release}"),
        "mise-conversation-0",
    );
    let installs = home.join(".local/share/fakemise/installs");
    fs::create_dir_all(&installs).expect("create the fake installs directory");
    fs::write(installs.join("codex"), agent.display().to_string())
        .expect("write the fake install file");
    let shims = home.join("shims");
    fs::create_dir_all(&shims).expect("create the fake shims directory");
    std::os::unix::fs::symlink("../mise", shims.join("codex")).expect("link the fake shim");
    shims.join("codex")
}

/// Writes a `busybox`-style multicall dispatcher: it answers the package's
/// probe only when linked under the `codex` basename, and prints the manager
/// banner under any other name, so dispatching on the link name decides the
/// installed release instead of the manager's own. Every line logs the
/// invoked basename first, so the scenario asserts which link name the probe
/// and the launch ran under. Fixture directories live below the fixture
/// `HOME` so every ancestor of the trust-checked lookup chain is
/// owner-controlled.
#[cfg(target_os = "linux")]
fn write_multicall_dispatcher(home: &Path, release: &str) -> PathBuf {
    let tool = home.join("multicall").join("tool");
    fs::create_dir_all(tool.parent().expect("the multicall directory"))
        .expect("create the multicall directory");
    write_executable(
        &tool,
        format!(
            "#!/bin/sh\nprintf '%s %s\\n' \"${{0##*/}}\" \"$*\" >> '{log}'\nif [ \"$1\" = \"--version\" ]; then\n  if [ \"${{0##*/}}\" = codex ]; then\n    echo 'codex-cli {release}'\n    exit 0\n  fi\n  echo 'multicall 9.9.9 manager'\n  exit 0\nfi\nprintf 'launched as %s\\n' \"${{0##*/}}\" >> '{log}'\nexec sleep 600\n",
            log = home.join("multicall.log").display(),
        ),
    )
    .expect("write the multicall dispatcher");
    let link = home.join("dispatcher").join("codex");
    fs::create_dir_all(link.parent().expect("the link directory"))
        .expect("create the link directory");
    std::os::unix::fs::symlink("../multicall/tool", &link).expect("link the dispatcher");
    link
}

/// A version-manager shim dispatches on its own link name (issue #2383): a
/// `codex` symlink to the fake `mise` manager resolves, the read-only offline
/// lookup names the installed executable from the fixture `HOME`, the
/// inventory reports the shim path with the installed release, the supported
/// release launches and resumes, and `pohunek doctor` reports the profile
/// ready.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_mise_shim_probes_the_manager_named_executable_and_launches_through_the_shim() {
    let fixture = Fixture::start().await;
    let root = fixture.harness.env.root().to_path_buf();
    let home = fixture.harness.env.home().to_path_buf();
    let release = locked_release();
    let shim = write_fake_mise(&root, &home, &release);
    let mise_log = home.join("mise.log");
    fixture.write_profile("mise-shim-ok", Some(&shim));

    let entry = fixture.inventory_entry("mise-shim-ok").await;
    assert_eq!(entry["available"], true, "{entry}");
    assert_eq!(entry["path"], shim.display().to_string(), "{entry}");
    assert_eq!(entry["version"], release, "{entry}");
    assert_eq!(entry["supported"], true, "{entry}");

    // The lookup ran the manager in manager mode, read-only and offline,
    // with the fixture HOME, from the filesystem root (so no project
    // config above the lookup can change the selection); timing lines
    // carry no assertions.
    let log = wait_until(
        "the offline mise lookup naming the installed tool",
        || async {
            let log = fs::read_to_string(&mise_log).ok()?;
            log.lines()
                .any(|line| {
                    line.starts_with("which codex offline=1 auto=0 home=")
                        && line.contains(&format!("home={}", home.display()))
                        && line.ends_with("cwd=/")
                })
                .then_some(log)
        },
    )
    .await;
    assert!(
        log.lines()
            .all(|line| !line.contains("MISE_OFFLINE=0") && !line.contains("auto=1")),
        "the lookup never ran online or installing: {log}"
    );

    // The probe of the manager-named executable ran in the daemon's private
    // sandbox, not under the fixture HOME: the agent logs its HOME on every
    // invocation, and the first (`--version`) line names a `pohunek-run-`
    // directory the harness never uses.
    let agent_log = root.join("agent-mise-agent.log");
    let probe_home = wait_until("the installed agent's probe HOME", || async {
        let log = fs::read_to_string(&agent_log).ok()?;
        log.lines()
            .find(|line| line.starts_with("--version home="))
            .map(str::to_owned)
    })
    .await;
    let probe_home = probe_home
        .strip_prefix("--version home=")
        .expect("the probe logged its HOME");
    assert!(
        probe_home.contains("pohunek-run-"),
        "the manager-named executable was probed in the private sandbox: {probe_home}"
    );
    assert_ne!(
        Path::new(probe_home),
        home.as_path(),
        "the probe did not see the owner HOME"
    );

    let (code, launched) = fixture.launch("mise-shim-ok", "shimmed").await;
    assert_eq!(code, 0, "{launched}");
    let id = launched["ok"]["id"]
        .as_str()
        .expect("session id")
        .to_owned();
    assert_eq!(launched["ok"]["agent_base"], "codex");
    let reported = wait_until("the hook-reported native reference", || async {
        let (code, inspected) = fixture.harness.json(&["session", "inspect", &id]).await;
        assert_eq!(code, 0, "{inspected}");
        inspected["ok"]["native_session_id"]
            .is_string()
            .then(|| inspected["ok"].clone())
    })
    .await;
    assert_eq!(
        reported["native_session_id"], "mise-conversation-0",
        "{reported}"
    );
    fixture.stop(&id).await;
    let (code, resumed) = fixture.harness.json(&["session", "resume", &id]).await;
    assert_eq!(code, 0, "{resumed}");
    fixture.stop(&id).await;

    // A launch runs through the shim link (which reports its basename), even
    // though the probe read the manager-named executable.
    let log = wait_until("the launch argv arriving through the shim link", || async {
        let log = fs::read_to_string(&mise_log).ok()?;
        log.lines()
            .any(|line| {
                line.starts_with("shim codex") && line.contains(&format!("home={}", home.display()))
            })
            .then_some(log)
    })
    .await;
    assert!(
        log.lines().any(|line| line.starts_with("shim codex")),
        "the shim execed the installed agent: {log}"
    );

    let doctor = fixture.harness.run(&["doctor", "--json"]).await;
    let doctor: Value = serde_json::from_slice(&doctor.stdout).expect("doctor JSON");
    let check = doctor["ok"]["checks"]
        .as_array()
        .expect("doctor checks")
        .iter()
        .find(|check| check["name"] == "agent_profile_mise-shim-ok")
        .unwrap_or_else(|| panic!("doctor reports mise-shim-ok: {doctor}"));
    assert_eq!(check["status"], "ok", "{check}");

    fixture.finish().await;
}

/// A project pin above the lookup directory does not change the mise
/// selection (issue #2383, case 11): the lookup starts in `/`, whose only
/// ancestor is itself, so a `.tool-versions` naming an uninstalled release
/// above the daemon's run sandboxes (the parent of the `pohunek-run-`
/// directories, where a shared `/tmp` would hold other users' files)
/// never reaches the lookup. The fake mise honours such a pin the way
/// real mise does, so with the sandbox cwd the lookup would fail; from `/`
/// the inventory still reports the installed tool as supported through the
/// shim. The pin lives in a private lookup directory owned by this test
/// (via a process-private TMPDIR), never in the shared temporary root.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_project_config_above_the_lookup_directory_does_not_change_the_mise_selection() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    // The daemon under test runs in-process and builds its run sandboxes
    // in the process temporary directory. A process-private TMPDIR keeps
    // the pin an ancestor of every sandbox cwd while isolating it from
    // every other test: nothing creates a sandbox before the first probe,
    // so the switch happens after the fixture files are written (their
    // copies go through a tool that takes the process-environment lock,
    // which does not re-enter). The guard lives until after
    // `fixture.finish()`. Neither the fixture nor the harness takes
    // `ProcessEnv::lock()` again, so holding it here cannot deadlock.
    let lookup_base = pohunek_test_support::tempdir().expect("private lookup directory");
    let ancestors = lookup_base.path().to_path_buf();
    let fixture = Fixture::start().await;
    let root = fixture.harness.env.root().to_path_buf();
    let home = fixture.harness.env.home().to_path_buf();
    let release = locked_release();
    let shim = write_fake_mise(&root, &home, &release);
    let mise_log = home.join("mise.log");
    let mut process_env = ProcessEnv::lock();
    process_env.set("TMPDIR", &ancestors);
    fs::write(ancestors.join(".tool-versions"), "codex 0.0.1\n")
        .expect("write the ancestor project pin");
    fixture.write_profile("mise-shim-pinned", Some(&shim));

    let entry = fixture.inventory_entry("mise-shim-pinned").await;
    assert_eq!(entry["available"], true, "{entry}");
    assert_eq!(entry["path"], shim.display().to_string(), "{entry}");
    assert_eq!(entry["version"], release, "{entry}");
    assert_eq!(entry["supported"], true, "{entry}");

    // The lookup ran from `/`, so the walk never saw the ancestor pin.
    let log = wait_until(
        "the offline mise lookup starting at the filesystem root",
        || async {
            let log = fs::read_to_string(&mise_log).ok()?;
            log.lines()
                .any(|line| {
                    line.starts_with("which codex offline=1 auto=0 home=")
                        && line.contains(&format!("home={}", home.display()))
                        && line.ends_with("cwd=/")
                })
                .then_some(log)
        },
    )
    .await;
    assert!(
        log.lines()
            .all(|line| !line.contains("MISE_OFFLINE=0") && !line.contains("auto=1")),
        "the lookup never ran online or installing: {log}"
    );

    // The probe of the manager-named executable ran in a sandbox below
    // the private lookup directory: the agent logs its HOME on the
    // `--version` line, which proves the pin sits above the sandboxes and
    // the scenario is not vacuous.
    let agent_log = root.join("agent-mise-agent.log");
    let probe_home = wait_until("the pinned scenario's probe HOME", || async {
        let log = fs::read_to_string(&agent_log).ok()?;
        log.lines()
            .find(|line| line.starts_with("--version home="))
            .map(str::to_owned)
    })
    .await;
    let probe_home = probe_home
        .strip_prefix("--version home=")
        .expect("the probe logged its HOME");
    assert!(
        Path::new(probe_home).starts_with(&ancestors) && probe_home.contains("pohunek-run-"),
        "the probe ran in a sandbox below the ancestor pin: {probe_home} (pin: {})",
        ancestors.display()
    );

    fixture.finish().await;
}

/// A version-manager shim with no installed release of the agent (issue
/// #2383, case 4): without the install file the shim link stays valid but
/// the read-only offline lookup finds nothing, so the inventory lists the
/// profile as available-but-unsupported with no version, the launch is
/// refused with the no-installed-release guidance, the doctor detail names
/// the same fix, and the log holds only the offline lookup with no shim
/// invocations and no install: the version check never installs a tool.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_mise_shim_without_an_installed_tool_is_refused_and_nothing_is_installed() {
    let fixture = Fixture::start().await;
    let root = fixture.harness.env.root().to_path_buf();
    let home = fixture.harness.env.home().to_path_buf();
    let release = locked_release();
    let shim = write_fake_mise(&root, &home, &release);
    fs::remove_file(home.join(".local/share/fakemise/installs/codex"))
        .expect("remove the fake install");
    let mise_log = home.join("mise.log");
    fixture.write_profile("mise-shim-missing", Some(&shim));

    let entry = fixture.inventory_entry("mise-shim-missing").await;
    assert_eq!(entry["available"], true, "{entry}");
    assert_eq!(entry["path"], shim.display().to_string(), "{entry}");
    assert!(entry["version"].is_null(), "{entry}");
    assert_eq!(entry["supported"], false, "{entry}");

    let (code, refused) = fixture.launch("mise-shim-missing", "refused").await;
    assert_eq!(code, 1, "{refused}");
    assert_eq!(
        refused["err"]["code"], "agent_runtime_unsupported",
        "{refused}"
    );
    let message = refused["err"]["msg"].as_str().expect("refusal message");
    assert!(
        message.contains("the version manager that provides the selected agent executable has no installed release of it"),
        "the refusal names the empty install set: {refused}"
    );
    let recover = refused["err"]["recover"].as_str().unwrap_or("");
    assert!(
        recover.contains("run the agent once in a login shell"),
        "the refusal tells the operator to install in a login shell: {refused}"
    );
    assert!(
        recover.contains("never installs or updates"),
        "the refusal promises no install: {refused}"
    );

    let doctor = fixture.harness.run(&["doctor", "--json"]).await;
    let doctor: Value = serde_json::from_slice(&doctor.stdout).expect("doctor JSON");
    let check = doctor["ok"]["checks"]
        .as_array()
        .expect("doctor checks")
        .iter()
        .find(|check| check["name"] == "agent_profile_mise-shim-missing")
        .unwrap_or_else(|| panic!("doctor reports mise-shim-missing: {doctor}"));
    assert_eq!(check["status"], "fail", "{check}");
    let detail = check["detail"].as_str().expect("doctor detail");
    assert!(
        detail.contains("version-manager shim with no installed release"),
        "the doctor detail names the empty install set: {check}"
    );

    // The lookup ran offline and read-only, and nothing else ran the shim:
    // no install, no shim invocation. A returned launch is not log
    // readiness: the refused launch never reaches the worker, but the
    // inventory probe already wrote the log, so wait for the lookup line
    // and treat a missing log as pending.
    let log = wait_until("the offline mise lookup finding no install", || async {
        let log = fs::read_to_string(&mise_log).ok()?;
        log.lines()
            .any(|line| {
                line.starts_with("which codex offline=1 auto=0 home=")
                    && line.contains(&format!("home={}", home.display()))
                    && line.ends_with("cwd=/")
            })
            .then_some(log)
    })
    .await;
    assert!(
        log.lines().all(|line| line.starts_with("which codex")),
        "only the lookup ran, no shim invocation: {log}"
    );
    assert!(
        log.lines().all(|line| line.contains("auto=0")),
        "the lookup never ran installing: {log}"
    );
    assert!(
        !home.join(".local/share/fakemise/installs/codex").exists(),
        "the version check installed nothing"
    );
    fixture.finish().await;
}

/// A version-manager shim whose lookup names another shim (issue #2383,
/// case 5): the install file points at a second `codex` symlink to the
/// fake `mise` manager, so the lookup reply is a shim, not a tool. The
/// daemon refuses the recursion as a failed probe with the wrapper
/// guidance, the inventory stays unsupported, and `mise.log` shows only the
/// lookup with no shim invocation of the second link.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_mise_shim_whose_lookup_names_another_shim_is_refused() {
    let fixture = Fixture::start().await;
    let root = fixture.harness.env.root().to_path_buf();
    let home = fixture.harness.env.home().to_path_buf();
    let release = locked_release();
    let shim = write_fake_mise(&root, &home, &release);
    // Point the install file at a second shim to the same manager: the
    // lookup names a shim, which the daemon must refuse (no recursion).
    let inner = home.join("shims").join("inner");
    std::os::unix::fs::symlink("../mise", &inner).expect("link the inner shim");
    fs::write(
        home.join(".local/share/fakemise/installs/codex"),
        inner.display().to_string(),
    )
    .expect("point the fake install at the inner shim");
    let mise_log = home.join("mise.log");
    fixture.write_profile("mise-shim-nested", Some(&shim));

    let entry = fixture.inventory_entry("mise-shim-nested").await;
    assert_eq!(entry["available"], true, "{entry}");
    assert_eq!(entry["path"], shim.display().to_string(), "{entry}");
    assert_eq!(entry["supported"], false, "{entry}");

    let (code, refused) = fixture.launch("mise-shim-nested", "refused").await;
    assert_eq!(code, 1, "{refused}");
    assert_eq!(
        refused["err"]["code"], "agent_runtime_unsupported",
        "{refused}"
    );
    let text = refused.to_string();
    assert_wrapper_guidance(&text, "the nested-shim refusal");

    // Only the lookup ran; the inner shim never execed (no `shim inner`
    // line) and the refused launch never reached the worker (no `shim
    // codex` line).
    let log = wait_until("the offline mise lookup naming the inner shim", || async {
        let log = fs::read_to_string(&mise_log).ok()?;
        log.lines()
            .any(|line| line.starts_with("which codex offline=1 auto=0 home="))
            .then_some(log)
    })
    .await;
    assert!(
        log.lines().all(|line| line.starts_with("which codex")),
        "only the lookup ran, no shim invocation: {log}"
    );
    fixture.finish().await;
}

/// A `busybox`-style multicall dispatcher (issue #2383): the same file linked
/// under the `codex` basename reports the installed release, and the launch
/// keeps the link name, while the manager basename reports its own release
/// and stays unsupported.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_multicall_link_keeps_its_own_name_for_probe_and_launch() {
    let fixture = Fixture::start().await;
    let home = fixture.harness.env.home().to_path_buf();
    let release = locked_release();
    let link = write_multicall_dispatcher(&home, &release);
    fixture.write_profile("multicall-codex", Some(&link));

    let entry = fixture.inventory_entry("multicall-codex").await;
    assert_eq!(entry["available"], true, "{entry}");
    assert_eq!(entry["version"], release, "{entry}");
    assert_eq!(entry["supported"], true, "{entry}");
    // The probe and the launch both ran under the link name, not the
    // manager basename: every line the dispatcher logs starts with the
    // invoked basename.
    let log = wait_until("the probe running under the codex link name", || async {
        let log = fs::read_to_string(home.join("multicall.log")).ok()?;
        log.lines()
            .any(|line| line == "codex --version")
            .then_some(log)
    })
    .await;
    assert!(
        log.lines()
            .next()
            .is_some_and(|line| line == "codex --version"),
        "the probe ran under the link name: {log}"
    );

    let (code, launched) = fixture.launch("multicall-codex", "linked").await;
    assert_eq!(code, 0, "{launched}");
    let id = launched["ok"]["id"]
        .as_str()
        .expect("session id")
        .to_owned();
    fixture.stop(&id).await;

    // The launch ran under the link name too: the dispatcher records the
    // basename it launched under before execing the idle process.
    let log = wait_until("the launch running under the codex link name", || async {
        let log = fs::read_to_string(home.join("multicall.log")).ok()?;
        log.lines()
            .any(|line| line == "launched as codex")
            .then_some(log)
    })
    .await;
    assert!(
        log.lines().any(|line| line == "launched as codex"),
        "the launch kept the link name: {log}"
    );

    // The manager profile is written only after the link-name checks:
    // both profiles share the dispatcher log, and probing the manager
    // basename first would reorder its lines.
    let manager = home.join("multicall").join("tool");
    fixture.write_profile("multicall-manager", Some(&manager));

    let entry = fixture.inventory_entry("multicall-manager").await;
    assert_eq!(entry["available"], true, "{entry}");
    assert_eq!(entry["supported"], false, "{entry}");
    let (code, refused) = fixture.launch("multicall-manager", "refused").await;
    assert_eq!(code, 1, "{refused}");
    assert_eq!(
        refused["err"]["code"], "agent_runtime_unsupported",
        "{refused}"
    );
    fixture.finish().await;
}
