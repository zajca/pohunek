//! A real session worker running the real sandbox supervisor in a real machine.
//!
//! Runs when the variables below name the host files, and otherwise says that
//! it was skipped; `POHUNEK_SANDBOX_E2E=1` turns the skip into a failure.
//! They are those of the sandbox crate's machine scenarios, and
//! `POHUNEK_SANDBOX_SUPERVISOR` is the statically linked `pohunek-sandbox`.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use pohunek_daemon::runtime::{Worker, WorkerError};
use pohunek_sandbox::egress::Policy;
use pohunek_sandbox::firecracker::{Firecracker, Images};
use pohunek_sandbox::{initrd, Artifact, Digest, InstanceId, Plan, ReapOutcome, VsockPort};
use pohunek_test_support::env::TestEnv;
use pohunek_test_support::wait::wait_until;
use pohunek_test_support::worker_binary;
use pohunek_worker_protocol::{
    BaseEnv, ControlCode, DaemonId, Dimensions, Initialize, InitializeLimits, InputFragment,
    InputPolicy, LaunchIdentity, RuntimePhase, SandboxLaunch, SecretBytes, SecretEnv, SessionId,
    StopPolicy, TransactionId, CURRENT_VERSION,
};
use sha2::{Digest as _, Sha256};

const SESSION_ID: &str = "s-2929001";
const DAEMON_ID: &str = "daemon-sandbox-worker";

/// What the program in the machine does, step by step.
const PROGRAM: &str = r#"
stty size
python3 -I -c '
import datetime, json, os, socket
until = datetime.datetime.now(datetime.timezone.utc) + datetime.timedelta(seconds=30)
claim = {"type": "identity_report", "runtime_id": os.environ["POHUNEK_WORKER_INSTANCE_ID"],
         "provider": "claude", "pid": 1, "start_identity": 1, "sequence": 1,
         "expires_at": until.isoformat().replace("+00:00", "Z")}
s = socket.socket(socket.AF_UNIX)
s.connect(os.environ["POHUNEK_WORKER_SOCKET_PATH"])
s.sendall((json.dumps(claim) + "\n").encode())
print("reported", json.loads(s.makefile().readline())["ok"])'
read line; echo "got:$line"
while [ "$(stty size)" != "40 120" ]; do sleep 0.05; done
trap 'echo stopping; exit 3' TERM
echo resized
while :; do sleep 0.05; done
"#;

struct Host {
    env: TestEnv,
    provider: Firecracker,
}

fn artifact(path: PathBuf) -> Artifact {
    let hexadecimal = Sha256::digest(std::fs::read(&path).expect("read the host file"))
        .iter()
        .fold(String::new(), |mut text, byte| {
            write!(text, "{byte:02x}").expect("write to a string");
            text
        });
    Artifact {
        sha256: Digest::new(hexadecimal).expect("a SHA-256"),
        path,
    }
}

impl Host {
    fn set_up() -> Option<Self> {
        let named = [
            std::env::var_os("POHUNEK_SANDBOX_FIRECRACKER"),
            std::env::var_os("POHUNEK_SANDBOX_CPU_HELPER"),
            std::env::var_os("POHUNEK_SANDBOX_KERNEL"),
            std::env::var_os("POHUNEK_SANDBOX_ROOTFS"),
            std::env::var_os("POHUNEK_SANDBOX_GUEST"),
            std::env::var_os("POHUNEK_SANDBOX_SUPERVISOR"),
        ]
        .map(|value| value.map(PathBuf::from));
        let [Some(monitor), Some(helper), Some(kernel), Some(rootfs), Some(guest), Some(supervisor)] =
            named
        else {
            assert!(
                std::env::var_os("POHUNEK_SANDBOX_E2E").is_none(),
                "this host must run the machine scenarios, but its files are not named"
            );
            eprintln!("SKIPPED, needs KVM and the POHUNEK_SANDBOX_* files");
            return None;
        };
        let env = TestEnv::new().expect("fixture environment");
        let ramdisk = env.root().join("initrd");
        let guest = std::fs::read(guest).expect("read the guest helper");
        std::fs::write(&ramdisk, initrd::archive(&guest)).expect("write the initrd");
        let provider = Firecracker {
            state_directory: env.root().join("sandbox"),
            supervisor,
            images: Images {
                monitor: artifact(monitor),
                template_helper: artifact(helper),
                kernel: artifact(kernel),
                initrd: artifact(ramdisk),
                root_disk: artifact(rootfs),
            },
        };
        provider.setup().expect("set the sandbox up");
        Some(Self { env, provider })
    }

    /// Prepares an instance and names it to a worker.
    fn prepare(&self, instance: &str) -> SandboxLaunch {
        let id = InstanceId::new(instance).expect("instance id");
        let plan = Plan {
            instance: id.clone(),
            kernel: self.provider.images.kernel.clone(),
            initrd: self.provider.images.initrd.clone(),
            read_only_disks: vec![self.provider.images.root_disk.clone()],
            session_disk: self
                .provider
                .state_directory
                .join("instances")
                .join(instance)
                .join("session.ext4"),
            session_disk_mib: 256,
            checkout: None,
            user: None,
            tool_disks: Vec::new(),
            network: None::<Policy>,
            login: None,
            vsock: vec![VsockPort::Control, VsockPort::Terminal, VsockPort::Hooks],
            cpus: 1,
            memory_mib: 512,
        };
        self.provider.prepare(&plan).expect("prepare");
        let launch = self.provider.launch(&id).expect("launch command");
        SandboxLaunch {
            instance: instance.to_owned(),
            supervisor: launch.program,
            arguments: launch
                .args
                .into_iter()
                .map(|argument| argument.into_string().expect("UTF-8 argument"))
                .collect(),
        }
    }

    /// Starts a real worker process for `session` with a root of its own.
    async fn worker(&self, session: &str) -> (tokio::process::Child, Worker, PathBuf) {
        let root = self.env.root().join(session);
        for directory in [
            "runtime/pohunek/workers",
            "state/pohunek/workers",
            "data/pohunek",
            "config/pohunek",
            "cache/pohunek",
            "home",
        ] {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(root.join(directory))
                .expect("create fixture directory");
        }
        let process = tokio::process::Command::new(worker_binary())
            .args(["--session-id", session])
            .args(["--worker-generation", "abcd2345"])
            .arg("--daemon-socket-path")
            .arg(root.join("runtime/pohunek/daemon.sock"))
            .env_clear()
            .env("XDG_RUNTIME_DIR", root.join("runtime"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("HOME", root.join("home"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .expect("start pohunek-sessiond");
        let socket = root
            .join("runtime/pohunek/workers")
            .join(session)
            .join(pohunek_platform::paths::WORKER_SOCKET_NAME);
        let worker = wait_until("the worker to listen", || async {
            Worker::connect(&socket, session, DAEMON_ID).await.ok()
        })
        .await;
        (process, worker, root)
    }
}

/// An initialize of a shell that runs `script` in the sandbox.
async fn initialize(
    worker: &Worker,
    session: &str,
    script: &str,
    sandbox: SandboxLaunch,
) -> Initialize {
    Initialize {
        session_id: SessionId::new(session).expect("session id"),
        daemon_instance_id: Some(DaemonId::new(DAEMON_ID).expect("daemon id")),
        transaction_id: TransactionId::new("create-sandbox").expect("transaction id"),
        expected_worker_id: worker.worker_id().await,
        launch: LaunchIdentity {
            agent: "claude".to_owned(),
            agent_base: "claude".to_owned(),
            reference_kind: None,
        },
        executable: PathBuf::from("/bin/sh"),
        arguments: vec!["-c".to_owned(), script.to_owned()],
        cwd: PathBuf::from("/"),
        dimensions: Dimensions::new(100, 30).expect("dimensions"),
        environment: SecretEnv::new(BTreeMap::new()).expect("environment"),
        base_environment: BaseEnv::new(BTreeMap::from([(
            "PATH".to_owned(),
            "/usr/bin:/bin".to_owned(),
        )]))
        .expect("base environment"),
        limits: InitializeLimits::new(1_048_576, 1_048_576, 128, 60_000).expect("limits"),
        stop_policy: StopPolicy::new(10_000).expect("stop policy"),
        input_policy: InputPolicy::new(3000).expect("input policy"),
        hook_protocol_version: CURRENT_VERSION,
        public_protocol_version: 7,
        hook_schema: Some("identity-subagent-v1".to_owned()),
        answers_program_status_probe: false,
        probe_foreground_programs: Vec::new(),
        placement_check_interval_ms: None,
        placement_owned_helpers: Vec::new(),
        handshake_file: None,
        sandbox: Some(sandbox),
    }
}

/// Waits until the session's output shows `wanted`.
async fn shows(worker: &Worker, wanted: &str) {
    wait_until(wanted, || async {
        let page = worker
            .read_output(None, 64 * 1024, Duration::from_millis(100))
            .await
            .expect("read output");
        String::from_utf8_lossy(page.data.expose())
            .contains(wanted)
            .then_some(())
    })
    .await;
}

/// Every process below `root`, each with its start time.
fn descendants(root: u32) -> Vec<(u32, String)> {
    let stat = |pid: u32| {
        let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let fields: Vec<&str> = text.rsplit_once(") ")?.1.split(' ').collect();
        Some((
            fields[1].parse::<u32>().ok()?,
            fields[19].to_owned(),
            fields[0].to_owned(),
        ))
    };
    let all: Vec<_> = std::fs::read_dir("/proc")
        .expect("list processes")
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter_map(|pid| stat(pid).map(|fields| (pid, fields)))
        .collect();
    let mut found = Vec::new();
    let mut parents = vec![root];
    while let Some(parent) = parents.pop() {
        for (pid, (of, started, _)) in &all {
            if *of == parent {
                parents.push(*pid);
                found.push((*pid, started.clone()));
            }
        }
    }
    found
}

fn runs(pid: u32, started: &str) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|text| {
        text.rsplit_once(") ").is_some_and(|(_, rest)| {
            let fields: Vec<&str> = rest.split(' ').collect();
            fields[19] == started && fields[0] != "Z" && fields[0] != "X"
        })
    })
}

/// The exit status of the runtime once it ended.
async fn exit_code(worker: &Worker) -> Option<i32> {
    wait_until("the runtime to end", || async {
        let snapshot = worker.inspect().await.expect("inspect");
        matches!(snapshot.phase, RuntimePhase::Exited).then_some(snapshot.exit)
    })
    .await
    .and_then(|exit| exit.code)
}

/// The journal of the one worker of `session`, named after the worker's id.
fn journal(root: &Path, session: &str) -> String {
    let directory = root.join("state/pohunek/workers").join(session);
    std::fs::read_dir(directory)
        .expect("the session's journal directory")
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .map(|path| std::fs::read_to_string(path).expect("journal"))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_runs_a_session_in_a_real_machine() {
    let Some(host) = Host::set_up() else {
        return;
    };

    let launch = host.prepare(SESSION_ID);
    let (mut process, worker, _root) = host.worker(SESSION_ID).await;
    let request = initialize(&worker, SESSION_ID, PROGRAM, launch).await;
    worker
        .initialize(request)
        .await
        .expect("the sandbox confirmed");

    shows(&worker, "30 100").await;
    shows(&worker, "reported True").await;
    let identity = worker
        .inspect()
        .await
        .expect("inspect")
        .active_identity
        .expect("the guest's report is admitted");
    assert_eq!(identity.provider, "claude");
    worker
        .write(vec![InputFragment {
            bytes: SecretBytes::new(b"hello\r".to_vec()),
            delay_after_ms: 0,
        }])
        .await
        .expect("write input");
    shows(&worker, "got:hello").await;
    worker
        .resize(1, Dimensions::new(120, 40).expect("dimensions"))
        .await
        .expect("resize");
    shows(&worker, "resized").await;
    worker
        .stop(TransactionId::new("stop-sandbox").expect("transaction id"))
        .await
        .expect("stop");
    shows(&worker, "stopping").await;
    assert_eq!(exit_code(&worker).await, Some(3));
    process.kill().await.expect("end the worker");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_killed_worker_leaves_no_process_and_a_refused_launch_no_session() {
    let Some(host) = Host::set_up() else {
        return;
    };

    // The worker dies without a word.
    let session = "s-2929002";
    let launch = host.prepare(session);
    let (mut process, worker, root) = host.worker(session).await;
    let request = initialize(&worker, session, "echo up; sleep 600", launch).await;
    worker
        .initialize(request)
        .await
        .expect("the sandbox confirmed");
    shows(&worker, "up").await;
    assert!(journal(&root, session).contains("\"sandbox\""));
    let worker_pid = process.id().expect("worker pid");
    let processes = descendants(worker_pid);
    assert!(
        processes.len() >= 3,
        "supervisor, monitor and relay: {processes:?}"
    );
    process.kill().await.expect("kill the worker");
    wait_until("every process of the session to end", || async {
        processes
            .iter()
            .all(|(pid, started)| !runs(*pid, started))
            .then_some(())
    })
    .await;
    let id = InstanceId::new(session).expect("instance id");
    assert_eq!(host.provider.reap(&id).expect("reap"), ReapOutcome::Gone);

    println!("own template: {}", guest_report(&host, session).2);

    a_stop_ends_the_worker_of_a_failed_launch(&host).await;

    // The template of the other vendor. Intel's leaves SVM visible on AMD, so
    // the guest reports and is not let on. AMD's names CPUID leaf 0x8000000a,
    // and the monitor does not start on a processor without it. Which Intel
    // processors have the leaf is not known: the launch was refused on a Xeon
    // 8370C and a 6975P-C, and accepted on a Xeon 8573C. AMD's also clears VMX,
    // so an accepted guest sees neither extension, as the gate requires.
    let record = host.provider.state_directory.join("setup.json");
    let applied = std::fs::read_to_string(&record).expect("setup record");
    let amd = applied.contains("\"vendor\":\"amd\"");
    let other = if amd {
        applied.replace("\"vendor\":\"amd\"", "\"vendor\":\"intel\"")
    } else {
        applied.replace("\"vendor\":\"intel\"", "\"vendor\":\"amd\"")
    };
    assert_ne!(applied, other);
    let session = "s-2929003";
    let launch = host.prepare(session);
    std::fs::write(&record, other).expect("replace the template");
    let (mut process, worker, _root) = host.worker(session).await;
    let request = initialize(&worker, session, "echo ran; sleep 600", launch).await;
    match worker.initialize(request).await {
        Err(refused) => {
            println!(
                "the other vendor's template, refused on {}: {refused}",
                processor()
            );
            assert!(
                matches!(
                    &refused,
                    WorkerError::Rejected {
                        code: ControlCode::SandboxNotApplied,
                        ..
                    }
                ),
                "{refused}"
            );
            assert_ne!(exit_code(&worker).await, Some(0));
            let page = worker
                .read_output(None, 64 * 1024, Duration::from_millis(100))
                .await
                .expect("read output");
            let output = String::from_utf8_lossy(page.data.expose()).into_owned();
            assert!(!output.contains("ran"), "{output}");
            if amd {
                let (_, svm, seen) = guest_report(&host, session);
                println!("the other vendor's template: {seen}");
                assert!(svm, "{seen}");
            } else {
                let reported = gate_record(&host, session)
                    .try_exists()
                    .expect("look for the gate record");
                assert!(!reported, "a machine that did not start reported");
            }
        }
        Ok(instance) => {
            assert!(!amd, "Intel's template was accepted on AMD: {instance:?}");
            shows(&worker, "ran").await;
            let (vmx, svm, seen) = guest_report(&host, session);
            println!(
                "the other vendor's template, accepted on {}: {seen}",
                processor()
            );
            assert!(!vmx && !svm, "{seen}");
            worker
                .stop(TransactionId::new("stop-other-template").expect("transaction id"))
                .await
                .expect("stop");
            exit_code(&worker).await;
        }
    }
    process.kill().await.expect("end the worker");
}

/// A launch that fails before anything runs leaves a worker that a stop of
/// its job ends at once.
async fn a_stop_ends_the_worker_of_a_failed_launch(host: &Host) {
    let session = "s-2929004";
    let mut launch = host.prepare(session);
    launch.supervisor = host.provider.state_directory.join("no-such-supervisor");
    let (mut process, worker, _root) = host.worker(session).await;
    let request = initialize(&worker, session, "echo ran", launch).await;
    worker
        .initialize(request)
        .await
        .expect_err("nothing to run");
    let status = std::process::Command::new("kill")
        .args(["-TERM", &process.id().expect("worker pid").to_string()])
        .status()
        .expect("run kill");
    assert!(status.success(), "{status}");
    tokio::time::timeout(Duration::from_secs(20), process.wait())
        .await
        .expect("the worker ends on the signal")
        .expect("wait for the worker");
}

/// Where the supervisor records what the guest of `session` reported.
fn gate_record(host: &Host, session: &str) -> PathBuf {
    host.provider
        .state_directory
        .join("instances")
        .join(session)
        .join("gate.json")
}

/// Whether the guest of `session` reported VMX and SVM, and the line that says
/// what it reported with the registers, from what the supervisor recorded.
fn guest_report(host: &Host, session: &str) -> (bool, bool, String) {
    let file = gate_record(host, session);
    let record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(file).expect("the gate record"))
            .expect("a JSON record");
    let register = |name: &str| record[name].as_u64().expect("a register");
    let (leaf_1, leaf_8000_0001) = (register("leaf_1_ecx"), register("leaf_8000_0001_ecx"));
    let vmx = leaf_1 & (1 << 5) != 0;
    let svm = leaf_8000_0001 & (1 << 2) != 0;
    let line = format!(
        "the guest reported VMX={} SVM={} (CPUID.1:ECX={leaf_1:#010x}, \
         CPUID.80000001H:ECX={leaf_8000_0001:#010x})",
        u8::from(vmx),
        u8::from(svm)
    );
    (vmx, svm, line)
}

/// The vendor and model of this computer's processor, as the kernel names them.
fn processor() -> String {
    let info = std::fs::read_to_string("/proc/cpuinfo").expect("read the processor");
    ["vendor_id", "model name"]
        .map(|key| {
            info.lines()
                .find(|line| line.starts_with(key))
                .and_then(|line| line.split_once(':'))
                .map_or("an unnamed processor", |(_, value)| value.trim())
        })
        .join(" ")
}
