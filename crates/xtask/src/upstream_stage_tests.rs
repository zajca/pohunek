//! Scenarios for `compat stage-upstream` and `compat verify-stage`, run
//! through the functions the commands call. The registry is out of reach: a
//! shim `npm` copies a prebuilt `node_modules` tree into the project, so the
//! scenarios cover everything around the install (lock and lockfile
//! validation, the scrubbed environment, the pins, the banner probe, the
//! manifests and their verification). The real install is exercised by
//! running the command against the registry.

// Rust guideline compliant 2026-10-08

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{symlink, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

#[cfg(target_os = "linux")]
use nix::sys::signal::{kill, Signal};
#[cfg(target_os = "linux")]
use nix::unistd::Pid;

use pohunek_test_support::fs::{write_executable, write_file};
use pohunek_test_support::process_env::ProcessEnv;
use serde_json::{json, Value};
use tempfile::TempDir;

#[cfg(target_os = "linux")]
use crate::upstream_stage::run_bounded;
use crate::upstream_stage::{
    check_inputs, host_key, read_lock, stage_upstream, verify_stage, Fault, Outcome, StageError,
    StageSummary, Tools, INSTALL_TIMEOUT, NPM_CI_ATTEMPTS, POSIX_VERIFY,
};
use crate::XtaskError;

const RUNTIME: &str = "fakert";
const PACKAGE: &str = "@fake/up";
const RELEASE: &str = "1.2.3";
const BINARY: &str = "up";
const BANNER: &str = "fake-cli 1.2.3";
const REGISTRY: &str = "https://registry.example.test/";

/// Tool search path of the shim and the POSIX verifier.
const TOOL_PATH: &str = "/usr/bin:/bin";

fn sri(fill: char) -> String {
    format!("sha512-{}A==", fill.to_string().repeat(85))
}

fn banner_script(banner: &str) -> String {
    format!("#!/bin/sh\necho '{banner}'\n")
}

/// A throwaway repository root holding one fake runtime, the prebuilt
/// install tree the shim copies, and the shim itself.
struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self {
            dir: pohunek_test_support::tempdir().expect("fixture root"),
        };
        fixture.write_runtime(&banner_script(BANNER));
        fixture.write_shim("");
        fixture
    }

    fn root(&self) -> PathBuf {
        self.dir.path().join("repo")
    }

    fn out(&self) -> PathBuf {
        self.dir.path().join("out")
    }

    fn tree(&self) -> PathBuf {
        self.dir.path().join("install-tree")
    }

    fn npm_dir(&self) -> PathBuf {
        self.root().join("compat").join(RUNTIME).join("npm")
    }

    fn lock_path(&self) -> PathBuf {
        self.root()
            .join("compat")
            .join(RUNTIME)
            .join("compatibility-lock.json")
    }

    fn stage(&self) -> PathBuf {
        self.out().join(RUNTIME)
    }

    fn log(&self, name: &str) -> PathBuf {
        self.dir.path().join("log").join(name)
    }

    fn tools(&self) -> Tools {
        Tools {
            npm: Some(self.dir.path().join("tools").join("npm")),
            path: TOOL_PATH.into(),
            install_limit: INSTALL_TIMEOUT,
        }
    }

    fn lock(&self) -> Value {
        serde_json::from_slice(&fs::read(self.lock_path()).expect("read lock")).expect("lock json")
    }

    fn write_lock(&self, lock: &Value) {
        write_file(
            self.lock_path(),
            serde_json::to_vec_pretty(lock).expect("json"),
        )
        .expect("write lock");
    }

    fn edit_lock(&self, edit: impl FnOnce(&mut Value)) {
        let mut lock = self.lock();
        edit(&mut lock);
        self.write_lock(&lock);
    }

    fn lockfile(&self) -> Value {
        let bytes = fs::read(self.npm_dir().join("package-lock.json")).expect("read lockfile");
        serde_json::from_slice(&bytes).expect("lockfile json")
    }

    fn edit_lockfile(&self, edit: impl FnOnce(&mut Value)) {
        let mut lockfile = self.lockfile();
        edit(&mut lockfile);
        write_file(
            self.npm_dir().join("package-lock.json"),
            serde_json::to_vec_pretty(&lockfile).expect("json"),
        )
        .expect("write lockfile");
    }

    fn edit_manifest(&self, edit: impl FnOnce(&mut Value)) {
        let path = self.npm_dir().join("package.json");
        let mut manifest: Value = serde_json::from_slice(&fs::read(&path).expect("read")).unwrap();
        edit(&mut manifest);
        write_file(&path, serde_json::to_vec_pretty(&manifest).expect("json")).expect("write");
    }

    fn write_runtime(&self, binary_script: &str) {
        let root = self.root();
        let npm_dir = self.npm_dir();
        fs::create_dir_all(&npm_dir).expect("npm dir");
        let lock = json!({
            "schema": 1,
            "package": "pohunek.runtime.fakert",
            "runtime": RUNTIME,
            "upstream": {
                "npm": PACKAGE,
                "release": RELEASE,
                "integrity": sri('A'),
                "binary": BINARY,
                "version_output": "fake-cli {release}"
            },
            "supported": {"min": "1.0.0", "below": "2.0.0"}
        });
        self.write_lock(&lock);
        write_file(
            npm_dir.join("package.json"),
            serde_json::to_vec_pretty(&json!({
                "name": "pohunek-upstream-fakert",
                "version": "0.0.0",
                "private": true,
                "dependencies": {PACKAGE: RELEASE}
            }))
            .expect("json"),
        )
        .expect("manifest");
        let lockfile = json!({
            "name": "pohunek-upstream-fakert",
            "version": "0.0.0",
            "lockfileVersion": 3,
            "requires": true,
            "packages": {
                "": {
                    "name": "pohunek-upstream-fakert",
                    "version": "0.0.0",
                    "dependencies": {PACKAGE: RELEASE}
                },
                "node_modules/@fake/up": {
                    "version": RELEASE,
                    "resolved": format!("{REGISTRY}@fake/up/-/up-{RELEASE}.tgz"),
                    "integrity": sri('A'),
                    "bin": {BINARY: "./bin/up.sh"}
                },
                "node_modules/dep": {
                    "version": "4.5.6",
                    "resolved": format!("{REGISTRY}dep/-/dep-4.5.6.tgz"),
                    "integrity": sri('B')
                }
            }
        });
        write_file(
            npm_dir.join("package-lock.json"),
            serde_json::to_vec_pretty(&lockfile).expect("json"),
        )
        .expect("lockfile");
        assert!(root.is_dir());

        if self.tree().exists() {
            fs::remove_dir_all(self.tree()).expect("reset the install tree");
        }
        let modules = self.tree().join("node_modules");
        let package = modules.join("@fake").join("up");
        fs::create_dir_all(package.join("bin")).expect("package dir");
        fs::create_dir_all(modules.join("dep")).expect("dep dir");
        fs::create_dir_all(modules.join(".bin")).expect("bin dir");
        write_file(
            package.join("package.json"),
            json!({"name": PACKAGE, "version": RELEASE}).to_string(),
        )
        .expect("package.json");
        write_executable(package.join("bin").join("up.sh"), binary_script).expect("binary");
        write_file(
            modules.join("dep").join("index.js"),
            "module.exports = 4;\n",
        )
        .expect("dep");
        symlink("../@fake/up/bin/up.sh", modules.join(".bin").join(BINARY)).expect("bin link");
        write_file(
            modules.join(".package-lock.json"),
            json!({"packages": {"node_modules/@fake/up": {
                "version": RELEASE, "integrity": sri('A')
            }}})
            .to_string(),
        )
        .expect("hidden lockfile");
    }

    /// Writes the `npm` shim: it records its arguments and the names (never
    /// the values) of its environment, then installs the prebuilt tree, or
    /// exits with `failure` code when one is given.
    fn write_shim(&self, failure: &str) {
        let tools = self.dir.path().join("tools");
        let log = self.dir.path().join("log");
        fs::create_dir_all(&tools).expect("tools dir");
        fs::create_dir_all(&log).expect("log dir");
        let script = format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$@\" > '{log}/args'\n\
             env | sed 's/=.*//' | grep -v '^\\(PWD\\|SHLVL\\|_\\)$' | sort > '{log}/env-names'\n\
             printf '%s\\n' \"$npm_config_registry\" > '{log}/registry'\n\
             {failure}\n\
             cp -R '{tree}/node_modules' node_modules\n",
            log = log.display(),
            tree = self.tree().display(),
        );
        write_executable(tools.join("npm"), script).expect("shim");
    }

    fn run_stage(&self) -> Result<StageSummary, XtaskError> {
        stage_upstream(
            &self.root(),
            RUNTIME,
            &self.out(),
            &self.tools(),
            &mut io::sink(),
        )
    }

    /// Stages with `install_limit` as the limit of all `npm ci` attempts, and
    /// returns the result with the diagnostics written for failed attempts.
    fn run_stage_with_limit(
        &self,
        install_limit: Duration,
    ) -> (Result<StageSummary, XtaskError>, String) {
        let mut tools = self.tools();
        tools.install_limit = install_limit;
        let mut diagnostics = Vec::new();
        let result = stage_upstream(&self.root(), RUNTIME, &self.out(), &tools, &mut diagnostics);
        (
            result,
            String::from_utf8(diagnostics).expect("diagnostics are UTF-8"),
        )
    }

    fn staged(&self) -> PathBuf {
        self.run_stage().expect("stage the fake runtime");
        self.stage()
    }

    fn verify(&self) -> Result<crate::upstream_stage::StageSummary, XtaskError> {
        verify_stage(&self.root(), RUNTIME, &self.out())
    }

    fn posix_verify(&self) -> bool {
        self.posix_verify_with_path(TOOL_PATH)
    }

    fn posix_verify_with_path(&self, path: &str) -> bool {
        Command::new("/bin/sh")
            .args(["-c", POSIX_VERIFY, "sh"])
            .arg(self.stage())
            .env_clear()
            .env("PATH", path)
            .status()
            .expect("run the POSIX verifier")
            .success()
    }

    /// Asserts that the POSIX verifier refuses the stage, on a host whose
    /// userland can run it (see [`posix_verifier_available`]). A host that
    /// cannot run it refuses every stage, so its verdict proves nothing.
    fn assert_posix_refuses(&self, context: std::fmt::Arguments<'_>) {
        if posix_verifier_available() {
            assert!(!self.posix_verify(), "{context}");
        }
    }

    /// Asserts that the POSIX verifier accepts the stage, on a host whose
    /// userland can run it (see [`posix_verifier_available`]).
    fn assert_posix_accepts(&self, context: std::fmt::Arguments<'_>) {
        if posix_verifier_available() {
            assert!(self.posix_verify(), "{context}");
        }
    }
}

/// Shell probe of the tools `POSIX_VERIFY` documents, run with [`TOOL_PATH`].
const POSIX_TOOLS_PROBE: &str =
    "for tool in sha256sum find sed sort grep readlink iconv tr wc; do \
     command -v \"$tool\" >/dev/null || exit 1; done; readlink -e / >/dev/null 2>&1";

/// Whether [`TOOL_PATH`] offers the userland the POSIX verifier documents:
/// `sha256sum` and a `readlink` with `-e`, which GNU coreutils provide and the
/// macOS userland does not. The verifier is the artifact of the isolated Linux
/// namespace, so only a macOS host may lack them; on any other host a missing
/// tool fails the test instead of switching the POSIX checks off.
fn posix_verifier_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        let available = Command::new("/bin/sh")
            .args(["-c", POSIX_TOOLS_PROBE])
            .env_clear()
            .env("PATH", TOOL_PATH)
            .status()
            .expect("probe the POSIX verifier tools")
            .success();
        assert!(
            available || cfg!(target_os = "macos"),
            "the POSIX verifier needs sha256sum and `readlink -e` in {TOOL_PATH}"
        );
        if !available {
            eprintln!(
                "POSIX verifier checks are not run: {TOOL_PATH} lacks sha256sum or `readlink -e`"
            );
        }
        available
    })
}

/// Whether the filesystem below `dir` can hold a name that is not UTF-8.
/// APFS on macOS 27 answers `EILSEQ`; every other host must store the name,
/// and any other error is a fixture failure.
fn stores_raw_byte_names(dir: &Path) -> bool {
    let probe = dir.join(OsStr::from_bytes(b"raw\xffname"));
    match fs::create_dir(&probe) {
        Ok(()) => {
            fs::remove_dir(&probe).expect("remove the raw name probe");
            true
        }
        Err(error)
            if cfg!(target_os = "macos")
                && error.raw_os_error() == Some(nix::errno::Errno::EILSEQ as i32) =>
        {
            false
        }
        Err(error) => panic!("probe raw byte names below {}: {error}", dir.display()),
    }
}

fn refusal(result: Result<impl std::fmt::Debug, XtaskError>) -> (String, Fault, usize) {
    match result {
        Err(XtaskError::UpstreamStage(StageError::Refused {
            subject,
            fault,
            more,
        })) => (subject, fault, more),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn refused(result: Result<impl std::fmt::Debug, XtaskError>, subject: &str, fault: Fault) {
    let (got_subject, got_fault, _more) = refusal(result);
    assert_eq!((got_subject.as_str(), got_fault), (subject, fault));
}

#[test]
fn an_untouched_stage_verifies_with_every_independent_checker() {
    let fixture = Fixture::new();
    let stage = fixture.staged();

    let summary = fixture.verify().expect("verify the untouched stage");
    assert_eq!(summary.release, RELEASE);
    assert_eq!(summary.links, 2, "bin/up and lib/node_modules/.bin/up");
    fixture.assert_posix_accepts(format_args!("the documented POSIX verifier agrees"));
    if posix_verifier_available() {
        let status = Command::new("sha256sum")
            .args(["-c", "STAGE.sha256"])
            .current_dir(&stage)
            .env_clear()
            .env("PATH", TOOL_PATH)
            .output()
            .expect("run sha256sum");
        assert!(status.status.success(), "sha256sum -c accepts STAGE.sha256");
    }

    assert_eq!(
        fs::read_link(stage.join("bin").join(BINARY)).expect("bin link"),
        Path::new("../lib/node_modules/@fake/up/bin/up.sh"),
        "bin/<binary> is the relative link npm -g would create"
    );
    let links = fs::read_to_string(stage.join("STAGE.links")).expect("links manifest");
    assert!(links.contains("link\tbin/up\t../lib/node_modules/@fake/up/bin/up.sh\n"));
    assert!(links.contains("exec\tlib/node_modules/@fake/up/bin/up.sh\n"));
    assert!(
        !fixture.out().read_dir().unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".stage-")),
        "the scratch directory is removed"
    );
}

#[test]
fn npm_runs_with_a_scrubbed_environment_and_the_lockfile_registry() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = Fixture::new();
    let mut env = ProcessEnv::lock();
    env.set("NPM_TOKEN", "must-not-leak")
        .set("NODE_AUTH_TOKEN", "must-not-leak")
        .set("npm_config_registry", "https://evil.example.test/")
        .set("npm_config__authtoken", "must-not-leak");
    fixture.staged();
    drop(env);

    let names = fs::read_to_string(fixture.log("env-names")).expect("env names");
    let mut names: Vec<&str> = names.lines().collect();
    names.sort_unstable();
    let mut expected = NPM_ENV_NAMES;
    expected.sort_unstable();
    assert_eq!(names, expected, "npm gets exactly the scrubbed environment");
    assert_eq!(
        fs::read_to_string(fixture.log("registry")).expect("registry"),
        format!("{REGISTRY}\n"),
        "the registry comes from the lockfile's resolved URLs"
    );
    let args = fs::read_to_string(fixture.log("args")).expect("args");
    assert_eq!(
        args.lines().collect::<Vec<_>>(),
        ["ci", "--ignore-scripts", "--no-audit", "--no-fund"]
    );
}

#[test]
fn install_scripts_run_only_when_the_lock_enables_them_for_the_locked_package() {
    let fixture = Fixture::new();
    fixture.edit_lock(|lock| lock["upstream"]["scripts"] = json!(true));
    let wanted = format!("{PACKAGE}@{RELEASE}");
    fixture.edit_manifest(|manifest| manifest["allowScripts"] = json!({ wanted.clone(): true }));
    fixture.edit_lockfile(|lockfile| {
        lockfile["packages"]["node_modules/@fake/up"]["hasInstallScript"] = json!(true);
    });
    fixture.staged();
    let args = fs::read_to_string(fixture.log("args")).expect("args");
    assert!(args.lines().any(|a| a == "--ignore-scripts=false"));

    // A dependency that gains an install script is refused before npm runs.
    let other = Fixture::new();
    other.edit_lock(|lock| lock["upstream"]["scripts"] = json!(true));
    other.edit_manifest(|manifest| manifest["allowScripts"] = json!({ wanted.clone(): true }));
    other.edit_lockfile(|lockfile| {
        lockfile["packages"]["node_modules/@fake/up"]["hasInstallScript"] = json!(true);
        lockfile["packages"]["node_modules/dep"]["hasInstallScript"] = json!(true);
    });
    refused(
        other.run_stage(),
        "npm/package-lock.json hasInstallScript",
        Fault::Mismatch,
    );
    assert!(!other.log("args").exists(), "npm never ran");
}

/// Every way a staged tree can drift is refused by `verify-stage` and by the
/// POSIX verifier, and the refusal names the path.
#[test]
fn drift_after_staging_is_refused_by_both_verifiers() {
    type Mutation = fn(&Path);
    let dep = "lib/node_modules/dep/index.js";
    let cases: [(&str, Mutation, &str, Fault); 7] = [
        (
            "modified file",
            |s| {
                write_file(
                    s.join("lib/node_modules/dep/index.js"),
                    "module.exports = 5;\n",
                )
                .unwrap();
            },
            dep,
            Fault::Modified,
        ),
        (
            "added file",
            |s| {
                write_file(s.join("lib/node_modules/dep/extra.js"), "x").unwrap();
            },
            "lib/node_modules/dep/extra.js",
            Fault::Added,
        ),
        (
            "removed file",
            |s| {
                fs::remove_file(s.join("lib/node_modules/dep/index.js")).unwrap();
            },
            dep,
            Fault::Removed,
        ),
        (
            "retargeted link",
            |s| {
                let link = s.join("bin/up");
                fs::remove_file(&link).unwrap();
                symlink("../lib/node_modules/dep/index.js", link).unwrap();
            },
            "bin/up",
            Fault::Retargeted,
        ),
        (
            "file replaced by an identical-content link",
            |s| {
                let file = s.join("lib/node_modules/dep/index.js");
                fs::rename(&file, s.join("lib/node_modules/dep/real.js")).unwrap();
                symlink("real.js", file).unwrap();
            },
            dep,
            Fault::TypeChanged,
        ),
        (
            "cleared executable bit",
            |s| {
                let binary = s.join("lib/node_modules/@fake/up/bin/up.sh");
                fs::set_permissions(binary, fs::Permissions::from_mode(0o644)).unwrap();
            },
            "lib/node_modules/@fake/up/bin/up.sh",
            Fault::ModeChanged,
        ),
        (
            "added executable bit",
            |s| {
                let file = s.join("lib/node_modules/dep/index.js");
                fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
            },
            dep,
            Fault::ModeChanged,
        ),
    ];

    for (name, mutate, subject, fault) in cases {
        let fixture = Fixture::new();
        let stage = fixture.staged();
        fixture.assert_posix_accepts(format_args!("{name}: baseline"));
        mutate(&stage);
        let (got_subject, got_fault, _more) = refusal(fixture.verify());
        assert_eq!(
            (got_subject.as_str(), got_fault),
            (subject, fault),
            "{name}"
        );
        fixture.assert_posix_refuses(format_args!("{name}: the POSIX verifier accepted it"));
    }
}

#[test]
fn a_refusal_never_echoes_file_content() {
    let fixture = Fixture::new();
    let stage = fixture.staged();
    write_file(
        stage.join("lib/node_modules/dep/index.js"),
        "TOP-SECRET-CONTENT",
    )
    .expect("modify");
    let error = fixture.verify().expect_err("modified file is refused");
    assert!(!error.to_string().contains("TOP-SECRET-CONTENT"));
}

#[test]
fn a_missing_or_corrupt_manifest_is_refused() {
    let fixture = Fixture::new();
    let stage = fixture.staged();
    let sha256 = fs::read_to_string(stage.join("STAGE.sha256")).expect("manifest");

    write_file(stage.join("STAGE.sha256"), "not a manifest\n").expect("corrupt");
    refused(fixture.verify(), "STAGE.sha256", Fault::Malformed);
    write_file(stage.join("STAGE.sha256"), &sha256).expect("restore");
    fixture.verify().expect("restored manifest verifies");

    fs::remove_file(stage.join("STAGE.sha256")).expect("remove manifest");
    refused(fixture.verify(), "STAGE.sha256", Fault::Missing);
    write_file(stage.join("STAGE.sha256"), &sha256).expect("restore");
    fs::remove_file(stage.join("STAGE.links")).expect("remove links");
    refused(fixture.verify(), "STAGE.links", Fault::Missing);

    fs::remove_dir_all(&stage).expect("remove stage");
    refused(fixture.verify(), RUNTIME, Fault::Missing);
}

#[test]
fn malformed_links_manifest_is_refused_by_both_verifiers() {
    let fixture = Fixture::new();
    let stage = fixture.staged();
    let original = fs::read_to_string(stage.join("STAGE.links")).expect("links manifest");
    let exec = "exec\tlib/node_modules/@fake/up/bin/up.sh\n";
    let link = "link\tbin/up\t../lib/node_modules/@fake/up/bin/up.sh\n";
    let cases = [
        (
            "manifest as executable",
            format!("{original}exec\tSTAGE.sha256\n"),
        ),
        ("duplicate executable", format!("{original}{exec}")),
        ("duplicate link", format!("{original}{link}")),
        (
            "extra executable field",
            format!("{original}exec\tlib/node_modules/@fake/up/bin/up.sh\textra\n"),
        ),
        (
            "unterminated final line",
            format!("{original}exec\tSTAGE.sha256"),
        ),
    ];
    for (name, content) in cases {
        write_file(stage.join("STAGE.links"), content).expect("mutate links manifest");
        refused(fixture.verify(), "STAGE.links", Fault::Malformed);
        fixture.assert_posix_refuses(format_args!("{name}: POSIX verifier accepted it"));
    }

    let target = "../lib/node_modules/@fake/up/bin/up.sh\u{85}";
    let link_path = stage.join("bin/up");
    fs::remove_file(&link_path).expect("remove staged link");
    symlink(target, &link_path).expect("link with C1 control in target");
    write_file(
        stage.join("STAGE.links"),
        original.replace(link, &format!("link\tbin/up\t{target}\n")),
    )
    .expect("record link with C1 control");
    refused(fixture.verify(), "STAGE.links", Fault::Malformed);
    fixture.assert_posix_refuses(format_args!(
        "POSIX verifier accepted a C1 control in a link target"
    ));
}

#[test]
fn raw_invalid_bytes_in_manifests_are_refused_by_both_verifiers() {
    use sha2::{Digest as _, Sha256};

    let fixture = Fixture::new();
    let stage = fixture.staged();
    let sha_path = stage.join("STAGE.sha256");
    let sha_original = fs::read(&sha_path).expect("sha256 manifest");
    // A name that is not UTF-8 exists only where the filesystem stores it; a
    // link target is data, so the link half below runs everywhere.
    if stores_raw_byte_names(&stage) {
        let raw_name = b"lib/node_modules/dep/bad\xffname";
        let content = b"invalid UTF-8 path\n";
        write_file(stage.join(OsStr::from_bytes(raw_name)), content).expect("raw named file");
        let mut sha = sha_original.clone();
        sha.extend_from_slice(format!("{:x}  ", Sha256::digest(content)).as_bytes());
        sha.extend_from_slice(raw_name);
        sha.push(b'\n');
        write_file(&sha_path, sha).expect("raw sha256 manifest");
        refused(fixture.verify(), "STAGE.sha256", Fault::Malformed);
        fixture.assert_posix_refuses(format_args!(
            "POSIX verifier accepted invalid UTF-8 in a file path"
        ));

        fs::remove_file(stage.join(OsStr::from_bytes(raw_name))).expect("remove raw named file");
        write_file(&sha_path, sha_original).expect("restore sha256 manifest");
    }
    let link_path = stage.join("bin/up");
    fs::remove_file(&link_path).expect("remove staged link");
    let raw_target = b"../lib/node_modules/@fake/up/bin/up.sh\xff";
    symlink(OsStr::from_bytes(raw_target), &link_path).expect("raw target link");
    let links_path = stage.join("STAGE.links");
    let original = fs::read_to_string(&links_path).expect("links manifest");
    let mut links = original
        .replace("link\tbin/up\t../lib/node_modules/@fake/up/bin/up.sh\n", "")
        .into_bytes();
    links.extend_from_slice(b"link\tbin/up\t");
    links.extend_from_slice(raw_target);
    links.push(b'\n');
    write_file(&links_path, links).expect("raw links manifest");
    refused(fixture.verify(), "STAGE.links", Fault::Malformed);
    fixture.assert_posix_refuses(format_args!(
        "POSIX verifier accepted invalid UTF-8 in a link target"
    ));
}

#[test]
fn a_nul_in_links_manifest_is_refused_by_both_verifiers() {
    let fixture = Fixture::new();
    let stage = fixture.staged();
    let links_path = stage.join("STAGE.links");
    let original = fs::read_to_string(&links_path).expect("links manifest");
    let mut links = original
        .replace("exec\tlib/node_modules/@fake/up/bin/up.sh\n", "")
        .into_bytes();
    links.extend_from_slice(b"exec\tlib/node_modules/@fake/up/bin/up.sh\0\n");
    write_file(&links_path, links).expect("links manifest with NUL");

    refused(fixture.verify(), "STAGE.links", Fault::Malformed);
    fixture.assert_posix_refuses(format_args!("POSIX verifier accepted a NUL byte"));
}

#[test]
fn a_link_outside_the_stage_is_refused_by_both_verifiers() {
    let fixture = Fixture::new();
    let stage = fixture.staged();
    let link = stage.join("bin/up");
    fs::remove_file(&link).expect("remove staged link");
    symlink("../../outside", &link).expect("link outside the stage");
    let manifest = stage.join("STAGE.links");
    let original = fs::read_to_string(&manifest).expect("links manifest");
    write_file(
        &manifest,
        original.replace(
            "link\tbin/up\t../lib/node_modules/@fake/up/bin/up.sh\n",
            "link\tbin/up\t../../outside\n",
        ),
    )
    .expect("record the escaping link target");

    refused(fixture.verify(), "bin/up", Fault::EscapingLink);
    fixture.assert_posix_refuses(format_args!(
        "POSIX verifier accepted an escaping link target"
    ));
}

#[test]
fn a_link_escaping_through_another_link_is_refused_by_both_verifiers() {
    let fixture = Fixture::new();
    let stage = fixture.staged();
    write_file(fixture.out().join("outside"), "external data").expect("external file");
    symlink("..", stage.join("bin/alias")).expect("alias to stage root");
    symlink("alias/../outside", stage.join("bin/escape")).expect("chained escape");
    let manifest = stage.join("STAGE.links");
    let mut links = fs::read_to_string(&manifest).expect("links manifest");
    links.push_str("link\tbin/alias\t..\nlink\tbin/escape\talias/../outside\n");
    write_file(manifest, links).expect("record links");

    refused(fixture.verify(), "bin/escape", Fault::EscapingLink);
    fixture.assert_posix_refuses(format_args!(
        "POSIX verifier followed a chained link outside the stage"
    ));
}

#[test]
fn a_link_that_leaves_and_reenters_the_stage_is_refused() {
    let fixture = Fixture::new();
    let stage = fixture.staged();
    let external = fixture.out().join("external");
    fs::create_dir(&external).expect("external directory");
    symlink("../fakert/lib/package.json", external.join("return")).expect("external return link");
    symlink(".", stage.join("bin/alias")).expect("alias to bin");
    symlink("alias/../../external/return", stage.join("bin/escape"))
        .expect("link that leaves and reenters");
    let manifest = stage.join("STAGE.links");
    let mut links = fs::read_to_string(&manifest).expect("links manifest");
    links.push_str("link\tbin/alias\t.\nlink\tbin/escape\talias/../../external/return\n");
    write_file(manifest, links).expect("record links");

    refused(fixture.verify(), "bin/escape", Fault::EscapingLink);
    fixture.assert_posix_refuses(format_args!(
        "POSIX verifier accepted an external intermediate target"
    ));
}

#[test]
fn a_link_with_a_missing_final_target_is_refused_by_both_verifiers() {
    let fixture = Fixture::new();
    let stage = fixture.staged();
    let link = stage.join("bin/up");
    fs::remove_file(&link).expect("remove staged link");
    symlink("missing", &link).expect("dangling link");
    let manifest = stage.join("STAGE.links");
    let links = fs::read_to_string(&manifest).expect("links manifest");
    write_file(
        manifest,
        links.replace(
            "link\tbin/up\t../lib/node_modules/@fake/up/bin/up.sh\n",
            "link\tbin/up\tmissing\n",
        ),
    )
    .expect("record dangling link");

    refused(fixture.verify(), "bin/up", Fault::EscapingLink);
    fixture.assert_posix_refuses(format_args!("POSIX verifier accepted a dangling link"));
}

#[test]
fn a_regular_file_used_as_a_directory_in_a_link_target_is_refused() {
    for target in [
        "../lib/node_modules/@fake/up/package.json/.",
        "../lib/node_modules/@fake/up/package.json/..",
        "../lib/node_modules/@fake/up/package.json/",
    ] {
        let fixture = Fixture::new();
        let stage = fixture.staged();
        assert!(
            stage
                .join("lib/node_modules/@fake/up/package.json")
                .is_file(),
            "the target's base must be an existing regular file"
        );
        symlink(target, stage.join("bin/odd")).expect("link through a regular file");
        let manifest = stage.join("STAGE.links");
        let mut links = fs::read_to_string(&manifest).expect("links manifest");
        links.push_str("link\tbin/odd\t");
        links.push_str(target);
        links.push('\n');
        write_file(manifest, links).expect("record link");

        refused(fixture.verify(), "bin/odd", Fault::EscapingLink);
        fixture.assert_posix_refuses(format_args!(
            "POSIX verifier accepted a regular file as a directory: {target}"
        ));
    }
}

/// A `readlink -e` that resolves like uutils: it drops `.`, pops `..` and a
/// trailing slash without checking that a component is a directory, so it
/// accepts `file/.` and `file/..` where GNU fails.
const LENIENT_READLINK: &str = "#!/bin/sh\n\
     [ \"$1\" = -e ] && exec realpath -m -- \"$2\"\n\
     exec /usr/bin/readlink \"$@\"\n";

#[test]
fn the_posix_verifier_refuses_a_regular_file_used_as_a_directory_on_a_lenient_readlink() {
    if !posix_verifier_available() {
        return;
    }
    let shims = pohunek_test_support::tempdir().expect("shim dir");
    write_executable(shims.path().join("readlink"), LENIENT_READLINK).expect("readlink shim");
    let path = format!("{}:{TOOL_PATH}", shims.path().display());

    let fixture = Fixture::new();
    fixture.staged();
    assert!(
        fixture.posix_verify_with_path(&path),
        "the lenient readlink must accept an honest stage"
    );

    for target in [
        "../lib/node_modules/@fake/up/package.json/.",
        "../lib/node_modules/@fake/up/package.json/..",
        "../lib/node_modules/@fake/up/package.json/./x",
        "../lib/node_modules/@fake/up/package.json/",
        "../lib/node_modules/@fake/up/package.json//",
    ] {
        let fixture = Fixture::new();
        let stage = fixture.staged();
        symlink(target, stage.join("bin/odd")).expect("link through a regular file");
        let manifest = stage.join("STAGE.links");
        let mut links = fs::read_to_string(&manifest).expect("links manifest");
        links.push_str("link\tbin/odd\t");
        links.push_str(target);
        links.push('\n');
        write_file(manifest, links).expect("record link");

        assert!(
            !fixture.posix_verify_with_path(&path),
            "POSIX verifier accepted a regular file as a directory on a lenient readlink: {target}"
        );
    }
}

#[test]
fn a_symlink_cycle_is_refused_by_both_verifiers() {
    let fixture = Fixture::new();
    let stage = fixture.staged();
    symlink("b", stage.join("bin/a")).expect("first cycle link");
    symlink("a", stage.join("bin/b")).expect("second cycle link");
    let manifest = stage.join("STAGE.links");
    let mut links = fs::read_to_string(&manifest).expect("links manifest");
    links.push_str("link\tbin/a\tb\nlink\tbin/b\ta\n");
    write_file(manifest, links).expect("record links");

    let (_subject, fault, _more) = refusal(fixture.verify());
    assert_eq!(fault, Fault::EscapingLink);
    fixture.assert_posix_refuses(format_args!("POSIX verifier accepted a link cycle"));
}

#[test]
fn a_trailing_newline_in_the_link_target_is_refused_by_the_posix_verifier() {
    let fixture = Fixture::new();
    let stage = fixture.staged();
    let link = stage.join("bin/up");
    fs::remove_file(&link).expect("remove staged link");
    symlink("../lib/node_modules/@fake/up/bin/up.sh\n", &link).expect("newline link");

    assert!(
        fixture.verify().is_err(),
        "Rust verifier accepted a retargeted link"
    );
    fixture.assert_posix_refuses(format_args!(
        "POSIX verifier discarded the target's trailing newline"
    ));
}

#[test]
fn a_stage_below_a_directory_with_a_trailing_newline_still_verifies() {
    let fixture = Fixture::new();
    let stage = fixture.staged();
    let parent = fixture.out().join("parent\n");
    fs::create_dir(&parent).expect("unusual stage parent");
    let moved = parent.join(RUNTIME);
    fs::rename(stage, &moved).expect("move stage");

    verify_stage(&fixture.root(), RUNTIME, &parent).expect("Rust verifier below a newline parent");
    if posix_verifier_available() {
        let status = Command::new("/bin/sh")
            .args(["-c", POSIX_VERIFY, "sh"])
            .arg(moved)
            .env_clear()
            .env("PATH", TOOL_PATH)
            .status()
            .expect("run verifier below a newline parent");
        assert!(status.success(), "the path's trailing newline was lost");
    }
}

#[test]
fn a_symlinked_stage_root_is_refused_by_both_verifiers() {
    let fixture = Fixture::new();
    let stage = fixture.staged();
    let real = fixture.out().join("real-stage");
    fs::rename(&stage, &real).expect("move the stage directory");
    symlink("real-stage", &stage).expect("link the stage root");

    refused(fixture.verify(), RUNTIME, Fault::TypeChanged);
    fixture.assert_posix_refuses(format_args!(
        "POSIX verifier followed a symlinked stage root"
    ));
}

#[test]
fn unsafe_empty_directory_names_are_refused_by_both_verifiers() {
    for name in [
        OsStr::new("bad\\name"),
        OsStr::new("bad\nname"),
        OsStr::new("bad\u{85}name"),
        OsStr::from_bytes(b"bad\xffname"),
    ] {
        let fixture = Fixture::new();
        let stage = fixture.staged();
        if name.to_str().is_none() && !stores_raw_byte_names(&stage) {
            continue;
        }
        fs::create_dir(stage.join(name)).expect("create unsafe empty directory");

        let (_subject, fault, _more) = refusal(fixture.verify());
        assert_eq!(fault, Fault::UnsafeName);
        fixture.assert_posix_refuses(format_args!(
            "POSIX verifier accepted an unsafe empty directory: {name:?}"
        ));
    }
}

#[test]
fn malformed_sha256_manifest_is_refused_by_both_verifiers() {
    use sha2::{Digest as _, Sha256};

    let fixture = Fixture::new();
    let stage = fixture.staged();
    let original = fs::read_to_string(stage.join("STAGE.sha256")).expect("sha256 manifest");
    let content = b"unsafe manifest path\n";
    let digest = format!("{:x}", Sha256::digest(content));
    for unsafe_path in [
        "lib/node_modules/dep/bad\tname",
        "lib/node_modules/dep/bad\u{85}name",
    ] {
        write_file(stage.join(unsafe_path), content).expect("write unsafe named file");
        write_file(
            stage.join("STAGE.sha256"),
            format!("{original}{digest}  {unsafe_path}\n"),
        )
        .expect("mutate sha256 manifest");
        refused(fixture.verify(), "STAGE.sha256", Fault::Malformed);
        fixture.assert_posix_refuses(format_args!("POSIX verifier accepted an unsafe file name"));
        fs::remove_file(stage.join(unsafe_path)).expect("remove unsafe named file");
    }
    let last_line = original.lines().next().expect("at least one file");
    let cases = [
        ("duplicate file", format!("{original}{last_line}\n")),
        (
            "unterminated final line",
            original
                .strip_suffix('\n')
                .expect("terminated manifest")
                .to_owned(),
        ),
    ];
    for (name, content) in cases {
        write_file(stage.join("STAGE.sha256"), content).expect("mutate sha256 manifest");
        refused(fixture.verify(), "STAGE.sha256", Fault::Malformed);
        fixture.assert_posix_refuses(format_args!("{name}: POSIX verifier accepted it"));
    }
}

#[test]
fn a_group_execute_bit_does_not_mean_owner_executable() {
    let fixture = Fixture::new();
    let stage = fixture.staged();
    let file = stage.join("lib/node_modules/dep/index.js");
    fs::set_permissions(file, fs::Permissions::from_mode(0o650)).expect("set group execute only");

    fixture
        .verify()
        .expect("Rust verifier checks only the owner execute bit");
    fixture.assert_posix_accepts(format_args!(
        "POSIX verifier treated group execute as owner execute"
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn a_fifo_listed_as_a_file_is_refused_before_hashing() {
    let fixture = Fixture::new();
    let stage = fixture.staged();
    let path = "lib/node_modules/dep/index.js";
    fs::remove_file(stage.join(path)).expect("remove staged file");
    let created = Command::new("mkfifo")
        .arg(stage.join(path))
        .env_clear()
        .env("PATH", TOOL_PATH)
        .status()
        .expect("create FIFO");
    assert!(created.success(), "mkfifo failed");

    refused(fixture.verify(), path, Fault::SpecialFile);
    let status = Command::new("timeout")
        .args([
            "--kill-after=1s",
            "15s",
            "/bin/sh",
            "-c",
            POSIX_VERIFY,
            "sh",
        ])
        .arg(&stage)
        .env_clear()
        .env("PATH", TOOL_PATH)
        .status()
        .expect("run the bounded POSIX verifier");
    assert_eq!(
        status.code(),
        Some(1),
        "the POSIX verifier must reject the FIFO before sha256sum can block"
    );
}

#[test]
fn a_manifest_symlink_outside_the_stage_is_refused_by_both_verifiers() {
    for name in ["STAGE.sha256", "STAGE.links"] {
        let fixture = Fixture::new();
        let stage = fixture.staged();
        let manifest = stage.join(name);
        let outside = fixture.out().join(format!("outside-{name}"));
        fs::rename(&manifest, &outside).expect("move manifest outside the stage");
        symlink(&outside, &manifest).expect("link to the external manifest");

        refused(fixture.verify(), name, Fault::TypeChanged);
        fixture.assert_posix_refuses(format_args!("{name}: POSIX verifier accepted a link"));
    }
}

#[test]
fn a_directory_in_place_of_a_manifest_is_refused_by_both_verifiers() {
    for name in ["STAGE.sha256", "STAGE.links"] {
        let fixture = Fixture::new();
        let stage = fixture.staged();
        let manifest = stage.join(name);
        fs::remove_file(&manifest).expect("remove manifest");
        fs::create_dir(&manifest).expect("replace manifest with directory");

        refused(fixture.verify(), name, Fault::TypeChanged);
        fixture.assert_posix_refuses(format_args!("{name}: POSIX verifier accepted a directory"));
    }
}

#[test]
fn a_stage_built_from_another_npm_project_is_refused() {
    let fixture = Fixture::new();
    fixture.staged();
    let path = fixture.npm_dir().join("package-lock.json");
    let mut bytes = fs::read(&path).expect("lockfile");
    bytes.push(b'\n');
    write_file(&path, bytes).expect("edit committed lockfile");
    refused(fixture.verify(), "lib/package-lock.json", Fault::Mismatch);
}

#[test]
fn a_tree_that_cannot_be_recorded_faithfully_is_refused_at_staging() {
    let escape_cases: [(&str, &str); 2] = [("absolute", "/etc/passwd"), ("parent", "../../../x")];
    for (name, target) in escape_cases {
        let fixture = Fixture::new();
        symlink(target, fixture.tree().join("node_modules").join("evil")).expect("link");
        let (subject, fault, _more) = refusal(fixture.run_stage());
        assert_eq!(
            (subject.as_str(), fault),
            ("lib/node_modules/evil", Fault::EscapingLink),
            "{name}"
        );
        assert!(!fixture.stage().exists(), "{name}: nothing is left behind");
    }

    let fixture = Fixture::new();
    write_file(
        fixture
            .tree()
            .join("node_modules")
            .join("dep")
            .join("a\nb.js"),
        "x",
    )
    .expect("odd name");
    let (_subject, fault, _more) = refusal(fixture.run_stage());
    assert_eq!(fault, Fault::UnsafeName);
}

#[test]
fn a_banner_other_than_the_locked_release_fails_and_leaves_no_stage() {
    let fixture = Fixture::new();
    fixture.write_runtime(&banner_script("fake-cli 9.9.9"));
    match fixture.run_stage() {
        Err(XtaskError::UpstreamStage(StageError::Banner { expected, actual })) => {
            assert_eq!(expected, BANNER);
            assert!(actual.contains("9.9.9"));
        }
        other => panic!("expected a banner refusal, got {other:?}"),
    }
    assert!(!fixture.stage().exists());
    assert_eq!(
        fixture.out().read_dir().unwrap().count(),
        0,
        "scratch is removed"
    );
}

/// Regression: a runtime that writes into its own install while it prints
/// its banner would also break the isolated run, so staging refuses it.
#[test]
fn a_runtime_that_writes_into_its_install_during_the_probe_is_refused() {
    let fixture = Fixture::new();
    fixture.write_runtime(&format!(
        "#!/bin/sh\necho scribble > \"$(dirname \"$0\")/touched\"\necho '{BANNER}'\n"
    ));
    refused(fixture.run_stage(), "bin/touched", Fault::Added);
    assert!(!fixture.stage().exists());
}

#[cfg(target_os = "linux")]
fn process_is_running(pid: u32) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    stat.rsplit_once(") ")
        .and_then(|(_identity, fields)| fields.chars().next())
        .is_some_and(|state| state != 'Z' && state != 'X')
}

#[cfg(target_os = "linux")]
fn assert_background_process_stopped(pid_file: &Path) {
    let pid: u32 = fs::read_to_string(pid_file)
        .expect("background process PID")
        .trim()
        .parse()
        .expect("numeric PID");
    pohunek_test_support::wait::poll_until("background process group cleanup", || {
        (!process_is_running(pid)).then_some(())
    });
}

#[cfg(target_os = "linux")]
#[test]
fn a_successful_install_kills_background_processes_in_its_group() {
    let fixture = Fixture::new();
    fixture.write_shim(&format!(
        "sleep 120 & printf '%s\\n' \"$!\" > '{}'",
        fixture.log("npm-child").display()
    ));
    fixture.staged();
    assert_background_process_stopped(&fixture.log("npm-child"));
}

#[cfg(target_os = "linux")]
#[test]
fn a_successful_probe_kills_background_stdout_holders() {
    let fixture = Fixture::new();
    fixture.write_runtime(&format!(
        "#!/bin/sh\nsleep 120 & printf '%s\\n' \"$!\" > '{}'\necho '{BANNER}'\n",
        fixture.log("probe-child").display()
    ));
    fixture.staged();
    assert_background_process_stopped(&fixture.log("probe-child"));
}

#[cfg(target_os = "linux")]
#[test]
fn an_escaped_stdout_holder_cannot_extend_the_probe_deadline() {
    let fixture = Fixture::new();
    let pid_file = fixture.log("escaped-probe-child");
    fs::create_dir_all(pid_file.parent().expect("log parent")).expect("log directory");
    let mut command = Command::new("/bin/sh");
    command.arg("-c").arg(format!(
        "/usr/bin/setsid /bin/sh -c 'printf \"%s\\n\" \"$$\" > \"{pid}\"; exec /bin/sleep 5' & \
         while [ ! -f '{pid}' ]; do :; done; printf 'banner\\n'",
        pid = pid_file.display()
    ));
    // timing-allowed: #150 a real subprocess deadline cannot use virtual time.
    let result = run_bounded(
        &mut command,
        Duration::from_secs(1),
        true,
        4096,
        "fakert",
        "test probe",
    );
    let pid: i32 = fs::read_to_string(&pid_file)
        .expect("escaped process PID")
        .trim()
        .parse()
        .expect("numeric PID");
    let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
    assert_background_process_stopped(&pid_file);

    match result {
        Err(XtaskError::UpstreamStage(StageError::Command {
            runtime,
            step,
            outcome,
        })) => {
            assert_eq!(
                (runtime.as_str(), step, outcome),
                ("fakert", "test probe", Outcome::TimedOut)
            );
        }
        other => panic!("expected a bounded probe timeout, got {other:?}"),
    }
}

/// Names of the variables `npm ci` receives. The shim drops `PWD`, `SHLVL` and
/// `_`, which the shell running it adds on its own.
const NPM_ENV_NAMES: [&str; 14] = [
    "HOME",
    "PATH",
    "TMPDIR",
    "npm_config_cache",
    "npm_config_fetch_retries",
    "npm_config_fetch_retry_factor",
    "npm_config_fetch_retry_maxtimeout",
    "npm_config_fetch_retry_mintimeout",
    "npm_config_fetch_timeout",
    "npm_config_globalconfig",
    "npm_config_logs_dir",
    "npm_config_registry",
    "npm_config_update_notifier",
    "npm_config_userconfig",
];

/// Shell lines of a shim that counts its runs in `attempts` and fails with
/// `failure` on the attempts `should_fail` selects, before it installs.
fn counting_shim(attempts: &Path, fail_when: &str, failure: &str) -> String {
    format!(
        "count=$(cat '{attempts}' 2>/dev/null || echo 0)\n\
         count=$((count + 1))\n\
         printf '%s\\n' \"$count\" > '{attempts}'\n\
         if {fail_when}; then\n{failure}\nfi",
        attempts = attempts.display(),
    )
}

/// The attempts a counting shim ran.
fn attempts_run(fixture: &Fixture) -> u32 {
    fs::read_to_string(fixture.log("attempts"))
        .expect("the shim counted its runs")
        .trim()
        .parse()
        .expect("numeric count")
}

/// The `npm ci` failure of a staging that did not succeed.
fn npm_ci_failure(result: Result<StageSummary, XtaskError>) -> StageError {
    match result {
        Err(XtaskError::UpstreamStage(error)) => error,
        other => panic!("expected an npm ci failure, got {other:?}"),
    }
}

#[test]
fn a_failing_install_reports_npm_and_leaves_nothing() {
    let fixture = Fixture::new();
    fixture.write_shim(&counting_shim(&fixture.log("attempts"), "true", "exit 3"));
    let (result, diagnostics) = fixture.run_stage_with_limit(INSTALL_TIMEOUT);
    assert_eq!(
        npm_ci_failure(result).to_string(),
        format!("npm ci of `{RUNTIME}` exited with code 3")
    );
    // Without a network code in npm's log the failure is not transient.
    assert_eq!(attempts_run(&fixture), 1);
    assert!(diagnostics.contains("npm wrote no debug log"));
    assert_eq!(fixture.out().read_dir().unwrap().count(), 0);
}

#[test]
fn a_stalled_install_is_cut_at_the_limit_and_its_log_names_the_package() {
    let fixture = Fixture::new();
    fixture.write_shim(
        "printf '%s\\n' '7 silly tarball no local data for dep@https://registry.example.test/dep/-/dep-4.5.6.tgz' \
           > \"$npm_config_logs_dir/2026-debug-0.log\"\n\
         sleep 600",
    );
    let (result, diagnostics) = fixture.run_stage_with_limit(Duration::from_secs(2));
    assert_eq!(
        npm_ci_failure(result).to_string(),
        format!("npm ci of `{RUNTIME}` exceeded its time limit")
    );
    assert!(
        diagnostics.contains(&format!(
            "[{RUNTIME}] npm ci attempt 1 of {NPM_CI_ATTEMPTS} failed: npm ci of `{RUNTIME}` exceeded its time limit"
        )),
        "the failed attempt is named with its runtime: {diagnostics}"
    );
    assert!(
        diagnostics.contains("[fakert] 7 silly tarball no local data for dep@https://registry.example.test/dep/-/dep-4.5.6.tgz"),
        "the log tail names what npm was fetching: {diagnostics}"
    );
    assert!(
        !diagnostics.contains("attempt 2"),
        "a timeout is not retried: {diagnostics}"
    );
}

#[test]
fn a_network_failure_is_retried_and_the_retry_replaces_the_failed_attempt() {
    let fixture = Fixture::new();
    fixture.write_shim(&counting_shim(
        &fixture.log("attempts"),
        "[ \"$count\" -eq 1 ]",
        "  touch stray-file\n\
           printf '%s\\n' '1 error code EIDLETIMEOUT' > \"$npm_config_logs_dir/2026-debug-0.log\"\n\
           exit 1",
    ));
    let (result, diagnostics) = fixture.run_stage_with_limit(INSTALL_TIMEOUT);
    result.expect("the second attempt stages");
    assert_eq!(attempts_run(&fixture), 2);
    assert!(diagnostics.contains(&format!(
        "[{RUNTIME}] npm ci attempt 1 of {NPM_CI_ATTEMPTS} failed"
    )));
    assert!(
        diagnostics.contains("[fakert] 1 error code EIDLETIMEOUT"),
        "the failed attempt's log tail is printed: {diagnostics}"
    );
    assert!(
        !fixture.stage().join("lib").join("stray-file").exists(),
        "the second attempt starts from the committed project"
    );
    fixture.verify().expect("the retried stage verifies");
}

#[test]
fn a_persistent_network_failure_stops_after_the_attempt_budget() {
    let fixture = Fixture::new();
    fixture.write_shim(&counting_shim(
        &fixture.log("attempts"),
        "true",
        "  printf '%s\\n' '1 error code EIDLETIMEOUT' > \"$npm_config_logs_dir/2026-debug-0.log\"\n\
           exit 1",
    ));
    let (result, diagnostics) = fixture.run_stage_with_limit(INSTALL_TIMEOUT);
    assert_eq!(
        npm_ci_failure(result).to_string(),
        format!("npm ci of `{RUNTIME}` exited with code 1")
    );
    assert_eq!(attempts_run(&fixture), NPM_CI_ATTEMPTS);
    for attempt in 1..=NPM_CI_ATTEMPTS {
        assert!(
            diagnostics.contains(&format!(
                "[{RUNTIME}] npm ci attempt {attempt} of {NPM_CI_ATTEMPTS} failed"
            )),
            "attempt {attempt} is reported: {diagnostics}"
        );
    }
    assert_eq!(fixture.out().read_dir().unwrap().count(), 0);
}

#[test]
fn a_failure_without_a_network_code_is_not_retried() {
    let fixture = Fixture::new();
    fixture.write_shim(&counting_shim(
        &fixture.log("attempts"),
        "true",
        "  printf '%s\\n' '1 error code E404' > \"$npm_config_logs_dir/2026-debug-0.log\"\n\
           exit 1",
    ));
    let (result, diagnostics) = fixture.run_stage_with_limit(INSTALL_TIMEOUT);
    npm_ci_failure(result);
    assert_eq!(attempts_run(&fixture), 1);
    assert!(!diagnostics.contains("attempt 2"), "{diagnostics}");
}

/// Lockfile key of the optional package of the host platform.
const HOST_OPTIONAL: &str = "node_modules/@fake/up-host";

/// The host in the spelling of npm's `os`, `cpu` and `libc` package fields.
struct HostPlatform {
    os: &'static str,
    cpu: &'static str,
    libc: &'static str,
}

fn host_platform() -> HostPlatform {
    HostPlatform {
        os: if cfg!(target_os = "macos") {
            "darwin"
        } else {
            std::env::consts::OS
        },
        cpu: match std::env::consts::ARCH {
            "x86_64" => "x64",
            "aarch64" => "arm64",
            other => other,
        },
        libc: if cfg!(target_env = "musl") {
            "musl"
        } else {
            "glibc"
        },
    }
}

/// Adds the host's optional package to the lockfile and the prebuilt install
/// tree, plus lockfile entries of packages npm skips on this host by design;
/// none of those is in the tree.
fn add_optional_packages(fixture: &Fixture) {
    let host = host_platform();
    let entry = |name: &str, platform: Value| {
        let mut entry = json!({
            "version": RELEASE,
            "resolved": format!("{REGISTRY}{name}/-/pkg-{RELEASE}.tgz"),
            "integrity": sri('C'),
            "optional": true
        });
        entry
            .as_object_mut()
            .expect("entry object")
            .extend(platform.as_object().expect("platform object").clone());
        entry
    };
    let other_libc = if host.libc == "musl" { "glibc" } else { "musl" };
    fixture.edit_lockfile(|lockfile| {
        let packages = lockfile["packages"].as_object_mut().expect("packages");
        // npm reports no libc outside Linux and skips a package that names one.
        let mut host_fields = json!({"os": [host.os], "cpu": [host.cpu]});
        if host.os == "linux" {
            host_fields["libc"] = json!([host.libc]);
        }
        packages.insert(HOST_OPTIONAL.into(), entry("up-host", host_fields));
        packages.insert(
            "node_modules/@fake/up-other-os".into(),
            entry("up-other-os", json!({"os": ["plan9"], "cpu": [host.cpu]})),
        );
        packages.insert(
            "node_modules/@fake/up-blocked-os".into(),
            entry("up-blocked-os", json!({"os": [format!("!{}", host.os)]})),
        );
        packages.insert(
            "node_modules/@fake/up-other-cpu".into(),
            entry("up-other-cpu", json!({"cpu": ["vax"]})),
        );
        packages.insert(
            "node_modules/@fake/up-no-platform".into(),
            entry("up-no-platform", json!({})),
        );
        if host.os != "linux" {
            packages.insert(
                "node_modules/@fake/up-libc-off-linux".into(),
                entry("up-libc-off-linux", json!({"libc": ["glibc"]})),
            );
        }
        if host.os == "linux" {
            packages.insert(
                "node_modules/@fake/up-other-libc".into(),
                entry(
                    "up-other-libc",
                    json!({"os": ["linux"], "libc": [other_libc]}),
                ),
            );
        }
    });
    let package = fixture.tree().join(HOST_OPTIONAL);
    fs::create_dir_all(&package).expect("host package dir");
    write_file(
        package.join("package.json"),
        json!({"name": "@fake/up-host", "version": RELEASE}).to_string(),
    )
    .expect("host package.json");
}

/// A shim that installs the tree without the host's optional package, and
/// exits 0 as npm does when that fetch fails, while `skip_when` holds.
fn write_skipping_shim(fixture: &Fixture, skip_when: &str) {
    let skipping = format!(
        "  cp -R '{tree}/node_modules' node_modules\n\
           rm -rf node_modules/{package}\n\
           exit 0",
        tree = fixture.tree().display(),
        package = HOST_OPTIONAL.trim_start_matches("node_modules/"),
    );
    fixture.write_shim(&counting_shim(
        &fixture.log("attempts"),
        skip_when,
        &skipping,
    ));
}

#[test]
fn an_optional_package_of_the_host_that_is_present_stages_on_the_first_attempt() {
    let fixture = Fixture::new();
    add_optional_packages(&fixture);
    write_skipping_shim(&fixture, "false");
    let (result, diagnostics) = fixture.run_stage_with_limit(INSTALL_TIMEOUT);
    result.expect("a complete install stages");
    assert_eq!(attempts_run(&fixture), 1);
    assert!(diagnostics.is_empty(), "{diagnostics}");
    fixture.verify().expect("the stage verifies");
}

#[test]
fn a_skipped_optional_package_is_retried_until_an_attempt_installs_it() {
    let fixture = Fixture::new();
    add_optional_packages(&fixture);
    write_skipping_shim(&fixture, "[ \"$count\" -le 2 ]");
    let (result, diagnostics) = fixture.run_stage_with_limit(INSTALL_TIMEOUT);
    result.expect("the third attempt installs the package");
    assert_eq!(attempts_run(&fixture), 3);
    for attempt in 1..=2 {
        assert!(
            diagnostics.contains(&format!(
                "[{RUNTIME}] npm ci attempt {attempt} of {NPM_CI_ATTEMPTS} failed: \
                 npm ci of `{RUNTIME}` exited 0 without installing `{HOST_OPTIONAL}`"
            )),
            "attempt {attempt} names the package: {diagnostics}"
        );
    }
    fixture.verify().expect("the retried stage verifies");
}

#[test]
fn an_optional_package_that_stays_skipped_fails_naming_it_and_the_platform() {
    let fixture = Fixture::new();
    add_optional_packages(&fixture);
    write_skipping_shim(&fixture, "true");
    let (result, diagnostics) = fixture.run_stage_with_limit(INSTALL_TIMEOUT);
    let error = npm_ci_failure(result);
    let platform = host_platform();
    assert_eq!(
        error.to_string(),
        format!(
            "npm ci of `{RUNTIME}` exited 0 without installing `{HOST_OPTIONAL}`, \
             the optional package the lockfile lists for {}-{}",
            platform.os, platform.cpu
        )
    );
    assert_eq!(attempts_run(&fixture), NPM_CI_ATTEMPTS);
    assert!(
        diagnostics.contains(&format!(
            "attempt {NPM_CI_ATTEMPTS} of {NPM_CI_ATTEMPTS} failed"
        )),
        "{diagnostics}"
    );
    assert_eq!(fixture.out().read_dir().unwrap().count(), 0);
}

#[test]
fn an_existing_stage_is_never_overwritten() {
    let fixture = Fixture::new();
    let stage = fixture.staged();
    fixture.verify().expect("first stage verifies");

    refused(fixture.run_stage(), RUNTIME, Fault::AlreadyExists);
    fixture.verify().expect("the existing stage is untouched");
    assert!(stage.join("STAGE.sha256").is_file());

    fs::remove_dir_all(&stage).expect("remove");
    fs::create_dir(&stage).expect("empty destination");
    fixture
        .run_stage()
        .expect("an empty destination is replaced");
    fixture.verify().expect("restaged tree verifies");
}

#[test]
fn a_native_digest_pin_is_checked_for_this_platform() {
    let key = host_key().expect("tests run on a platform with a pinned key");
    let script = banner_script(BANNER);
    let digest = {
        use sha2::{Digest as _, Sha256};
        format!("{:x}", Sha256::digest(script.as_bytes()))
    };

    let fixture = Fixture::new();
    fixture.edit_lock(|lock| lock["upstream"]["sha256"] = json!({ key: digest.clone() }));
    fixture.staged();
    fixture.verify().expect("the pinned binary verifies");

    let wrong = Fixture::new();
    wrong.edit_lock(|lock| lock["upstream"]["sha256"] = json!({ key: "0".repeat(64) }));
    refused(
        wrong.run_stage(),
        &format!("upstream.sha256.{key}"),
        Fault::Mismatch,
    );

    let missing = Fixture::new();
    missing.edit_lock(|lock| lock["upstream"]["sha256"] = json!({ "plan9-mips": digest.clone() }));
    refused(
        missing.run_stage(),
        &format!("upstream.sha256.{key}"),
        Fault::Unpinned,
    );
}

#[test]
fn a_release_other_than_the_locked_one_is_refused_after_install() {
    let fixture = Fixture::new();
    write_file(
        fixture.tree().join("node_modules/@fake/up/package.json"),
        json!({"name": PACKAGE, "version": "1.2.4"}).to_string(),
    )
    .expect("package.json");
    refused(fixture.run_stage(), "installed release", Fault::Mismatch);

    let fixture = Fixture::new();
    write_file(
        fixture.tree().join("node_modules/.package-lock.json"),
        json!({"packages": {"node_modules/@fake/up": {
            "version": RELEASE, "integrity": sri('C')
        }}})
        .to_string(),
    )
    .expect("hidden lockfile");
    refused(fixture.run_stage(), "installed integrity", Fault::Mismatch);
}

type Edit = fn(&Fixture);
type Case<'a> = (&'a str, Edit, &'a str, Fault);

/// Applies each edit to a fresh fixture and requires the refusal before npm
/// runs and before any stage exists.
fn assert_refused_before_npm(cases: Vec<Case<'_>>) {
    for (name, edit, subject, fault) in cases {
        let fixture = Fixture::new();
        edit(&fixture);
        let (got_subject, got_fault, _more) = refusal(fixture.run_stage());
        assert_eq!(
            (got_subject.as_str(), got_fault),
            (subject, fault),
            "{name}"
        );
        assert!(!fixture.log("args").exists(), "{name}: npm ran");
        assert!(!fixture.stage().exists(), "{name}: a stage was created");
    }
}

#[test]
fn a_lock_that_does_not_pin_an_npm_release_is_refused_before_npm_runs() {
    let cases: Vec<Case<'_>> = vec![
        (
            "no integrity",
            |f| {
                f.edit_lock(|l| {
                    l["upstream"].as_object_mut().unwrap().remove("integrity");
                });
            },
            "upstream.integrity",
            Fault::Missing,
        ),
        (
            "truncated integrity",
            |f| {
                f.edit_lock(|l| l["upstream"]["integrity"] = json!("sha512-AAAA"));
            },
            "upstream.integrity",
            Fault::Malformed,
        ),
        (
            "sha1 integrity",
            |f| {
                f.edit_lock(|l| {
                    l["upstream"]["integrity"] = json!("sha1-AAAAAAAAAAAAAAAAAAAAAAAAAAA=");
                });
            },
            "upstream.integrity",
            Fault::Malformed,
        ),
        (
            "not an npm lock",
            |f| {
                f.edit_lock(|l| {
                    l["upstream"].as_object_mut().unwrap().remove("npm");
                });
            },
            "upstream.npm",
            Fault::Unsupported,
        ),
        (
            "other lock schema",
            |f| {
                f.edit_lock(|l| l["schema"] = json!(2));
            },
            "lock.schema",
            Fault::Unsupported,
        ),
        (
            "other runtime",
            |f| {
                f.edit_lock(|l| l["runtime"] = json!("other"));
            },
            "lock.runtime",
            Fault::Mismatch,
        ),
        (
            "no banner",
            |f| {
                f.edit_lock(|l| {
                    l["upstream"]
                        .as_object_mut()
                        .unwrap()
                        .remove("version_output");
                });
            },
            "upstream.version_output",
            Fault::Missing,
        ),
        (
            "banner without release",
            |f| {
                f.edit_lock(|l| l["upstream"]["version_output"] = json!("fake-cli"));
            },
            "upstream.version_output",
            Fault::Malformed,
        ),
    ];
    assert_refused_before_npm(cases);
}

#[test]
fn a_lockfile_that_does_not_pin_the_locked_release_is_refused_before_npm_runs() {
    let cases: Vec<Case<'_>> = vec![
        (
            "lockfile integrity differs",
            |f| {
                f.edit_lockfile(|l| {
                    l["packages"]["node_modules/@fake/up"]["integrity"] = json!(sri('D'));
                });
            },
            "upstream.integrity",
            Fault::Mismatch,
        ),
        (
            "lockfile release differs",
            |f| {
                f.edit_lockfile(|l| {
                    l["packages"]["node_modules/@fake/up"]["version"] = json!("1.2.4");
                });
            },
            "npm/package-lock.json release",
            Fault::Mismatch,
        ),
        (
            "dependency without integrity",
            |f| {
                f.edit_lockfile(|l| {
                    l["packages"]["node_modules/dep"]
                        .as_object_mut()
                        .unwrap()
                        .remove("integrity");
                });
            },
            "npm/package-lock.json node_modules/dep",
            Fault::Missing,
        ),
        (
            "dependency from another host",
            |f| {
                f.edit_lockfile(|l| {
                    l["packages"]["node_modules/dep"]["resolved"] =
                        json!("https://mirror.example.test/dep.tgz");
                });
            },
            "npm/package-lock.json resolved",
            Fault::Unsupported,
        ),
        (
            "dependency over http",
            |f| {
                f.edit_lockfile(|l| {
                    l["packages"]["node_modules/dep"]["resolved"] =
                        json!("http://registry.example.test/dep.tgz");
                });
            },
            "npm/package-lock.json node_modules/dep",
            Fault::Unsupported,
        ),
    ];
    assert_refused_before_npm(cases);
}

#[test]
fn an_npm_manifest_that_does_not_pin_exactly_is_refused_before_npm_runs() {
    let cases: Vec<Case<'_>> = vec![
        (
            "floating extra dependency",
            |f| {
                f.edit_manifest(|m| m["dependencies"]["extra"] = json!("^1.0.0"));
            },
            "npm/package.json",
            Fault::Mismatch,
        ),
        (
            "scripts allowed without the lock saying so",
            |f| {
                f.edit_manifest(|m| m["allowScripts"] = json!({"@fake/up@1.2.3": true}));
            },
            "npm/package.json allowScripts",
            Fault::Mismatch,
        ),
        (
            "old lockfile format",
            |f| {
                f.edit_lockfile(|l| l["lockfileVersion"] = json!(2));
            },
            "npm/package-lock.json lockfileVersion",
            Fault::Unsupported,
        ),
    ];
    assert_refused_before_npm(cases);
}

/// The Hermes lock selects the provisioner kind by its data: the lock and its
/// in-repository provisioner are accepted, verification looks for a stage,
/// and a stage path at which uv would write a `#!/bin/sh` trampoline is
/// refused before the network provisioner runs.
#[test]
fn the_hermes_lock_is_staged_by_its_provisioner_at_a_direct_shebang_path() {
    let root = pohunek_test_support::workspace_root();
    let lock = read_lock(&root, "hermes").expect("the Hermes lock is a stageable shape");
    check_inputs(&root, "hermes", &lock).expect("the lock names the committed provisioner");
    let out = pohunek_test_support::tempdir().expect("out");
    refused(
        verify_stage(&root, "hermes", out.path()),
        "hermes",
        Fault::Missing,
    );

    let tools = Tools {
        npm: None,
        path: TOOL_PATH.into(),
        install_limit: INSTALL_TIMEOUT,
    };
    // uv wraps a shebang line longer than 127 bytes, or one with a space.
    for unusable in [
        out.path().join("x".repeat(128)),
        out.path().join("with space"),
    ] {
        refused(
            stage_upstream(&root, "hermes", &unusable, &tools, &mut io::sink()),
            "out",
            Fault::IndirectShebang,
        );
        assert!(
            !unusable.join("hermes").exists(),
            "nothing was provisioned at {}",
            unusable.display()
        );
    }
}

#[test]
fn a_runtime_name_cannot_leave_the_compat_directory() {
    let root = pohunek_test_support::workspace_root();
    for name in ["", "../x", "a/b", "Pi", "pi "] {
        refused(read_lock(&root, name), "runtime", Fault::Malformed);
    }
}

/// Every official package must pin its upstream release the way this command
/// stages it; a new `runtime-packages/<runtime>` without pins fails here.
#[test]
fn every_official_runtime_package_has_a_consistent_upstream_pin() {
    let root = pohunek_test_support::workspace_root();
    let mut checked = 0;
    for entry in fs::read_dir(root.join("runtime-packages")).expect("runtime-packages") {
        let entry = entry.expect("entry");
        if !entry.file_type().expect("type").is_dir() {
            continue;
        }
        let runtime = entry.file_name().into_string().expect("utf-8 name");
        let lock = read_lock(&root, &runtime).unwrap_or_else(|e| panic!("{runtime}: {e}"));
        check_inputs(&root, &runtime, &lock).unwrap_or_else(|e| panic!("{runtime}: {e}"));
        checked += 1;
    }
    assert!(checked >= 3, "the official packages were found");
}

// ---------------------------------------------------------------------------
// Provisioned runtimes
// ---------------------------------------------------------------------------

const PROVISIONED: &str = "fakepy";
const PROVISIONED_BINARY: &str = "fakepy";
const PROVISIONER: &str = "provision-fakepy";

/// Entrypoint body run by the fixture interpreter: it requires the bytecode
/// switch every consumer of a provisioned stage sets, then prints the banner
/// and a diagnostic line after it, as Hermes does.
const ENTRY_BODY: &str = "[ \"${PYTHONDONTWRITEBYTECODE-}\" = 1 ] || exit 9\n\
                          printf '%s\\n' 'fake-py 1.2.3' 'Install directory: elsewhere'\n";

/// A throwaway repository root with one runtime whose lock selects a
/// provisioner. The provisioner is a shell script in `scripts/` that builds
/// the layout the real one does: a copy of `/bin/sh` as `venv/bin/python` and
/// an entrypoint whose direct shebang names it, the same interpreter trick as
/// the fake agents of the upgrade test.
struct Provisioned {
    dir: TempDir,
}

impl Provisioned {
    fn new() -> Self {
        let fixture = Self {
            dir: pohunek_test_support::tempdir().expect("fixture root"),
        };
        fixture.write_lock(&json!({
            "schema": 1,
            "package": "pohunek.runtime.fakepy",
            "runtime": PROVISIONED,
            "upstream": {
                "kind": "provisioner",
                "provisioner": format!("scripts/{PROVISIONER}"),
                "release": RELEASE,
                "binary": PROVISIONED_BINARY,
                "version_output": "fake-py {release}"
            },
            "supported": {"min": "1.0.0", "below": "2.0.0"}
        }));
        fixture.write_provisioner("", ENTRY_BODY, "");
        fs::create_dir_all(fixture.dir.path().join("log")).expect("log dir");
        fixture
    }

    fn root(&self) -> PathBuf {
        self.dir.path().join("repo")
    }

    fn out(&self) -> PathBuf {
        self.dir.path().join("out")
    }

    fn stage(&self) -> PathBuf {
        self.out().join(PROVISIONED)
    }

    fn log(&self, name: &str) -> PathBuf {
        self.dir.path().join("log").join(name)
    }

    fn script(&self) -> PathBuf {
        self.root().join("scripts").join(PROVISIONER)
    }

    fn lock_path(&self) -> PathBuf {
        self.root()
            .join("compat")
            .join(PROVISIONED)
            .join("compatibility-lock.json")
    }

    fn write_lock(&self, lock: &Value) {
        let path = self.lock_path();
        fs::create_dir_all(path.parent().expect("lock dir")).expect("lock dir");
        write_file(path, serde_json::to_vec_pretty(lock).expect("json")).expect("write lock");
    }

    fn edit_lock(&self, edit: impl FnOnce(&mut Value)) {
        let mut lock: Value =
            serde_json::from_slice(&fs::read(self.lock_path()).expect("read lock"))
                .expect("lock json");
        edit(&mut lock);
        self.write_lock(&lock);
    }

    /// Writes the provisioner. `shebang` replaces the direct `#!<python>`
    /// line of the entrypoint when not empty; `extra` runs after the layout
    /// is built.
    fn write_provisioner(&self, shebang: &str, entry_body: &str, extra: &str) {
        let shebang = if shebang.is_empty() {
            "#!$root/venv/bin/python"
        } else {
            shebang
        };
        let script = [
            "#!/bin/sh\nset -eu\n",
            "env | sed 's/=.*//' | sort > \"$(dirname \"$0\")/../../log/env-names\"\n",
            "root=$1\n[ ! -e \"$root\" ] || exit 4\nmkdir -m 0700 \"$root\"\n",
            "mkdir -p \"$root/venv/bin\" \"$root/venv/lib/site\"\n",
            &copy_shell("$root/venv/bin/python"),
            "{ printf '%s\\n' \"",
            shebang,
            "\"; cat <<'ENTRY'\n",
            entry_body,
            "ENTRY\n} > \"$root/venv/bin/fakepy\"\n",
            "chmod 0755 \"$root/venv/bin/fakepy\"\n",
            "printf 'payload\\n' > \"$root/venv/lib/site/module.py\"\n",
            extra,
            "\nprintf '%s\\n' \"$root/venv/bin/fakepy\"\n",
        ]
        .concat();
        fs::create_dir_all(self.root().join("scripts")).expect("scripts dir");
        write_executable(self.script(), script).expect("provisioner");
    }

    fn run_stage(&self) -> Result<StageSummary, XtaskError> {
        stage_upstream(
            &self.root(),
            PROVISIONED,
            &self.out(),
            &provisioner_tools(),
            &mut io::sink(),
        )
    }

    fn staged(&self) -> PathBuf {
        self.run_stage().expect("stage the provisioned runtime");
        self.stage()
    }

    fn verify(&self) -> Result<crate::upstream_stage::StageSummary, XtaskError> {
        verify_stage(&self.root(), PROVISIONED, &self.out())
    }

    fn assert_nothing_left(&self, context: &str) {
        let left: Vec<_> = fs::read_dir(self.out())
            .map(|entries| {
                entries
                    .map(|entry| entry.expect("entry").file_name())
                    .collect()
            })
            .unwrap_or_default();
        assert!(left.is_empty(), "{context}: left {left:?}");
    }
}

/// Provisioner commands that copy the host shell to `destination` (a shell
/// word) as a launchable interpreter image.
///
/// macOS 27 kills a copy of a platform binary on launch. The copy is probed by
/// running it, and only a copy that fails the probe is re-signed ad hoc, the
/// signature every non-platform executable on macOS carries; the provisioner
/// fails when `codesign` cannot help, and a host whose copy runs never calls it.
fn copy_shell(destination: &str) -> String {
    format!(
        "cp /bin/sh \"{destination}\"\n\
         \"{destination}\" -c : 2>/dev/null || codesign --force --sign - \"{destination}\"\n"
    )
}

/// Tools of a provisioned stage: no npm, the fixture's tool search path.
fn provisioner_tools() -> Tools {
    Tools {
        npm: None,
        path: TOOL_PATH.into(),
        install_limit: INSTALL_TIMEOUT,
    }
}

/// Runs the documented POSIX verifier on `stage`; `None` on a host whose
/// userland cannot run it (see [`posix_verifier_available`]).
fn posix_verdict(stage: &Path) -> Option<bool> {
    posix_verifier_available().then(|| {
        Command::new("/bin/sh")
            .args(["-c", POSIX_VERIFY, "sh"])
            .arg(stage)
            .env_clear()
            .env("PATH", TOOL_PATH)
            .status()
            .expect("run the POSIX verifier")
            .success()
    })
}

/// Rewrites the `STAGE.sha256` line of `path` to its current digest, so a
/// refusal comes from a check other than the byte manifest.
fn rerecord(stage: &Path, path: &str) {
    use sha2::{Digest as _, Sha256};
    let digest = format!(
        "{:x}",
        Sha256::digest(fs::read(stage.join(path)).expect("read"))
    );
    let manifest = fs::read_to_string(stage.join("STAGE.sha256")).expect("manifest");
    let suffix = format!("  {path}");
    let rewritten: String = manifest
        .lines()
        .map(|line| {
            if line.ends_with(&suffix) {
                format!("{digest}{suffix}\n")
            } else {
                format!("{line}\n")
            }
        })
        .collect();
    assert_ne!(rewritten, manifest, "{path} is recorded");
    fs::write(stage.join("STAGE.sha256"), rewritten).expect("rewrite manifest");
}

#[test]
fn a_provisioned_runtime_is_staged_in_place_and_verifies() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let fixture = Provisioned::new();
    let mut env = ProcessEnv::lock();
    env.set("GITHUB_TOKEN", "must-not-leak")
        .set("UV_INDEX_URL", "https://evil.example.test/");
    let summary = fixture.run_stage().expect("stage the provisioned runtime");
    drop(env);

    let stage = fixture.stage();
    assert_eq!(summary.release, RELEASE);
    assert_eq!(summary.stage, fs::canonicalize(&stage).expect("stage"));
    assert_eq!(summary.links, 1, "bin/fakepy");
    assert_eq!(
        fs::read_link(stage.join("bin/fakepy")).expect("bin link"),
        Path::new("../venv/bin/fakepy")
    );
    let entry = fs::read_to_string(stage.join("venv/bin/fakepy")).expect("entrypoint");
    assert_eq!(
        entry.lines().next(),
        Some(format!("#!{}/venv/bin/python", summary.stage.display()).as_str()),
        "the entrypoint names exactly the venv interpreter at the stage path"
    );
    assert_eq!(
        fs::read(stage.join("inputs/compatibility-lock.json")).expect("lock copy"),
        fs::read(fixture.lock_path()).expect("lock")
    );
    assert_eq!(
        fs::read(stage.join("inputs").join(PROVISIONER)).expect("script copy"),
        fs::read(fixture.script()).expect("script")
    );

    let names = fs::read_to_string(fixture.log("env-names")).expect("env names");
    for name in names.lines() {
        assert!(
            ["PATH", "HOME", "TMPDIR", "PWD", "OLDPWD", "SHLVL", "_"].contains(&name),
            "{name} reached the provisioner"
        );
    }

    let verified = fixture.verify().expect("verify the untouched stage");
    assert_eq!(
        (verified.files, verified.links),
        (summary.files, summary.links)
    );
    assert_ne!(
        posix_verdict(&stage),
        Some(false),
        "the POSIX verifier agrees"
    );
    let leftovers: Vec<_> = fs::read_dir(fixture.out())
        .expect("out")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(leftovers, [PROVISIONED], "no scratch directory remains");
}

#[test]
fn consumer_drift_in_a_provisioned_stage_is_refused_by_both_verifiers() {
    type Mutation = fn(&Path);
    let cases: [(&str, Mutation, &str, Fault); 3] = [
        (
            "bytecode written by a consumer",
            |s| {
                fs::create_dir(s.join("venv/lib/site/__pycache__")).unwrap();
                write_file(
                    s.join("venv/lib/site/__pycache__/module.cpython-312.pyc"),
                    "bytecode",
                )
                .unwrap();
            },
            "venv/lib/site/__pycache__/module.cpython-312.pyc",
            Fault::Added,
        ),
        (
            "modified module",
            |s| {
                write_file(s.join("venv/lib/site/module.py"), "patched\n").unwrap();
            },
            "venv/lib/site/module.py",
            Fault::Modified,
        ),
        (
            "modified interpreter",
            |s| {
                write_file(s.join("venv/bin/python"), "#!/bin/sh\n").unwrap();
            },
            "venv/bin/python",
            Fault::Modified,
        ),
    ];
    for (name, mutate, subject, fault) in cases {
        let fixture = Provisioned::new();
        let stage = fixture.staged();
        mutate(&stage);
        let (got_subject, got_fault, _more) = refusal(fixture.verify());
        assert_eq!(
            (got_subject.as_str(), got_fault),
            (subject, fault),
            "{name}"
        );
        assert_ne!(posix_verdict(&stage), Some(true), "{name}: POSIX verifier");
    }
}

#[test]
fn a_trampoline_entrypoint_is_refused_even_when_its_bytes_are_recorded() {
    let fixture = Provisioned::new();
    let stage = fixture.staged();
    let python = fs::canonicalize(stage.join("venv/bin/python")).expect("python");
    // The shape uv writes for an interpreter path it cannot put in a shebang.
    let trampoline = format!(
        "#!/bin/sh\n'''exec' '{}' \"$0\" \"$@\"\n' '''\n{ENTRY_BODY}",
        python.display()
    );
    write_executable(stage.join("venv/bin/fakepy"), trampoline).expect("trampoline");
    rerecord(&stage, "venv/bin/fakepy");

    assert_ne!(
        posix_verdict(&stage),
        Some(false),
        "the manifests alone accept the recorded trampoline"
    );
    refused(fixture.verify(), "bin/fakepy", Fault::IndirectShebang);
}

/// uv names the interpreter as `sys.executable` reports it, `venv/bin/python3`
/// on macOS; that exact path is accepted like `venv/bin/python`.
#[test]
fn an_entrypoint_naming_the_venv_python3_stages_and_verifies() {
    let fixture = Provisioned::new();
    fixture.write_provisioner(
        "#!$root/venv/bin/python3",
        ENTRY_BODY,
        &copy_shell("$root/venv/bin/python3"),
    );
    let summary = fixture.run_stage().expect("stage the python3 entrypoint");
    let entry = fs::read_to_string(fixture.stage().join("venv/bin/fakepy")).expect("entrypoint");
    assert_eq!(
        entry.lines().next(),
        Some(format!("#!{}/venv/bin/python3", summary.stage.display()).as_str())
    );
    fixture.verify().expect("verify the python3 entrypoint");
}

/// The shebang names the canonical stage path; a stage reached through a
/// symlinked parent (macOS `/tmp` is `/private/tmp`) still verifies there.
#[test]
fn a_stage_reached_through_a_symlinked_parent_verifies() {
    let fixture = Provisioned::new();
    fs::create_dir(fixture.out()).expect("out");
    let linked = fixture.dir.path().join("linked-out");
    symlink(fixture.out(), &linked).expect("symlinked parent");
    let summary = stage_upstream(
        &fixture.root(),
        PROVISIONED,
        &linked,
        &provisioner_tools(),
        &mut io::sink(),
    )
    .expect("stage through the symlinked parent");
    let real = fs::canonicalize(fixture.stage()).expect("real stage");
    assert_eq!(summary.stage, real);
    let entry = fs::read_to_string(real.join("venv/bin/fakepy")).expect("entrypoint");
    assert_eq!(
        entry.lines().next(),
        Some(format!("#!{}/venv/bin/python", real.display()).as_str())
    );
    verify_stage(&fixture.root(), PROVISIONED, &linked).expect("verify through the link");
    fixture.verify().expect("verify at the real path");
}

#[test]
fn an_entrypoint_naming_another_recorded_python_is_refused() {
    let fixture = Provisioned::new();
    fixture.write_provisioner("", ENTRY_BODY, &copy_shell("$root/venv/bin/python3.12"));
    let stage = fixture.staged();
    let other = fs::canonicalize(stage.join("venv/bin/python3.12")).expect("python3.12");
    write_executable(
        stage.join("venv/bin/fakepy"),
        format!("#!{}\n{ENTRY_BODY}", other.display()),
    )
    .expect("rewrite the entrypoint");
    rerecord(&stage, "venv/bin/fakepy");

    assert_ne!(
        posix_verdict(&stage),
        Some(false),
        "the manifests alone accept the recorded entrypoint"
    );
    refused(fixture.verify(), "bin/fakepy", Fault::IndirectShebang);
}

#[test]
fn a_moved_provisioned_stage_is_refused() {
    let fixture = Provisioned::new();
    let stage = fixture.staged();
    let elsewhere = fixture.dir.path().join("moved");
    fs::create_dir(&elsewhere).expect("moved dir");
    fs::rename(&stage, elsewhere.join(PROVISIONED)).expect("move the stage");

    refused(
        verify_stage(&fixture.root(), PROVISIONED, &elsewhere),
        "bin/fakepy",
        Fault::IndirectShebang,
    );
}

#[test]
fn a_provisioned_stage_from_other_inputs_is_refused() {
    let fixture = Provisioned::new();
    fixture.staged();
    fixture.edit_lock(|lock| lock["verified_with"] = json!("a later run"));
    refused(
        fixture.verify(),
        "inputs/compatibility-lock.json",
        Fault::Mismatch,
    );

    let fixture = Provisioned::new();
    fixture.staged();
    fixture.write_provisioner("", ENTRY_BODY, "true");
    refused(
        fixture.verify(),
        &format!("inputs/{PROVISIONER}"),
        Fault::Mismatch,
    );
}

#[test]
fn a_failed_provisioned_stage_leaves_nothing() {
    type Setup = fn(&Provisioned);
    let fixture = Provisioned::new();
    fixture.write_provisioner("", ENTRY_BODY, "exit 3");
    match fixture.run_stage() {
        Err(XtaskError::UpstreamStage(StageError::Command { step, outcome, .. })) => {
            assert_eq!((step, outcome), ("provisioner", Outcome::Exit(Some(3))));
        }
        other => panic!("expected a provisioner failure, got {other:?}"),
    }
    fixture.assert_nothing_left("failed provisioner");

    let cases: [(&str, Setup, &str, Fault); 6] = [
        (
            "trampoline entrypoint",
            |f| {
                f.write_provisioner(
                    "#!/bin/sh\n'''exec' \\\"$root/venv/bin/python\\\" \\\"\\$0\\\" \\\"\\$@\\\"\n' '''",
                    ENTRY_BODY,
                    "",
                );
            },
            "bin/fakepy",
            Fault::IndirectShebang,
        ),
        (
            "interpreter outside the stage",
            |f| f.write_provisioner("#!/bin/sh", ENTRY_BODY, ""),
            "bin/fakepy",
            Fault::IndirectShebang,
        ),
        (
            "another python beside the venv interpreter",
            |f| {
                f.write_provisioner(
                    "#!$root/venv/bin/python3.12",
                    ENTRY_BODY,
                    &copy_shell("$root/venv/bin/python3.12"),
                );
            },
            "bin/fakepy",
            Fault::IndirectShebang,
        ),
        (
            "entrypoint of another name",
            |f| {
                f.write_provisioner(
                    "",
                    ENTRY_BODY,
                    "cp \"$root/venv/bin/fakepy\" \"$root/venv/bin/other\"\n\
                     printf '%s\\n' \"$root/venv/bin/other\"; exit 0",
                );
            },
            "provisioner output",
            Fault::Mismatch,
        ),
        (
            "entrypoint outside the stage",
            |f| f.write_provisioner("", ENTRY_BODY, "printf '%s\\n' /bin/sh; exit 0"),
            "provisioner output",
            Fault::EscapingLink,
        ),
        (
            "probe writing bytecode into the stage",
            |f| {
                f.write_provisioner(
                    "",
                    "printf x > \"$(dirname \"$0\")/../venv/lib/site/module.pyc\"\n\
                     printf '%s\\n' 'fake-py 1.2.3'\n",
                    "",
                );
            },
            "venv/lib/site/module.pyc",
            Fault::Added,
        ),
    ];
    for (name, setup, subject, fault) in cases {
        let fixture = Provisioned::new();
        setup(&fixture);
        let (got_subject, got_fault, _more) = refusal(fixture.run_stage());
        assert_eq!(
            (got_subject.as_str(), got_fault),
            (subject, fault),
            "{name}"
        );
        fixture.assert_nothing_left(name);
    }

    let fixture = Provisioned::new();
    fixture.write_provisioner("", "printf '%s\\n' 'fake-py 9.9.9'\n", "");
    assert!(
        matches!(
            fixture.run_stage(),
            Err(XtaskError::UpstreamStage(StageError::Banner { .. }))
        ),
        "a first line other than the locked banner fails"
    );
    fixture.assert_nothing_left("banner");
}

#[test]
fn a_provisioner_lock_is_checked_before_its_script_runs() {
    type Setup = fn(&Provisioned);
    let cases: [(&str, Setup, &str, Fault); 8] = [
        (
            "script outside scripts/",
            |f| f.edit_lock(|l| l["upstream"]["provisioner"] = json!("compat/provision")),
            "upstream.provisioner",
            Fault::Unsupported,
        ),
        (
            "script in a subdirectory",
            |f| f.edit_lock(|l| l["upstream"]["provisioner"] = json!("scripts/sub/provision")),
            "upstream.provisioner",
            Fault::Unsupported,
        ),
        (
            "script leaving the checkout",
            |f| f.edit_lock(|l| l["upstream"]["provisioner"] = json!("scripts/../../provision")),
            "upstream.provisioner",
            Fault::Unsupported,
        ),
        (
            "unknown kind",
            |f| f.edit_lock(|l| l["upstream"]["kind"] = json!("pip")),
            "upstream.kind",
            Fault::Unsupported,
        ),
        (
            "npm recipe beside the provisioner",
            |f| f.edit_lock(|l| l["upstream"]["npm"] = json!("@fake/up")),
            "upstream.kind",
            Fault::Malformed,
        ),
        (
            "missing script",
            |f| fs::remove_file(f.script()).unwrap(),
            "upstream.provisioner",
            Fault::Missing,
        ),
        (
            "script that is a link",
            |f| {
                let real = f.root().join("scripts/real-provisioner");
                fs::rename(f.script(), &real).unwrap();
                symlink("real-provisioner", f.script()).unwrap();
            },
            "upstream.provisioner",
            Fault::TypeChanged,
        ),
        (
            "script that is not executable",
            |f| {
                fs::set_permissions(f.script(), fs::Permissions::from_mode(0o644)).unwrap();
            },
            "upstream.provisioner",
            Fault::ModeChanged,
        ),
    ];
    for (name, setup, subject, fault) in cases {
        let fixture = Provisioned::new();
        setup(&fixture);
        let (got_subject, got_fault, _more) = refusal(fixture.run_stage());
        assert_eq!(
            (got_subject.as_str(), got_fault),
            (subject, fault),
            "{name}"
        );
        assert!(!fixture.log("env-names").exists(), "{name}: the script ran");
        assert!(!fixture.stage().exists(), "{name}: a stage was created");
    }

    let fixture = Provisioned::new();
    let spaced = fixture.out().join("with space");
    refused(
        stage_upstream(
            &fixture.root(),
            PROVISIONED,
            &spaced,
            &provisioner_tools(),
            &mut io::sink(),
        ),
        "out",
        Fault::IndirectShebang,
    );
    assert!(!fixture.log("env-names").exists(), "the script ran");
}
