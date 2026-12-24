//! Bare `pohunek setup` against the real native service manager.
//!
//! The setup runs in-process against an isolated installation, the same way
//! the `service_*` tests drive the engine. The service, the daemon, the RPCs,
//! the hooks and the config are real. Most scenarios script the release
//! planner with canned reports, because they need a particular plan. The
//! fresh-host scenario at the end runs the production planner, the release
//! daemon's `ensure-official-runtimes --detect`, over real package archives.
//!
//! A fixture daemon cannot stand in for the release daemon, because the
//! supervisor refuses a main process whose executable differs from the unit's
//! `ExecStart`.
//!
//! Linux drives the systemd user manager and is ignored unless
//! `POHUNEK_SYSTEMD_E2E=1` opts in; macOS drives `gui/<uid>` in the ordinary
//! test run. See `support/native.rs` for isolation and binary lookup.

#![cfg(any(target_os = "linux", target_os = "macos"))]

// Rust guideline compliant 2026-10-14

#[expect(
    dead_code,
    reason = "the module is shared with scenarios that use more of its helpers"
)]
#[path = "../../cli/tests/support/assistant_index.rs"]
mod assistant_index;
#[path = "../../cli/tests/support/native.rs"]
mod native;
#[path = "support/setup_release.rs"]
mod setup_release;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::future::Future;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};

use ed25519_dalek::SigningKey;
use futures::FutureExt as _;
use native::Installation;
use package::{IndexChannel, ANCHOR_FILE_NAME, INDEX_CHANNEL_FILE_NAME};

use pohunek_cli::host_setup::{
    apply, plan, plan_selecting, plan_with, AssistantIndex, AssistantStep, HookSelection,
    ReleasePlanner, ServiceStep, SetupOptions, SetupReport,
};
use pohunek_cli::service::context::PathDiscovery;
use pohunek_cli::service::layout::VerifiedVersionDir;
#[cfg(target_os = "linux")]
use pohunek_cli::service::manager_env::{EnvironmentFailure, UserManager};
use pohunek_cli::service::runtimes::DaemonRuntimes;
use pohunek_cli::service::{self, Context, VERSION};
#[cfg(target_os = "linux")]
use pohunek_platform::supervisor::UnitEnvironment;
use pohunek_service_config::runtimes::{EnsureReport, PackageStatus};
use pohunek_test_support::catalog::{key_id, test_key};
use pohunek_test_support::fs::copy_shell_image;
use pohunek_test_support::wait::wait_until;
use pohunek_test_support::workspace_root;
use protocol::{method, SessionId, SessionNewParams};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

/// Error code of a setup that stopped after the service install.
const PLAN_CHANGED_CODE: &str = "setup_plan_changed_after_install";

/// Name of the pohunek config directory below the XDG config root.
const CONFIG_DIR: &str = "pohunek";

/// Hermes home the default selection reads, below the isolated home.
const HERMES_HOME: &str = ".hermes";

/// Planner whose reports are returned in order; the last one repeats.
///
/// Stands in for the release's `pohunekd ensure-official-runtimes --detect`.
#[derive(Debug)]
struct ScriptedPlanner {
    reports: Vec<EnsureReport>,
    calls: AtomicUsize,
}

impl ScriptedPlanner {
    fn new(reports: Vec<EnsureReport>) -> Self {
        Self {
            reports,
            calls: AtomicUsize::new(0),
        }
    }
}

impl ReleasePlanner for ScriptedPlanner {
    fn plan<'a>(
        &'a self,
        _context: &'a Context,
        _dir: &'a VerifiedVersionDir,
        _search_path: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<EnsureReport, service::Error>> + Send + 'a>> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let index = call.min(self.reports.len() - 1);
        let report = self.reports[index].clone();
        Box::pin(async move { Ok(report) })
    }
}

/// A planner report that lists `integrations` and nothing else.
fn report(integrations: &Value) -> EnsureReport {
    serde_json::from_value(json!({
        "report_version": 2,
        "daemon_version": VERSION,
        "dry_run": true,
        "packages": [],
        "catalog": "unavailable",
        "profiles": [],
        "integrations": integrations,
        "refusals": [],
    }))
    .expect("a planner report of this layout")
}

/// A planner report in which the official Hermes package is present, the
/// way the release step plans a host whose `hermes` program it detected. It
/// lists no Hermes home: setup plans those itself.
fn hermes_report() -> EnsureReport {
    planned(
        &json!([{
            "runtime": "hermes",
            "package": "hermes-agent",
            "version": "1.0.0",
            "digest": format!("sha256:{}", "b".repeat(64)),
            "status": "present",
            "reasons": ["detected"],
        }]),
        &json!([]),
    )
}

/// The release directory of the installation: this build's binaries.
fn release(installation: &Installation) -> PathBuf {
    installation.stage()
}

/// Every entry below `root` with the SHA-256 of each file's content. A
/// snapshot that held the bytes would print the staged release binaries
/// (hundreds of MiB) in the message of a failed comparison.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut entries = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(listing) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in listing {
            let entry = entry.expect("directory entry");
            let path = entry.path();
            let relative = path.strip_prefix(root).expect("below root").to_path_buf();
            if entry.file_type().expect("file type").is_dir() {
                entries.insert(relative, None);
                pending.push(path);
            } else {
                let content = fs::read(&path).expect("read file");
                entries.insert(relative, Some(Sha256::digest(content).to_vec()));
            }
        }
    }
    entries
}

/// Asserts that the install command a Hermes gap detail names parses against
/// the real clap tree once its `<mode>` and `<host>` placeholders are filled.
fn assert_gap_command_parses(gap: &str) {
    let command = gap
        .split('`')
        .nth(1)
        .unwrap_or_else(|| panic!("the gap names a command in backticks: {gap}"));
    let tokens: Vec<&str> = command
        .split_whitespace()
        .map(|token| match token {
            "<mode>" => "read_only",
            "<host>" => "local",
            other => other,
        })
        .collect();
    assert_eq!(
        &tokens[..4],
        ["pohunek", "integration", "install", "--agent"],
        "the gap names the install form: {gap}"
    );
    if let Err(error) = pohunek_cli::command().try_get_matches_from(&tokens) {
        panic!("the gap command does not parse ({error}): {gap}");
    }
}

/// Creates an unmarked Hermes home with one owner file in it.
fn unmarked_hermes_home(installation: &Installation) -> PathBuf {
    let home = installation.root.join("home").join(HERMES_HOME);
    fs::create_dir_all(home.join("plugins")).expect("hermes home");
    fs::write(home.join("config.yaml"), "owner: value\n").expect("owner file");
    home
}

/// The config directory of the installation.
fn config_dir(installation: &Installation) -> PathBuf {
    installation.root.join("config").join(CONFIG_DIR)
}

/// Whether the installation's service is installed at this release's version.
async fn installed_at_this_version(installation: &Installation) -> bool {
    let status = service::status_in(&installation.context)
        .await
        .expect("status of the installation");
    status.installed && status.active_version.as_deref() == Some(VERSION)
}

/// A Hermes home on a host whose plan serves no Hermes package is neither
/// planned nor touched: setup installs Hermes hooks only for a planned Hermes.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"
)]
async fn a_hermes_home_without_a_planned_hermes_package_is_left_alone() {
    let installation = Installation::new();
    let release = release(&installation);
    let planner = ScriptedPlanner::new(vec![report(&json!([]))]);
    let home = unmarked_hermes_home(&installation);
    let home_before = snapshot(&home);

    let host_plan = plan(&installation.context, &release, &planner)
        .await
        .expect("plan the host");
    assert!(
        host_plan.preview.hermes_homes.is_empty(),
        "no Hermes home is planned without a planned Hermes package"
    );

    let outcome = apply(&installation.context, host_plan, &planner)
        .await
        .expect("setup applies");
    assert!(outcome.verdict.hook_gaps.is_empty());
    assert!(outcome.verdict.hooks_failed.is_empty());
    assert_eq!(snapshot(&home), home_before, "the Hermes home is untouched");
}

/// With a Hermes home that has no pohunek marker, setup applies, leaves the
/// home byte-for-byte as it was, reports the gap with its install command,
/// passes the verdict, and keeps an existing config file.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"
)]
async fn unmarked_hermes_home_is_a_gap_and_existing_config_is_kept() {
    let installation = Installation::new();
    let release = release(&installation);
    let planner = ScriptedPlanner::new(vec![hermes_report()]);
    let home = unmarked_hermes_home(&installation);
    fs::create_dir_all(home.join("profiles").join("work")).expect("unmarked profile home");
    let home_before = snapshot(&home);
    fs::create_dir_all(config_dir(&installation)).expect("config dir");
    let attach = config_dir(&installation).join("attach.conf");
    fs::write(&attach, "user-edited").expect("existing config");

    let host_plan = plan(&installation.context, &release, &planner)
        .await
        .expect("plan the host");
    assert!(matches!(
        host_plan.preview.service,
        ServiceStep::Install { .. }
    ));
    assert_eq!(
        host_plan.preview.hermes_homes.len(),
        2,
        "the default home and one profile home are both planned"
    );
    assert!(
        host_plan
            .preview
            .hermes_homes
            .iter()
            .all(|home| home.status == "gap"),
        "both are unmarked, so both are gaps"
    );
    for home in &host_plan.preview.hermes_homes {
        assert_gap_command_parses(home.detail.as_deref().unwrap_or_default());
    }

    let outcome = apply(&installation.context, host_plan, &planner)
        .await
        .expect("setup applies");
    assert!(outcome.verdict.hooks_failed.is_empty(), "no hook failed");
    assert_eq!(outcome.verdict.hook_gaps.len(), 2, "both gaps are reported");
    assert!(outcome.verdict.packages_missing.is_empty());
    assert_eq!(outcome.verdict.health, "ok");
    assert_eq!(
        snapshot(&home),
        home_before,
        "setup writes nothing into an unmarked Hermes home"
    );
    assert_eq!(
        fs::read_to_string(&attach).expect("read config"),
        "user-edited",
        "an existing config file is kept"
    );
    assert!(outcome
        .config
        .skipped
        .iter()
        .any(|path| path.ends_with("attach.conf")));
    assert!(
        outcome
            .applied
            .iter()
            .any(|line| line.starts_with("config created: ") && line.ends_with("issue.tmpl")),
        "the config files created are among the applied steps: {:?}",
        outcome.applied
    );
    assert!(outcome
        .config
        .created
        .iter()
        .any(|path| path.ends_with("issue.tmpl")));
    assert!(installed_at_this_version(&installation).await);
}

/// A plan read after the install that differs from the preview stops setup
/// with the installed service and nothing else changed. Fixing the cause and
/// re-running converges: the re-run sees the installed service, takes the
/// present step, and plans from the installed directory.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"
)]
async fn a_plan_that_changes_after_the_install_stops_then_converges_on_rerun() {
    let installation = Installation::new();
    let release = release(&installation);
    // The preview shows no integrations; the plan read after the install
    // lists Hermes, and it keeps listing it once the cause is fixed.
    let planner = ScriptedPlanner::new(vec![report(&json!([])), hermes_report()]);
    let host_plan = plan(&installation.context, &release, &planner)
        .await
        .expect("plan the host");

    let error = apply(&installation.context, host_plan, &planner)
        .await
        .expect_err("the changed plan stops setup");
    assert_eq!(error.code(), PLAN_CHANGED_CODE);
    let message = error.to_string();
    assert!(
        message.contains(VERSION),
        "names the installed version: {message}"
    );
    assert!(
        message.contains("Nothing else was changed.") && message.contains("Changes made:"),
        "states what was changed and what was left alone: {message}"
    );
    assert!(error
        .recover()
        .is_some_and(|next| next.contains("re-run `pohunek setup`")));
    assert!(
        installed_at_this_version(&installation).await,
        "the service is kept"
    );
    assert!(
        !config_dir(&installation).join("attach.conf").exists(),
        "no config file was written"
    );

    // The cause is fixed: the installed plan and the preview agree.
    let rerun = plan(&installation.context, &release, &planner)
        .await
        .expect("the re-run plans");
    assert_eq!(
        rerun.preview.service,
        ServiceStep::Present,
        "the re-run takes the present step"
    );
    let converged = apply(&installation.context, rerun, &planner)
        .await
        .expect("the re-run converges");
    assert_eq!(converged.preview.service, ServiceStep::Present);
    assert!(
        converged
            .applied
            .iter()
            .all(|line| !line.starts_with("service: installed")),
        "the re-run does not reinstall the service"
    );
    assert_eq!(
        converged.config.created.len(),
        3,
        "the config is written on the re-run"
    );
}

/// Planner that records the search path of each plan and reports an empty
/// plan.
#[cfg(target_os = "linux")]
#[derive(Debug, Default)]
struct RecordingPlanner {
    search_paths: std::sync::Mutex<Vec<String>>,
}

#[cfg(target_os = "linux")]
impl ReleasePlanner for RecordingPlanner {
    fn plan<'a>(
        &'a self,
        _context: &'a Context,
        _dir: &'a VerifiedVersionDir,
        search_path: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<EnsureReport, service::Error>> + Send + 'a>> {
        self.search_paths
            .lock()
            .expect("search path record")
            .push(search_path.to_owned());
        Box::pin(async { Ok(report(&json!([]))) })
    }
}

/// Stands in for the systemd user manager's `Environment` property.
#[cfg(target_os = "linux")]
#[derive(Debug)]
struct FakeUserManager(Vec<String>, UnitEnvironment);

#[cfg(target_os = "linux")]
impl UserManager for FakeUserManager {
    fn environment(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<String>, EnvironmentFailure>> + Send + '_>> {
        let value = self.0.clone();
        Box::pin(async move { Ok(value) })
    }

    fn unit_environment<'a>(
        &'a self,
        _unit: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<UnitEnvironment, EnvironmentFailure>> + Send + 'a>>
    {
        let unit = self.1.clone();
        Box::pin(async move { Ok(unit) })
    }
}

/// A loaded daemon unit with no environment settings.
#[cfg(target_os = "linux")]
fn loaded_unit() -> UnitEnvironment {
    UnitEnvironment {
        load_state: "loaded".to_owned(),
        ..UnitEnvironment::default()
    }
}

/// On a fresh Linux host whose install records no search path, the job
/// inherits the systemd user manager's `PATH`, so the preview plans with that
/// `PATH` and not with an empty one.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"]
async fn a_fresh_unmanaged_host_is_planned_with_the_user_managers_path() {
    let mut installation = Installation::new();
    let release = release(&installation);
    let tools = installation.root.join("manager-tools");
    directory(&tools, SEARCH_DIR);
    let manager_path = path_text(&tools);
    installation.context = installation
        .context
        .clone()
        .with_path_discovery(PathDiscovery::Unmanaged)
        .with_user_manager(std::sync::Arc::new(FakeUserManager(
            vec![format!("PATH={manager_path}")],
            loaded_unit(),
        )));
    let planner = RecordingPlanner::default();

    let host_plan = plan(&installation.context, &release, &planner)
        .await
        .expect("plan the host");

    assert!(
        matches!(host_plan.preview.service, ServiceStep::Install { .. }),
        "a fresh host installs the service"
    );
    assert_eq!(
        *planner.search_paths.lock().expect("search path record"),
        vec![manager_path],
        "the preview plans with the user manager's PATH"
    );
}

/// A drop-in of the daemon unit that sets `PATH` replaces the `PATH` the install
/// records, so the preview plans with the drop-in's.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"]
async fn setup_host_judges_with_the_drop_in_path() {
    let mut installation = Installation::new();
    let release = release(&installation);
    let tools = installation.root.join("drop-in-tools");
    directory(&tools, SEARCH_DIR);
    let drop_in_path = path_text(&tools);
    let drop_in = installation.root.join("10-path.conf");
    fs::write(
        &drop_in,
        format!("[Service]\nEnvironment=PATH={drop_in_path}\n"),
    )
    .expect("drop-in");
    let unit = UnitEnvironment {
        drop_in_paths: vec![path_text(&drop_in)],
        environment: vec![format!("PATH={drop_in_path}")],
        ..loaded_unit()
    };
    installation.context = installation
        .context
        .clone()
        .with_path_discovery(PathDiscovery::Managed {
            login_shell: None,
            shell_defaulted: false,
            fallback_directories: vec!["/usr/bin".to_owned(), "/bin".to_owned()],
        })
        .with_user_manager(std::sync::Arc::new(FakeUserManager(
            vec!["PATH=/manager/bin".to_owned()],
            unit,
        )));
    let planner = RecordingPlanner::default();

    plan(&installation.context, &release, &planner)
        .await
        .expect("plan the host");

    assert_eq!(
        *planner.search_paths.lock().expect("search path record"),
        vec![drop_in_path],
        "the preview plans with the drop-in's PATH, not the recorded one"
    );
}

/// A second setup on a configured host changes nothing: the service is kept,
/// every config file is kept, the Hermes gap is listed again, and the verdict
/// passes.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"
)]
async fn a_second_setup_on_a_configured_host_is_a_no_op() {
    let installation = Installation::new();
    let release = release(&installation);
    let planner = ScriptedPlanner::new(vec![hermes_report()]);
    let home = unmarked_hermes_home(&installation);

    let first = plan(&installation.context, &release, &planner)
        .await
        .expect("first plan");
    apply(&installation.context, first, &planner)
        .await
        .expect("first setup applies");
    let home_after_first = snapshot(&home);
    let config_after_first = snapshot(&config_dir(&installation));

    let second_plan = plan(&installation.context, &release, &planner)
        .await
        .expect("second plan");
    assert_eq!(second_plan.preview.service, ServiceStep::Present);
    let second = apply(&installation.context, second_plan, &planner)
        .await
        .expect("second setup applies");
    assert!(second
        .applied
        .iter()
        .all(|line| !line.starts_with("service:")));
    assert!(
        second.config.created.is_empty(),
        "no config file is rewritten"
    );
    assert_eq!(second.config.skipped.len(), 3);
    assert_eq!(
        second.verdict.hook_gaps.len(),
        1,
        "the default home is still a gap"
    );
    assert!(second.verdict.hooks_failed.is_empty());
    assert_eq!(
        snapshot(&home),
        home_after_first,
        "the Hermes home is unchanged"
    );
    assert_eq!(
        snapshot(&config_dir(&installation)),
        config_after_first,
        "the config directory is unchanged"
    );
}

/// A fresh host whose plan lists a gap that the install engine's runtime step,
/// which applies without detection, refuses and setup does not accept: a
/// runtime a profile uses, which the release catalog lists more than once. The
/// run stops before any change instead of rolling the install back.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"
)]
async fn a_refusal_of_the_install_runtime_step_stops_setup_before_any_change() {
    let mut installation = Installation::new();
    let release = release(&installation);
    // A recorded search path, as a managed install records one: the job's PATH
    // is then known without asking the service manager, which on macOS
    // derives the namespace and creates the state roots.
    installation.context =
        installation
            .context
            .clone()
            .with_path_discovery(PathDiscovery::Managed {
                login_shell: None,
                shell_defaulted: false,
                fallback_directories: vec!["/usr/bin".to_owned(), "/bin".to_owned()],
            });
    let planner = ScriptedPlanner::new(vec![serde_json::from_value(json!({
        "report_version": 2,
        "daemon_version": VERSION,
        "dry_run": true,
        "packages": [],
        "catalog": "unavailable",
        "profiles": [],
        "integrations": [],
        "gaps": [{
            "runtime": "codex",
            "code": "official_package_listed_more_than_once",
            "detail": "the release catalog lists more than one package of this runtime for this platform",
        }],
        "refusals": [],
    }))
    .expect("a planner report of this layout")]);
    let roots = ["state", "config", "data"].map(|name| installation.root.join(name));
    let before = roots.each_ref().map(|root| snapshot(root));

    let error = plan(&installation.context, &release, &planner)
        .await
        .expect_err("the engine's refusal stops the run");

    let message = error.to_string();
    assert!(
        message.contains("setup stopped before any change")
            && message.contains("installing the service refuses what this plan lists as gaps")
            && message.contains("codex"),
        "the stop names the refusal: {message}"
    );
    assert!(
        !installed_at_this_version(&installation).await,
        "no service is installed"
    );
    assert_eq!(
        roots.each_ref().map(|root| snapshot(root)),
        before,
        "nothing is written"
    );
}

/// A fresh host whose profile uses a runtime that the release catalog lists no
/// package of for this platform. The preview lists the gap; the install
/// engine's real runtime step, which applies without detection, refuses that
/// runtime unless setup hands it the gap, so the install going on shows the
/// accepted gap reached the step's argv: the service and the other runtime are
/// installed and no package of the gapped runtime appears. The profile over the
/// gapped runtime cannot work, so the closing doctor check is the only problem
/// the run reports, and the profile is untouched.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"
)]
async fn a_platform_gap_the_owner_saw_does_not_stop_the_install() {
    let host = FreshHost::with_runtimes(&["codex"]);
    let agents = config_dir(&host.installation).join("agents");
    directory(&agents, PRIVATE_DIR);
    let profile = agents.join("work.toml");
    fs::write(&profile, "base = \"claude\"\n").expect("write the profile");
    fs::set_permissions(&profile, fs::Permissions::from_mode(0o600)).expect("secure the profile");
    let planned = plan(&host.installation.context, &host.release, &host.planner)
        .await
        .expect("plan the run");
    assert!(
        planned
            .preview
            .gaps
            .iter()
            .any(|gap| gap.runtime == "claude"
                && gap.code == "official_package_unavailable_for_platform"),
        "{:?}",
        planned.preview.gaps
    );

    let error = apply(&host.installation.context, planned, &host.planner)
        .await
        .expect_err("the profile over the gapped runtime fails the closing check");

    assert_eq!(error.code(), "setup_incomplete");
    let message = error.to_string();
    assert!(
        message.starts_with("setup did not complete: doctor reports a failed check: "),
        "the doctor check is the only problem: {message}"
    );
    assert!(
        message.contains("agent_profile_work"),
        "the failed profile is named: {message}"
    );
    assert!(
        message.contains("package codex: installed") && !message.contains("package claude"),
        "the install went on without the gapped runtime: {message}"
    );
    assert!(
        installed_at_this_version(&host.installation).await,
        "the service is installed"
    );
    assert_eq!(
        fs::read_to_string(&profile).expect("read the profile"),
        "base = \"claude\"\n",
        "the profile is untouched"
    );
}

/// On an installed host, a plan that changed between the preview and the
/// consent stops the run before it applies anything: a profile pinned
/// meanwhile is not overwritten with the preview's choice.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"
)]
async fn a_host_that_changed_after_the_preview_stops_setup_before_it_applies() {
    let installation = Installation::new();
    let release = release(&installation);
    let first = ScriptedPlanner::new(vec![report(&json!([]))]);
    let host_plan = plan(&installation.context, &release, &first)
        .await
        .expect("first plan");
    apply(&installation.context, host_plan, &first)
        .await
        .expect("first setup applies");
    // The preview pins the profile; by the consent it no longer needs it.
    let changing = ScriptedPlanner::new(vec![
        planned(&claude("present"), &unpinned_profile()),
        planned(&claude("present"), &json!([])),
    ]);
    let host_plan = plan(&installation.context, &release, &changing)
        .await
        .expect("plan of the installed host");
    assert_eq!(host_plan.preview.service, ServiceStep::Present);
    let config_before = snapshot(&config_dir(&installation));

    let error = apply(&installation.context, host_plan, &changing)
        .await
        .expect_err("the changed host stops the run");

    let message = error.to_string();
    assert!(
        message.contains("setup stopped before any change")
            && message.contains("the host changed since the preview"),
        "the stop names the change: {message}"
    );
    assert_eq!(
        snapshot(&config_dir(&installation)),
        config_before,
        "the config is unchanged"
    );
}

/// A planner report with the given packages and profiles and no integrations.
fn planned(packages: &Value, profiles: &Value) -> EnsureReport {
    serde_json::from_value(json!({
        "report_version": 2,
        "daemon_version": VERSION,
        "dry_run": true,
        "packages": packages,
        "catalog": "unavailable",
        "profiles": profiles,
        "integrations": [],
        "refusals": [],
    }))
    .expect("a planner report of this layout")
}

/// A Claude package the release lists, with the given planned status.
fn claude(status: &str) -> Value {
    json!([{
        "runtime": "claude",
        "package": "claude-code",
        "version": "1.0.0",
        "digest": format!("sha256:{}", "a".repeat(64)),
        "status": status,
        "reasons": ["profile"],
    }])
}

/// An unpinned profile over the Claude runtime, to be pinned.
fn unpinned_profile() -> Value {
    json!([{
        "name": "consumer",
        "base": "claude",
        "digest": format!("sha256:{}", "a".repeat(64)),
        "status": "bind",
    }])
}

/// A profile the preview pins that leaves the plan after the install is a
/// mismatch unless the install engine reports it bound. Here the engine
/// reports nothing bound (this release has no catalog for the package, so the
/// engine's own runtime step does nothing), so the stop names the profile and
/// the service is the only change.
///
/// The accepted transition, where the engine reports the package installed and
/// the profile bound, cannot be produced here: the engine's runtime step needs a
/// signed release catalog with real archives, which this branch's harness does
/// not build. That path is covered only by the release harness.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"
)]
async fn a_profile_that_vanishes_without_an_engine_pin_stops_setup() {
    let installation = Installation::new();
    let release = release(&installation);
    let preview = planned(&claude("present"), &unpinned_profile());
    let after = planned(&claude("present"), &json!([]));
    let planner = ScriptedPlanner::new(vec![preview, after]);

    let host_plan = plan(&installation.context, &release, &planner)
        .await
        .expect("plan the host");
    let error = apply(&installation.context, host_plan, &planner)
        .await
        .expect_err("a pin the engine did not make stops setup");
    assert_eq!(error.code(), PLAN_CHANGED_CODE);
    let message = error.to_string();
    assert!(
        message.contains(
            "profile consumer left the plan after the install, but the install engine did not pin it"
        ),
        "the stop names the profile: {message}"
    );
    assert!(
        message.contains("Changes made: service: installed version"),
        "{message}"
    );
    assert!(
        !config_dir(&installation).join("attach.conf").exists(),
        "no config file was written"
    );
    assert!(
        installed_at_this_version(&installation).await,
        "the service is kept"
    );
}

/// A runtime the preview planned that the plan after the apply omits fails
/// the verdict and is named. The service stays installed and the changes made
/// before the stop are listed.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"
)]
async fn a_verdict_plan_that_drops_a_previewed_runtime_fails_and_names_it() {
    let installation = Installation::new();
    let release = release(&installation);
    let preview = planned(&claude("present"), &json!([]));
    let after_install = planned(&claude("present"), &json!([]));
    let verdict_plan = planned(&json!([]), &json!([]));
    let planner = ScriptedPlanner::new(vec![preview, after_install, verdict_plan]);

    let host_plan = plan(&installation.context, &release, &planner)
        .await
        .expect("plan the host");
    let error = apply(&installation.context, host_plan, &planner)
        .await
        .expect_err("the verdict fails");
    assert_eq!(error.code(), "setup_incomplete");
    let message = error.to_string();
    assert!(
        message.contains("runtimes not present after the apply: claude"),
        "the verdict names the dropped runtime: {message}"
    );
    assert!(message.contains("Changes made: service: installed version"));
    assert!(
        installed_at_this_version(&installation).await,
        "the service is kept"
    );
}

/// A selected version the release does not replace stays `kept` in the preview
/// and in the plans read after the apply, and the verdict passes.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"
)]
async fn a_kept_selection_is_previewed_and_passes_the_verdict() {
    let installation = Installation::new();
    let release = release(&installation);
    let kept = json!([{
        "runtime": "claude",
        "package": "claude-code",
        "version": "2.0",
        "digest": format!("sha256:{}", "a".repeat(64)),
        "status": "kept",
        "reasons": ["profile"],
        "release_version": "1.0.3",
    }]);
    let planner = ScriptedPlanner::new(vec![planned(&kept, &json!([]))]);

    let host_plan = plan(&installation.context, &release, &planner)
        .await
        .expect("plan the host");
    apply(&installation.context, host_plan, &planner)
        .await
        .expect("a kept selection passes the verdict");
}

/// A Hermes home the preview listed that is gone when the apply runs fails the
/// verdict and is named. A home that appeared after the preview is not touched.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"
)]
async fn a_hermes_home_that_vanishes_after_the_preview_fails_and_a_new_one_is_untouched() {
    let installation = Installation::new();
    let release = release(&installation);
    let planner = ScriptedPlanner::new(vec![hermes_report()]);
    let home = unmarked_hermes_home(&installation);
    let profiles = home.join("profiles");
    fs::create_dir_all(profiles.join("work")).expect("previewed profile home");

    let host_plan = plan(&installation.context, &release, &planner)
        .await
        .expect("plan the host");
    assert!(host_plan
        .preview
        .hermes_homes
        .iter()
        .any(|shown| shown.integration == "hermes profile work"));

    // Between consent and apply: the previewed home goes, and a new one appears.
    fs::remove_dir_all(profiles.join("work")).expect("remove previewed home");
    fs::create_dir_all(profiles.join("late")).expect("new profile home");
    fs::write(profiles.join("late").join("owner.yaml"), "owner: value\n").expect("new file");
    let late_before = snapshot(&profiles.join("late"));

    let error = apply(&installation.context, host_plan, &planner)
        .await
        .expect_err("the vanished home fails the verdict");
    assert_eq!(error.code(), "setup_incomplete");
    let message = error.to_string();
    assert!(
        message.contains("hermes profile work"),
        "the vanished home is named: {message}"
    );
    assert!(
        !message.contains("hermes profile late"),
        "the new home is not reported as applied: {message}"
    );
    assert_eq!(
        snapshot(&profiles.join("late")),
        late_before,
        "the home that appeared after the preview is untouched"
    );
}

/// A profiles directory that cannot be read is a failure in the preview, not
/// an empty list of profile homes.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"
)]
async fn an_unreadable_profiles_directory_is_reported_in_the_preview() {
    let installation = Installation::new();
    let release = release(&installation);
    let planner = ScriptedPlanner::new(vec![hermes_report()]);
    let home = unmarked_hermes_home(&installation);
    let profiles = home.join("profiles");
    fs::create_dir_all(profiles.join("work")).expect("profile home");
    fs::set_permissions(&profiles, fs::Permissions::from_mode(0o000)).expect("unreadable");
    // The guard restores the directory on every exit path, so a panic in the
    // preview cannot leave it unreadable for the fixture cleanup.
    let profiles_mode = pohunek_test_support::fs::ModeRestoreOnDrop::new(&profiles);
    let outcome = plan(&installation.context, &release, &planner).await;
    drop(profiles_mode);
    let host_plan = outcome.expect("plan the host");
    let failure = host_plan
        .preview
        .hermes_homes
        .iter()
        .find(|shown| shown.integration == "hermes profiles")
        .expect("the listing failure is previewed");
    assert_eq!(failure.status, "failed");
}

/// The Hermes plugin marker pohunek writes into a home it owns.
fn hermes_marker(home: &Path) -> PathBuf {
    home.join(HERMES_HOME)
        .join("plugins")
        .join("operators")
        .join("pohunek")
        .join(".pohunek-owned.json")
}

/// A planner report that lists `catalog` as its trust state and no packages.
fn catalog_report(catalog: &str) -> EnsureReport {
    serde_json::from_value(json!({
        "report_version": 2,
        "daemon_version": VERSION,
        "dry_run": true,
        "packages": [],
        "catalog": catalog,
        "profiles": [],
        "integrations": [],
        "refusals": [],
    }))
    .expect("a planner report of this layout")
}

/// A Hermes home previewed as an update whose marker is gone at apply time
/// fails the verdict and is named; it is not reported as an ordinary gap.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"
)]
async fn a_marked_hermes_home_unmarked_after_the_preview_fails_the_verdict() {
    let installation = Installation::new();
    let release = release(&installation);
    let planner = ScriptedPlanner::new(vec![hermes_report()]);
    unmarked_hermes_home(&installation);
    let home = installation.root.join("home");
    fs::create_dir_all(hermes_marker(&home).parent().expect("plugin root")).expect("plugin root");
    fs::write(hermes_marker(&home), "{}").expect("marker");

    let host_plan = plan(&installation.context, &release, &planner)
        .await
        .expect("plan the host");
    let shown = host_plan
        .preview
        .hermes_homes
        .iter()
        .find(|shown| shown.integration == "hermes")
        .expect("the default home is previewed");
    assert_eq!(
        shown.status, "update",
        "the marked home is previewed as an update"
    );

    fs::remove_file(hermes_marker(&home)).expect("the marker goes");
    let error = apply(&installation.context, host_plan, &planner)
        .await
        .expect_err("the home that cannot be updated fails the verdict");
    assert_eq!(error.code(), "setup_incomplete");
    let message = error.to_string();
    assert!(
        message.contains("hermes: this home was marked in the preview"),
        "the failed update is named: {message}"
    );
}

/// A config file that cannot be written after an earlier one was created
/// stops setup, and the stop names the files already created.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"
)]
async fn a_config_write_that_fails_part_way_names_the_files_already_created() {
    let installation = Installation::new();
    let release = release(&installation);
    let planner = ScriptedPlanner::new(vec![report(&json!([]))]);
    let prompts = config_dir(&installation).join("prompts");
    fs::create_dir_all(&prompts).expect("prompts directory");
    // The write of pr.tmpl goes through a temporary file of this process
    // beside it. A directory of that name makes the write fail after the
    // earlier files were created, and leaves no pr.tmpl behind.
    let blocked = prompts.join(format!(".pr.tmpl.{}.tmp", std::process::id()));
    fs::create_dir_all(&blocked).expect("blocking temporary directory");

    let host_plan = plan(&installation.context, &release, &planner)
        .await
        .expect("plan the host");
    let error = apply(&installation.context, host_plan, &planner)
        .await
        .expect_err("the failed config write stops setup");
    assert_eq!(error.code(), "setup_incomplete");
    let message = error.to_string();
    assert!(
        message.contains("config created:") && message.contains("attach.conf"),
        "the created file is named: {message}"
    );
    assert!(message.contains("issue.tmpl"), "{message}");
    assert!(!prompts.join("pr.tmpl").exists(), "no partial file is left");
    assert!(
        installed_at_this_version(&installation).await,
        "the service is kept"
    );
}

/// On an installed host whose catalog is to be recorded and that installs no
/// official package, the catalog is a note, not an effect: nothing records it,
/// and the verdict does not claim it.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"
)]
async fn a_recorded_catalog_on_an_installed_host_is_a_note_not_an_effect() {
    let installation = Installation::new();
    let release = release(&installation);
    let planner = ScriptedPlanner::new(vec![
        catalog_report("unavailable"),
        catalog_report("unavailable"),
        catalog_report("record"),
        catalog_report("record"),
    ]);
    let first = plan(&installation.context, &release, &planner)
        .await
        .expect("plan the install");
    apply(&installation.context, first, &planner)
        .await
        .expect("install");

    let rerun = plan(&installation.context, &release, &planner)
        .await
        .expect("plan the re-run");
    assert_eq!(rerun.preview.service, ServiceStep::Present);
    let note = rerun
        .preview
        .catalog_note
        .clone()
        .expect("the note is previewed");
    assert!(note.contains("next official package install"), "{note}");
    let outcome = apply(&installation.context, rerun, &planner)
        .await
        .expect("the re-run applies");
    assert_eq!(outcome.verdict.catalog, "record");
    assert!(outcome.preview.catalog_note.is_some());
}

/// Program names of the official agents, which the search path of the
/// scenario offers only as its own fakes.
const OFFICIAL_AGENTS: [&str; 4] = ["claude", "codex", "hermes", "pi"];

/// System directories whose tools the search path of the scenario offers.
const SYSTEM_DIRS: [&str; 2] = ["/usr/bin", "/bin"];

/// Native ids the fake agents report when they start.
const CLAUDE_NATIVE_ID: &str = "d6-claude-native";
const CODEX_NATIVE_ID: &str = "d6-codex-native";

/// Body of the fake agents, see `support/setup_agent.sh`.
const FAKE_AGENT_BODY: &str = include_str!("support/setup_agent.sh");

/// Body of the fake `pi`, which only has to be on the search path.
const FAKE_PRESENCE_BODY: &str = "exit 0\n";

/// Shell whose copy is the fake agents' interpreter. macOS needs bash: its
/// `/bin/sh` re-execs `/bin/bash`, which would drop the agent's name.
#[cfg(target_os = "macos")]
const SHELL: &str = "/bin/bash";
#[cfg(not(target_os = "macos"))]
const SHELL: &str = "/bin/sh";

/// Mode of the directories that hold the fake agents and their config homes.
const PRIVATE_DIR: u32 = 0o700;

/// Mode of the directory that holds the fake agents on the search path.
const SEARCH_DIR: u32 = 0o755;

/// Mode of a fake agent and of its interpreter copy.
const EXECUTABLE: u32 = 0o755;
const PRIVATE_EXECUTABLE: u32 = 0o700;

/// The release directory's `runtime/` entry, which the release daemon reads
/// beside its own executable.
const RUNTIME_DIR: &str = "runtime";

/// Name of the signed catalog inside `runtime/`.
const CATALOG_FILE: &str = "runtime-catalog.json";

/// Name of the `SessionStart` hook script the integration installs into each
/// agent's config home, which the fake agents run.
const STATE_HOOK: &str = "pohunek-agent-state.sh";

/// The paths whose content differs between two states of the roots.
fn changed_paths(
    before: &BTreeMap<PathBuf, Option<Vec<u8>>>,
    after: &BTreeMap<PathBuf, Option<Vec<u8>>>,
) -> Vec<PathBuf> {
    before
        .keys()
        .chain(after.keys())
        .filter(|path| before.get(*path) != after.get(*path))
        .cloned()
        .collect()
}

/// Canonical spelling of an existing path, which the integration installer
/// requires for a config home (`integration_path_untrusted`,
/// `config_home_is_symlink`).
fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).expect("canonical path")
}

/// The path as the text the search path and the profiles carry.
fn path_text(path: &Path) -> String {
    path.to_str().expect("UTF-8 path").to_owned()
}

/// Creates a directory with `mode`.
fn directory(path: &Path, mode: u32) {
    fs::create_dir_all(path).expect("create directory");
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("set directory mode");
}

/// The `--version` line the compatibility lock of `runtime` pins. The
/// installed package's probe accepts that release.
fn supported_banner(runtime: &str) -> String {
    let path = workspace_root()
        .join("compat")
        .join(runtime)
        .join("compatibility-lock.json");
    let lock: Value =
        serde_json::from_slice(&fs::read(&path).expect("read the compatibility lock"))
            .expect("the compatibility lock is JSON");
    let release = lock["upstream"]["release"]
        .as_str()
        .expect("the lock pins a release");
    lock["upstream"]["version_output"]
        .as_str()
        .expect("the lock records the version output")
        .replace("{release}", release)
}

/// Stages the release the scenario installs from as an extracted daemon
/// archive: this build's binaries, the throwaway trust anchor beside the
/// daemon and the signed `runtime/`, sealed with the archive's verifier and
/// `MANIFEST`, so setup verifies it before it runs anything from it. The
/// plugin index channel file, from which the installed daemon reads plugin
/// indexes endorsed by the anchor's key, is staged only when `channel` is set.
fn stage_release(
    installation: &Installation,
    key: &SigningKey,
    runtimes: &[&str],
    channel: bool,
) -> PathBuf {
    let release = installation.root.join("archive");
    setup_release::stage_binaries(&release);
    setup_release::sign_runtimes(&release, key, runtimes);
    if channel {
        let bytes = IndexChannel::new(key_id(key))
            .to_bytes()
            .expect("encode the index channel");
        fs::write(release.join(INDEX_CHANNEL_FILE_NAME), bytes).expect("write the index channel");
    }
    setup_release::seal(&release);
    release
}

/// Writes the fake `name` agent into `bin`. Its interpreter is a copy of the
/// shell named `fake-<name>-sh` in `interpreters`, it answers `--version`
/// with the release its package pins before anything else, and it exports
/// `env` before `body` runs.
fn write_fake_agent(
    bin: &Path,
    interpreters: &Path,
    name: &str,
    env: &[(&str, &str)],
    body: &str,
) -> PathBuf {
    let interpreter = interpreters.join(format!("fake-{name}-sh"));
    copy_shell_image(SHELL, &interpreter).expect("copy the shell as the agent interpreter");
    fs::set_permissions(&interpreter, fs::Permissions::from_mode(PRIVATE_EXECUTABLE))
        .expect("chmod the agent interpreter");
    // A shebang line ends at the first blank, so the interpreter path must
    // hold none.
    let interpreter_text = path_text(&interpreter);
    assert!(
        !interpreter_text.contains(char::is_whitespace),
        "the interpreter path {interpreter_text:?} fits a shebang line"
    );
    let mut exports = String::new();
    for (key, value) in env {
        writeln!(exports, "export {key}={}", shell_quoted(value)).expect("format into a string");
    }
    let script = format!(
        "#!{interpreter_text}\nif [ \"${{1:-}}\" = --version ]; then printf '%s\\n' {}; exit 0; fi\n{exports}{body}",
        shell_quoted(&supported_banner(name)),
    );
    let path = bin.join(name);
    fs::write(&path, script).expect("write the fake agent");
    fs::set_permissions(&path, fs::Permissions::from_mode(EXECUTABLE)).expect("chmod the agent");
    path
}

/// `value` as one single-quoted shell word.
fn shell_quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// Links every program of the system directories into `tools`, except the
/// official agents, so the search path the job records offers the system's
/// tools without any agent installed on the machine running the test.
fn system_tools(tools: &Path) {
    directory(tools, SEARCH_DIR);
    for system in SYSTEM_DIRS {
        let Ok(listing) = fs::read_dir(system) else {
            continue;
        };
        for entry in listing {
            let entry = entry.expect("system directory entry");
            let name = entry.file_name();
            let excluded = name
                .to_str()
                .is_some_and(|name| OFFICIAL_AGENTS.contains(&name));
            let link = tools.join(&name);
            if !excluded && !link.exists() && link.symlink_metadata().is_err() {
                std::os::unix::fs::symlink(entry.path(), &link).expect("link a system tool");
            }
        }
    }
}

/// Every file and directory under `roots`, keyed by its absolute path.
fn state_of(roots: &[PathBuf]) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut state = BTreeMap::new();
    for root in roots {
        for (relative, content) in snapshot(root) {
            state.insert(root.join(relative), content);
        }
    }
    state
}

/// Starts a session of host profile `profile` in `cwd` and waits until its
/// runtime is live.
async fn start_agent(installation: &Installation, profile: &str, cwd: &Path) -> String {
    let session = installation
        .client()
        .await
        .call::<method::SessionNew>(SessionNewParams {
            client_request_id: None,
            agent: profile.to_owned(),
            name: Some(profile.to_owned()),
            cwd: Some(cwd.to_path_buf()),
            cols: 80,
            rows: 24,
            project: None,
            repo: None,
            branch: None,
            base_branch: None,
            input: None,
            extended_input_ready_wait: None,
            branch_source: None,
            on_diverged: None,
            input_ack_timeout_ms: None,
            metadata: BTreeMap::new(),
            secret_env: protocol::SessionSecretEnv::default(),
            context_package_digest: None,
            fetch_ref: None,
            agent_options: std::collections::BTreeMap::new(),
            skip_repo_hooks: false,
            sandbox: false,
        })
        .await
        .expect("start the agent session")
        .session
        .id
        .0;
    installation.live(&session).await;
    session
}

/// Waits until the session reports `native` as its provider-native id. The
/// daemon learns it only from the `SessionStart` hook the agent fired.
/// The failure carries the fake agents' log, which says what each launch
/// received and what its hook did.
async fn wait_native_reference(
    installation: &Installation,
    session: &str,
    native: &str,
    log: &Path,
) {
    let what = format!("{session} reports {native}");
    let wait = wait_until(&what, || async {
        installation
            .client()
            .await
            .call::<method::SessionInspect>(SessionId(session.to_owned()))
            .await
            .ok()
            .filter(|info| info.native_session_id.as_deref() == Some(native))
    });
    if let Err(panic) = std::panic::AssertUnwindSafe(wait).catch_unwind().await {
        let reason = panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied())
            .unwrap_or("the wait panicked");
        panic!(
            "{reason}\nagent log:\n{}",
            fs::read_to_string(log).unwrap_or_else(|error| format!("unreadable: {error}"))
        );
    }
}

/// Stops a session the scenario started, so no agent writes into the
/// installation while it is compared.
async fn stop_agent(installation: &Installation, session: &str) {
    let stopped = installation
        .client()
        .await
        .call::<method::SessionStop>(SessionId(session.to_owned()))
        .await
        .expect("stop the agent session");
    assert!(stopped.stopped, "{session} was live and stops");
}

/// A fresh host for the one-command scenario: an XDG home of its own, the
/// release to install from, and the search path its installed job records.
struct FreshHost {
    installation: Installation,
    home: PathBuf,
    bin: PathBuf,
    interpreters: PathBuf,
    log: PathBuf,
    release: PathBuf,
    planner: DaemonRuntimes,
    /// The endorser root the release's anchor and index channel name.
    endorser: SigningKey,
}

impl FreshHost {
    /// A host with fake `claude` and `codex` on its search path and their
    /// config homes present, and no pohunek state at all.
    fn new() -> Self {
        Self::with_runtimes(&setup_release::RELEASE_RUNTIMES)
    }

    /// The same host, with a release whose catalog lists only the packages of
    /// `runtimes`.
    fn with_runtimes(runtimes: &[&str]) -> Self {
        Self::with_release(runtimes, true)
    }

    /// The same host, whose release carries the plugin index channel file
    /// only when `channel` is set.
    fn with_release(runtimes: &[&str], channel: bool) -> Self {
        let mut installation = Installation::new();
        let root = canonical(&installation.root);
        let home = root.join("home");
        directory(&home, PRIVATE_DIR);
        let bin = root.join("bin");
        directory(&bin, SEARCH_DIR);
        let tools = root.join("tools");
        system_tools(&tools);
        let interpreters = root.join("interpreters");
        directory(&interpreters, PRIVATE_DIR);
        let endorser = test_key();
        let release = stage_release(&installation, &endorser, runtimes, channel);
        installation.context =
            installation
                .context
                .clone()
                .with_path_discovery(PathDiscovery::Managed {
                    login_shell: None,
                    shell_defaulted: false,
                    fallback_directories: vec![path_text(&bin), path_text(&tools)],
                });
        let host = Self {
            installation,
            log: root.join("agent.log"),
            home,
            bin,
            interpreters,
            release,
            planner: DaemonRuntimes::default(),
            endorser,
        };
        host.add_agent(
            "claude",
            &host.home.join(".claude").join("hooks"),
            CLAUDE_NATIVE_ID,
        );
        host.add_agent("codex", &host.home.join(".codex"), CODEX_NATIVE_ID);
        directory(&host.home.join(".claude"), PRIVATE_DIR);
        directory(&host.home.join(".codex"), PRIVATE_DIR);
        host
    }

    /// Puts the fake `name` on the search path. It fires the hook installed in
    /// `hooks` with `native` as its native id.
    fn add_agent(&self, name: &str, hooks: &Path, native: &str) {
        write_fake_agent(
            &self.bin,
            &self.interpreters,
            name,
            &[
                ("FAKE_AGENT_LOG", &path_text(&self.log)),
                ("FAKE_AGENT_HOOK_DIR", &path_text(hooks)),
                ("FAKE_AGENT_NATIVE_ID", native),
            ],
            FAKE_AGENT_BODY,
        );
    }

    /// The trees a run may change: the pohunek config, both agent homes and
    /// the package store.
    fn roots(&self) -> [PathBuf; 4] {
        [
            config_dir(&self.installation),
            self.home.join(".claude"),
            self.home.join(".codex"),
            self.installation.context.paths().plugins_dir(),
        ]
    }

    /// Plans and applies one run of setup with consent; the report carries
    /// the preview the run was planned with.
    async fn run(&self) -> SetupReport {
        let planned = plan(&self.installation.context, &self.release, &self.planner)
            .await
            .expect("plan the run");
        let outcome = apply(&self.installation.context, planned, &self.planner)
            .await
            .expect("the run applies");
        assert_eq!(outcome.verdict.health, "ok", "{:?}", outcome.verdict);
        assert!(
            outcome.verdict.hooks_failed.is_empty(),
            "{:?}",
            outcome.verdict
        );
        assert!(
            outcome.verdict.hook_gaps.is_empty(),
            "{:?}",
            outcome.verdict
        );
        outcome
    }
}

/// The runtimes a run planned to install.
fn installs(report: &SetupReport) -> Vec<&str> {
    report
        .preview
        .packages
        .iter()
        .filter(|package| package.status == PackageStatus::Install)
        .map(|package| package.runtime.as_str())
        .collect()
}

/// The first run installs the service and the packages of both agents on the
/// search path, carries the release's trust into the installed version and
/// installs both hooks, through which both agents then start.
async fn first_run_sets_up_claude_and_codex(host: &FreshHost) {
    // The plan alone, which `pohunek setup --dry-run` prints, writes nothing
    // and is the preview the run then shows.
    let before_dry_run = state_of(&host.roots());
    let dry_run = plan(&host.installation.context, &host.release, &host.planner)
        .await
        .expect("the dry run plans")
        .preview;
    assert_eq!(
        state_of(&host.roots()),
        before_dry_run,
        "a dry run changes no file"
    );
    let outcome = host.run().await;
    assert_eq!(
        serde_json::to_value(&dry_run).expect("the dry run serializes"),
        serde_json::to_value(&outcome.preview).expect("the preview serializes"),
        "the dry run prints the preview of the run"
    );
    assert!(matches!(
        outcome.preview.service,
        ServiceStep::Install { .. }
    ));
    assert_eq!(
        installs(&outcome),
        ["claude", "codex"],
        "pi is not on the search path"
    );
    for line in [
        format!("service: installed version {VERSION}"),
        "package claude: installed".to_owned(),
        "package codex: installed".to_owned(),
    ] {
        assert!(
            outcome.applied.contains(&line),
            "{line}: {:?}",
            outcome.applied
        );
    }
    assert!(
        !outcome
            .applied
            .iter()
            .any(|line| line.starts_with("package pi")),
        "{:?}",
        outcome.applied
    );

    let status = service::status_in(&host.installation.context)
        .await
        .expect("status of the installation");
    assert!(status.installed && status.active_version.as_deref() == Some(VERSION));
    let version_dir = status
        .prefix
        .expect("the installation prefix")
        .join("libexec/pohunek")
        .join(VERSION);
    assert!(
        version_dir.join(ANCHOR_FILE_NAME).is_file(),
        "the anchor is installed"
    );
    assert!(
        version_dir.join(RUNTIME_DIR).join(CATALOG_FILE).is_file(),
        "the release catalog is installed with the version"
    );
    // The hooks of Claude and Codex are injected per launch, so setup registers
    // none in either home; the launches below still report through them.
    let claude_home = host.home.join(".claude");
    assert!(!claude_home.join("hooks").exists());
    assert!(
        !fs::read_to_string(claude_home.join("settings.json"))
            .unwrap_or_default()
            .contains(STATE_HOOK),
        "claude's settings register no hook"
    );
    let codex_home = host.home.join(".codex");
    assert!(!codex_home.join(STATE_HOOK).exists());
    assert!(
        !fs::read_to_string(codex_home.join("hooks.json"))
            .unwrap_or_default()
            .contains(STATE_HOOK),
        "codex's hooks.json registers no hook"
    );

    let claude = start_agent(&host.installation, "claude", &host.home).await;
    let codex = start_agent(&host.installation, "codex", &host.home).await;
    wait_native_reference(&host.installation, &claude, CLAUDE_NATIVE_ID, &host.log).await;
    wait_native_reference(&host.installation, &codex, CODEX_NATIVE_ID, &host.log).await;
    let launches = fs::read_to_string(&host.log).expect("the agent log");
    for native in [CLAUDE_NATIVE_ID, CODEX_NATIVE_ID] {
        assert!(
            launches.contains(&format!("launch native={native}")),
            "{launches}"
        );
    }
    stop_agent(&host.installation, &claude).await;
    stop_agent(&host.installation, &codex).await;
}

/// A fresh host: one release, one run of the one command, and the agents on
/// the search path. The first run installs the service and the claude and
/// codex packages and hooks; both agents then start and fire their hook. A
/// second run changes nothing. A third run, after a fake `pi` appears on the
/// same search path, installs only the Pi package.
///
/// The host is an XDG home of its own with canonical paths and no pohunek
/// state. Claude's and codex's config homes exist before the first run, as an
/// installed agent creates them on its first start. The search path the
/// installed job records holds the fake agents and links to the system's
/// tools without any official agent, so no agent of the machine running the
/// test is detected. The Pi package declares no hook integration and no
/// config home, so the third run changes only the package store.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"
)]
async fn a_fresh_host_is_set_up_by_one_run_and_a_rerun_changes_nothing() {
    let host = FreshHost::new();
    first_run_sets_up_claude_and_codex(&host).await;

    let before_rerun = state_of(&host.roots());
    let rerun = host.run().await;
    assert_eq!(rerun.preview.service, ServiceStep::Present);
    assert!(installs(&rerun).is_empty(), "{:?}", rerun.preview.packages);
    assert!(
        rerun.applied.is_empty(),
        "a rerun applies nothing: {:?}",
        rerun.applied
    );
    assert_eq!(
        state_of(&host.roots()),
        before_rerun,
        "a rerun changes no file"
    );

    write_fake_agent(&host.bin, &host.interpreters, "pi", &[], FAKE_PRESENCE_BODY);
    let before_pi = state_of(&host.roots());
    let outcome = host.run().await;
    assert_eq!(installs(&outcome), ["pi"], "{:?}", outcome.preview.packages);
    assert!(
        !outcome.applied.is_empty()
            && outcome
                .applied
                .iter()
                .all(|line| line.starts_with("package pi")),
        "only pi is installed: {:?}",
        outcome.applied
    );
    let store = host.installation.context.paths().plugins_dir();
    let changed = changed_paths(&before_pi, &state_of(&host.roots()));
    assert!(
        !changed.is_empty() && changed.iter().all(|path| path.starts_with(&store)),
        "only the package store changes: {changed:?}"
    );
}

/// A positive selection that names a home whose hooks are injected per launch
/// is accepted and writes nothing: the plan still lists `codex`, because the
/// host has that home and its hooks are in effect, but the daemon reports the
/// home `current`, so no hook is installed and neither the Claude nor the Codex
/// home changes by a byte.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"
)]
async fn a_positive_hook_selection_of_a_per_launch_home_is_accepted_and_writes_nothing() {
    let host = FreshHost::new();
    let claude_home = host.home.join(".claude");
    let codex_home = host.home.join(".codex");
    let homes = [claude_home, codex_home];
    let homes_before = state_of(&homes);
    let selection: HookSelection = "codex".parse().expect("a valid selection");

    let planned = plan_selecting(
        &host.installation.context,
        &host.release,
        &host.planner,
        &selection,
    )
    .await
    .expect("plan the selection");
    assert_eq!(previewed_homes(&planned), ["codex"]);
    let outcome = apply(&host.installation.context, planned, &host.planner)
        .await
        .expect("the selection applies");

    assert!(
        outcome.hooks.is_empty(),
        "no hook is installed for a home that is current: {:?}",
        outcome.hooks
    );
    assert!(outcome.verdict.hooks_failed.is_empty());
    assert_eq!(
        state_of(&homes),
        homes_before,
        "neither agent home changes by a byte"
    );
}

/// A home whose user switched hooks off (`[features] hooks = false`) is not
/// overridden by setup: it writes nothing there and reports the daemon's
/// warning as a hook gap, so the owner sees at setup time that no hook runs.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"
)]
async fn a_selected_home_with_hooks_switched_off_is_left_alone_and_reported() {
    let host = FreshHost::new();
    let codex_home = host.home.join(".codex");
    let config = codex_home.join("config.toml");
    fs::write(&config, "[features]\nhooks = false\n").expect("write the user's config.toml");
    let homes = [codex_home];
    let homes_before = state_of(&homes);
    let selection: HookSelection = "codex".parse().expect("a valid selection");

    let planned = plan_selecting(
        &host.installation.context,
        &host.release,
        &host.planner,
        &selection,
    )
    .await
    .expect("plan the selection");
    let outcome = apply(&host.installation.context, planned, &host.planner)
        .await
        .expect("the selection applies");

    assert_eq!(
        state_of(&homes),
        homes_before,
        "the user's choice is not overridden"
    );
    assert!(outcome.verdict.hooks_failed.is_empty());
    assert!(
        outcome
            .verdict
            .hook_gaps
            .iter()
            .any(|gap| gap.starts_with("codex: ") && gap.contains("hooks")),
        "the switched-off hooks are reported: {:?}",
        outcome.verdict.hook_gaps
    );
}

/// A planner report that serves Hermes and lists the Claude default home and a
/// Claude profile home as hook homes.
fn hooks_report() -> EnsureReport {
    let mut report = hermes_report();
    report.integrations = serde_json::from_value(json!([
        {"runtime": "claude", "profile": null},
        {"runtime": "claude", "profile": "work"},
    ]))
    .expect("integration actions");
    report
}

/// The labels of the hook homes a preview lists: the daemon-installed hooks
/// first, then the Hermes homes.
fn previewed_homes(host_plan: &pohunek_cli::host_setup::HostPlan) -> Vec<String> {
    let mut homes: Vec<String> = host_plan
        .preview
        .integrations
        .iter()
        .map(|integration| match &integration.profile {
            Some(profile) => format!("{} profile {profile}", integration.runtime),
            None => integration.runtime.clone(),
        })
        .collect();
    homes.extend(
        host_plan
            .preview
            .hermes_homes
            .iter()
            .map(|home| home.integration.clone()),
    );
    homes
}

/// `--hooks none` leaves every agent home byte-identical: the preview lists no
/// home, the apply attempts no hook, and a marked Hermes home that the default
/// selection would update is not touched.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"
)]
async fn hooks_none_leaves_every_agent_home_untouched() {
    let installation = Installation::new();
    let release = release(&installation);
    let planner = ScriptedPlanner::new(vec![hooks_report()]);
    let hermes = unmarked_hermes_home(&installation);
    let home = installation.root.join("home");
    fs::create_dir_all(hermes_marker(&home).parent().expect("plugin root")).expect("plugin root");
    fs::write(hermes_marker(&home), "{}").expect("marker");

    let default = plan(&installation.context, &release, &planner)
        .await
        .expect("plan with every home");
    assert_eq!(
        previewed_homes(&default),
        ["claude", "claude profile work", "hermes"],
        "the default selection lists every home"
    );

    let none = plan_selecting(
        &installation.context,
        &release,
        &planner,
        &HookSelection::None,
    )
    .await
    .expect("plan without hooks");
    assert!(previewed_homes(&none).is_empty(), "no home is previewed");
    let before = snapshot(&hermes);
    let report = apply(&installation.context, none, &planner)
        .await
        .expect("setup without hooks applies");
    assert!(report.hooks.is_empty(), "no hook is attempted");
    assert!(report.preview.integrations.is_empty());
    assert!(report.preview.hermes_homes.is_empty());
    assert!(report.verdict.hooks_failed.is_empty());
    assert_eq!(
        snapshot(&hermes),
        before,
        "the Hermes home is byte-identical"
    );

    // On the installed host the apply re-reads the plan; it must see the same
    // filtered homes the preview showed.
    let again = plan_selecting(
        &installation.context,
        &release,
        &planner,
        &HookSelection::None,
    )
    .await
    .expect("plan the installed host without hooks");
    assert_eq!(again.preview.service, ServiceStep::Present);
    let rerun = apply(&installation.context, again, &planner)
        .await
        .expect("setup without hooks applies on the installed host");
    assert!(rerun.hooks.is_empty(), "no hook is attempted");
    assert_eq!(snapshot(&hermes), before, "the Hermes home is untouched");
}

/// A selection names exactly the homes it lists: `claude` is the default home
/// only, `claude:work` the profile's home, and `hermes:work` only that Hermes
/// profile.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"
)]
async fn a_hook_selection_lists_exactly_the_selected_homes() {
    let installation = Installation::new();
    let release = release(&installation);
    let planner = ScriptedPlanner::new(vec![hooks_report()]);
    let hermes = unmarked_hermes_home(&installation);
    fs::create_dir_all(hermes.join("profiles").join("work")).expect("profile home");

    for (selection, expected) in [
        ("claude", vec!["claude"]),
        ("claude:work", vec!["claude profile work"]),
        (
            "claude:work,hermes:work",
            vec!["claude profile work", "hermes profile work"],
        ),
        ("hermes", vec!["hermes"]),
    ] {
        let selection: HookSelection = selection.parse().expect("a valid selection");
        let host_plan = plan_selecting(&installation.context, &release, &planner, &selection)
            .await
            .expect("plan the selection");
        assert_eq!(previewed_homes(&host_plan), expected, "{selection:?}");
    }
}

/// Gaps follow the selection: a gap about the config home of a profile that is
/// not selected is not previewed, a gap about the runtime or its default home
/// always is.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"
)]
async fn hook_home_gaps_follow_the_selection() {
    let installation = Installation::new();
    let release = release(&installation);
    let mut report = hooks_report();
    report.gaps = serde_json::from_value(json!([
        {"runtime": "claude", "code": "config_home_missing",
         "detail": "its config home /h/.claude does not exist"},
        {"runtime": "claude", "code": "config_home_missing", "profile": "work",
         "detail": "the config home of profile `work` /h/work does not exist"},
    ]))
    .expect("gaps");
    let planner = ScriptedPlanner::new(vec![report]);

    for (selection, expected) in [("all", 2), ("claude:work", 2), ("claude", 1), ("none", 1)] {
        let selection: HookSelection = selection.parse().expect("a valid selection");
        let host_plan = plan_selecting(&installation.context, &release, &planner, &selection)
            .await
            .expect("plan the selection");
        assert_eq!(
            host_plan.preview.gaps.len(),
            expected,
            "{selection:?}: {:?}",
            host_plan.preview.gaps
        );
        assert!(
            host_plan
                .preview
                .gaps
                .iter()
                .any(|gap| gap.profile.is_none()),
            "the default-home gap is always kept"
        );
    }
}

/// A selected agent or profile the host has no home for is refused with a
/// usage-class code, before anything is written.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"
)]
async fn a_hook_selection_naming_an_unknown_home_is_refused() {
    let installation = Installation::new();
    let release = release(&installation);
    let planner = ScriptedPlanner::new(vec![hooks_report()]);
    let before = snapshot(&installation.root);

    for selection in ["codex", "claude:nope", "claude,codex:work"] {
        let selection: HookSelection = selection.parse().expect("a valid selection");
        let error = plan_selecting(&installation.context, &release, &planner, &selection)
            .await
            .expect_err("an unknown home is refused");
        assert_eq!(error.code(), "setup_hooks_unknown", "{selection:?}");
        assert!(
            error.to_string().contains("claude profile work")
                || error.to_string().contains("claude:work"),
            "the message lists the homes the host has: {error}"
        );
    }
    // Resolving the macOS paths creates empty directories (the runtime and
    // state directories among them), so the check counts only written files:
    // a directory-only change anywhere below the installation is dropped.
    let after = snapshot(&installation.root);
    let written: Vec<PathBuf> = changed_paths(&before, &after)
        .into_iter()
        .filter(|path| {
            before.get(path).is_some_and(Option::is_some)
                || after.get(path).is_some_and(Option::is_some)
        })
        .collect();
    assert!(written.is_empty(), "nothing is written: {written:?}");
}

/// A failed snapshot comparison prints digests, not file contents: a staged
/// release holds hundreds of MiB of binaries, and a printed copy of them
/// stalled the macOS lane until its job timeout.
#[test]
fn a_snapshot_mismatch_message_stays_small() {
    let root = pohunek_test_support::tempdir().expect("temporary directory");
    fs::write(root.path().join("binary"), vec![0xa5_u8; 4 << 20]).expect("write a large file");
    let before = snapshot(root.path());
    fs::write(root.path().join("binary"), vec![0x5a_u8; 4 << 20]).expect("rewrite the file");
    let after = snapshot(root.path());

    assert_ne!(before, after, "the digest tells the contents apart");
    let message = format!("{before:?} {after:?}");
    assert!(
        message.len() < 4096,
        "a mismatch prints {} bytes for two 4 MiB files",
        message.len()
    );
}

/// The assistant package a scenario publishes: a signed schema 2 index and
/// the archive it lists, on a loopback server.
struct AssistantRig {
    server: assistant_index::Server,
    keys: assistant_index::Keys,
    archive: assistant_index::Archive,
}

impl AssistantRig {
    /// A rig whose index is endorsed by the host's release root and lists the
    /// archive for `this core`.
    fn publish(host: &FreshHost) -> Self {
        let rig = Self {
            server: assistant_index::Server::start(),
            keys: assistant_index::Keys::with_root(host.endorser.clone()),
            archive: assistant_index::assistant_archive(
                assistant_index::ASSISTANT_VERSION,
                "listed",
            ),
        };
        rig.serve(&rig.archive);
        rig
    }

    /// Serves `archive` at the listed URL and an index that lists `listed`.
    fn serve_listing(&self, listed: &assistant_index::Archive, served: &assistant_index::Archive) {
        let url = self.server.url(&assistant_index::archive_path(
            assistant_index::ASSISTANT_VERSION,
        ));
        let entry =
            assistant_index::assistant_entry(listed, assistant_index::ASSISTANT_VERSION, url);
        self.server
            .set(assistant_index::INDEX_PATH, self.keys.signed(vec![entry]));
        self.server.set(
            &assistant_index::archive_path(assistant_index::ASSISTANT_VERSION),
            served.bytes.clone(),
        );
    }

    /// Serves an index that lists only `version` of the package.
    fn serve_version(&self, version: &str) -> assistant_index::Archive {
        let archive = assistant_index::assistant_archive(version, version);
        let path = assistant_index::archive_path(version);
        let entry = assistant_index::assistant_entry(&archive, version, self.server.url(&path));
        self.server
            .set(assistant_index::INDEX_PATH, self.keys.signed(vec![entry]));
        self.server.set(&path, archive.bytes.clone());
        archive
    }

    fn serve(&self, archive: &assistant_index::Archive) {
        self.serve_listing(archive, archive);
    }

    fn options(&self) -> SetupOptions {
        SetupOptions::new(HookSelection::All).with_assistant(AssistantIndex::Url(
            self.server.url(assistant_index::INDEX_PATH),
        ))
    }

    /// Requests the server answered for the archive.
    fn archive_requests(&self) -> usize {
        self.server
            .requests()
            .iter()
            .filter(|path| path.ends_with(".tar.zst"))
            .count()
    }
}

impl FreshHost {
    async fn plan_assistant(&self, options: &SetupOptions) -> pohunek_cli::host_setup::HostPlan {
        plan_with(
            &self.installation.context,
            &self.release,
            &self.planner,
            options,
        )
        .await
        .expect("plan the run")
    }

    /// The assistant packages the daemon lists, as `(id, digest, selected)`.
    async fn assistant_packages(&self) -> Vec<(String, String, bool)> {
        let mut client = self.installation.client().await;
        client
            .call::<method::PackageList>(())
            .await
            .expect("list packages")
            .packages
            .into_iter()
            .filter(|info| info.package.id.as_str() == assistant_index::ASSISTANT_PACKAGE)
            .map(|info| {
                (
                    info.package.id.to_string(),
                    info.digest.as_str().to_owned(),
                    info.selected && info.enabled,
                )
            })
            .collect()
    }

    /// The assistant packages the daemon lists, as `(digest, selected, enabled)`.
    /// Unlike `assistant_packages`, this keeps `selected` and `enabled`
    /// separate, so a disabled selection is told apart from no selection.
    async fn assistant_package_states(&self) -> Vec<(String, bool, bool)> {
        let mut client = self.installation.client().await;
        client
            .call::<method::PackageList>(())
            .await
            .expect("list packages")
            .packages
            .into_iter()
            .filter(|info| info.package.id.as_str() == assistant_index::ASSISTANT_PACKAGE)
            .map(|info| (info.digest.as_str().to_owned(), info.selected, info.enabled))
            .collect()
    }

    /// `pohunek assistant help --print-prompt --json` against this host's
    /// daemon, as a fresh process with this installation's directories.
    fn print_assistant_prompt(&self) -> std::process::Output {
        let root = &self.installation.root;
        std::process::Command::new(pohunek_test_support::bin_exe("pohunek"))
            .args([
                "assistant",
                "help",
                "--print-prompt",
                "--json",
                "--no-start-daemon",
            ])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("XDG_RUNTIME_DIR", root.join("run"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("HOME", root.join("home"))
            .output()
            .expect("run pohunek assistant")
    }

    /// Runs the built `pohunek` binary with `arguments` against this host's
    /// daemon, as a fresh process with this installation's directories.
    fn run_cli(&self, arguments: &[&str]) -> std::process::Output {
        let root = &self.installation.root;
        std::process::Command::new(pohunek_test_support::bin_exe("pohunek"))
            .args(arguments)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("XDG_RUNTIME_DIR", root.join("run"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("HOME", root.join("home"))
            .output()
            .expect("run pohunek")
    }
}

/// A fresh host installs the assistant package the signed index lists under
/// the consent that installs the rest, a dry run previews it and installs
/// nothing, and a rerun finds it installed.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"
)]
async fn a_fresh_host_installs_the_assistant_package() {
    let host = FreshHost::new();
    let rig = AssistantRig::publish(&host);

    let before = state_of(&host.roots());
    let dry_run = host.plan_assistant(&rig.options()).await.preview;
    let digest = rig.archive.digest.as_str();
    assert_eq!(
        dry_run.assistant,
        Some(AssistantStep::Install {
            package_id: assistant_index::ASSISTANT_PACKAGE.to_owned(),
            version: assistant_index::ASSISTANT_VERSION.to_owned(),
            digest: digest.to_owned(),
            replaces: None,
        }),
        "the dry run lists the package and its digest"
    );
    let shown = serde_json::to_value(&dry_run).expect("the preview serializes");
    assert_eq!(shown["assistant"]["status"], "install", "{shown}");
    assert_eq!(
        shown["assistant"]["package_id"],
        assistant_index::ASSISTANT_PACKAGE
    );
    assert_eq!(shown["assistant"]["digest"], digest);
    assert_eq!(state_of(&host.roots()), before, "a dry run changes no file");
    assert_eq!(rig.archive_requests(), 0, "a dry run downloads no archive");

    let planned = host.plan_assistant(&rig.options()).await;
    let outcome = apply(&host.installation.context, planned, &host.planner)
        .await
        .expect("the run applies");
    assert_eq!(outcome.verdict.assistant_gap, None);
    assert!(
        outcome
            .applied
            .iter()
            .any(|line| line.starts_with("package pohunek.context.assistant@")),
        "{:?}",
        outcome.applied
    );
    assert_eq!(
        host.assistant_packages().await,
        [(
            assistant_index::ASSISTANT_PACKAGE.to_owned(),
            digest.to_owned(),
            true
        )]
    );
    let printed = host.print_assistant_prompt();
    assert!(
        printed.status.success(),
        "assistant help --print-prompt: {} {}",
        String::from_utf8_lossy(&printed.stdout),
        String::from_utf8_lossy(&printed.stderr)
    );

    let rerun = host.plan_assistant(&rig.options()).await;
    assert!(
        matches!(rerun.preview.assistant, Some(AssistantStep::Present { .. })),
        "{:?}",
        rerun.preview.assistant
    );
    let rerun = apply(&host.installation.context, rerun, &host.planner)
        .await
        .expect("the rerun applies");
    assert!(
        !rerun.applied.iter().any(|line| line.contains("assistant")),
        "a rerun installs nothing: {:?}",
        rerun.applied
    );

    a_damaged_package_is_repaired_and_a_disabled_one_is_kept(&host, &rig).await;
}

/// A package whose root is gone is installed again, and an owner's disable is
/// not undone by setup.
async fn a_damaged_package_is_repaired_and_a_disabled_one_is_kept(
    host: &FreshHost,
    rig: &AssistantRig,
) {
    let digest = rig.archive.digest.as_str();
    // A package whose root is gone is installed again: the daemon restores
    // the root of the same digest.
    let root = host
        .installation
        .context
        .paths()
        .plugins_dir()
        .join("packages")
        .join(digest.strip_prefix("sha256:").expect("digest prefix"));
    fs::remove_dir_all(&root).expect("remove the installed root");
    let damaged = host.plan_assistant(&rig.options()).await;
    assert!(
        matches!(
            damaged.preview.assistant,
            Some(AssistantStep::Install { .. })
        ),
        "{:?}",
        damaged.preview.assistant
    );
    let repaired = apply(&host.installation.context, damaged, &host.planner)
        .await
        .expect("setup repairs the package");
    assert_eq!(repaired.verdict.assistant_gap, None);
    assert!(root.exists(), "the root is restored");

    // An owner's disable is not undone by setup: it is the owner hold that
    // #2558 puts into the shared decision, the plan reports `Hold` with its
    // complete sentence and the `plugin enable` command, and the daemon keeps
    // the package disabled.
    let mut client = host.installation.client().await;
    client
        .call::<method::PackageSetEnabled>(protocol::PackageSetEnabledParams {
            digest: rig.archive.digest.clone(),
            enabled: false,
        })
        .await
        .expect("disable the package");
    let disabled = host.plan_assistant(&rig.options()).await;
    assert!(
        matches!(
            &disabled.preview.assistant,
            Some(AssistantStep::Hold { detail, command })
                if detail.contains("is selected but disabled")
                    && detail.contains("leaves as it is")
                    && command.contains("pohunek plugin enable")
                    && command.contains(rig.archive.digest.as_str())
        ),
        "{:?}",
        disabled.preview.assistant
    );
    let error = apply(&host.installation.context, disabled, &host.planner)
        .await
        .expect_err("a disabled package ends the run incomplete");
    assert_eq!(error.code(), "setup_incomplete");
    assert!(!host.assistant_packages().await[0].2, "still disabled");
}

/// Makes a rig's index unusable in one way.
type IndexBreaker = fn(&AssistantRig);

/// A host the signed index cannot serve gets every other step, then
/// `setup_incomplete` with the manual command, and no package.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"
)]
async fn an_index_that_cannot_serve_the_package_is_a_gap() {
    let cases: [(&str, IndexBreaker); 3] = [
        ("unreachable", |rig| {
            rig.server.remove(assistant_index::INDEX_PATH);
        }),
        ("not listed", |rig| {
            rig.server
                .set(assistant_index::INDEX_PATH, rig.keys.signed(Vec::new()));
        }),
        ("expired", |rig| {
            let url = rig.server.url(&assistant_index::archive_path(
                assistant_index::ASSISTANT_VERSION,
            ));
            let entry = assistant_index::assistant_entry(
                &rig.archive,
                assistant_index::ASSISTANT_VERSION,
                url,
            );
            rig.server.set(
                assistant_index::INDEX_PATH,
                rig.keys.signed_ago(30 * 24 * 60 * 60, vec![entry]),
            );
        }),
    ];
    for (name, break_index) in cases {
        let host = FreshHost::new();
        let rig = AssistantRig::publish(&host);
        break_index(&rig);
        let planned = host.plan_assistant(&rig.options()).await;
        assert!(
            matches!(planned.preview.assistant, Some(AssistantStep::Gap { .. })),
            "{name}: {:?}",
            planned.preview.assistant
        );
        let error = apply(&host.installation.context, planned, &host.planner)
            .await
            .expect_err("a gap ends the run incomplete");
        assert_eq!(error.code(), "setup_incomplete", "{name}");
        let text = error.to_string();
        assert!(
            text.contains("pohunek assistant setup"),
            "{name}: the runnable command is named: {text}"
        );
        assert!(host.assistant_packages().await.is_empty(), "{name}");
        assert_eq!(rig.archive_requests(), 0, "{name}: no archive is fetched");
        assert!(
            host.installation.context.paths().plugins_dir().exists(),
            "{name}: the other steps ran"
        );
    }
}

/// The daemon refuses a document its anchor does not endorse, and an archive
/// that is not the one the owner saw never reaches it.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"
)]
async fn a_document_or_archive_that_does_not_verify_installs_nothing() {
    // A document endorsed by a root the release's anchor does not name.
    let host = FreshHost::new();
    let rig = AssistantRig::publish(&host);
    let foreign = assistant_index::Keys::with_root(test_key());
    let url = rig.server.url(&assistant_index::archive_path(
        assistant_index::ASSISTANT_VERSION,
    ));
    let entry =
        assistant_index::assistant_entry(&rig.archive, assistant_index::ASSISTANT_VERSION, url);
    rig.server
        .set(assistant_index::INDEX_PATH, foreign.signed(vec![entry]));
    let planned = host.plan_assistant(&rig.options()).await;
    let error = apply(&host.installation.context, planned, &host.planner)
        .await
        .expect_err("the daemon refuses the document");
    assert_eq!(error.code(), "setup_incomplete");
    assert!(host.assistant_packages().await.is_empty());

    // The archive served at apply differs from the one the preview listed:
    // the index at apply lists another digest.
    let host = FreshHost::new();
    let rig = AssistantRig::publish(&host);
    let planned = host.plan_assistant(&rig.options()).await;
    let other = assistant_index::assistant_archive(assistant_index::ASSISTANT_VERSION, "swapped");
    rig.serve(&other);
    let error = apply(&host.installation.context, planned, &host.planner)
        .await
        .expect_err("a digest that differs from the preview is refused");
    assert_eq!(error.code(), "setup_incomplete");
    assert!(error.to_string().contains("not the previewed"), "{error}");
    assert!(host.assistant_packages().await.is_empty());
}

/// A release without the plugin index channel file cannot take an index
/// install: the package is a gap and no archive is fetched.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"
)]
async fn a_daemon_without_the_index_channel_leaves_the_package_a_gap() {
    let host = FreshHost::with_release(&setup_release::RELEASE_RUNTIMES, false);
    let rig = AssistantRig::publish(&host);
    let planned = host.plan_assistant(&rig.options()).await;
    let error = apply(&host.installation.context, planned, &host.planner)
        .await
        .expect_err("the gap ends the run incomplete");
    assert_eq!(error.code(), "setup_incomplete");
    assert!(host.assistant_packages().await.is_empty());
    assert_eq!(rig.archive_requests(), 0);
}

/// A selected version that is older than the listed one is replaced, and the
/// preview says so; a selected version that is not older is kept (`present`).
/// An owner's disable of the selected version is the hold #2558 puts into the
/// shared decision: setup names `plugin enable` and changes nothing. A
/// selection that does not serve for a reason that is not the owner's — a
/// root that is gone, which the daemon reports as a fault — is replaced by
/// the listed version.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"
)]
#[expect(
    clippy::too_many_lines,
    reason = "one run follows the same host through the older, kept, held and faulted selection"
)]
async fn a_selected_assistant_version_is_replaced_only_when_it_is_older_or_does_not_serve() {
    let host = FreshHost::new();
    let rig = AssistantRig::publish(&host);
    let planned = host.plan_assistant(&rig.options()).await;
    apply(&host.installation.context, planned, &host.planner)
        .await
        .expect("the first run installs the package");

    let newer = rig.serve_version("0.42.1");
    let planned = host.plan_assistant(&rig.options()).await;
    assert!(
        matches!(
            &planned.preview.assistant,
            Some(AssistantStep::Install { replaces: Some(current), .. })
                if current == assistant_index::ASSISTANT_VERSION
        ),
        "{:?}",
        planned.preview.assistant
    );
    apply(&host.installation.context, planned, &host.planner)
        .await
        .expect("the newer listing replaces the selection");
    let installed = host.assistant_packages().await;
    assert!(
        installed
            .iter()
            .any(|(_, digest, selected)| digest == newer.digest.as_str() && *selected),
        "{installed:?}"
    );

    // A serving selection that is not older than the listing stays, and the
    // run completes: nothing is left for the owner to do.
    let older = rig.serve_version("0.41.9");
    let kept = host.plan_assistant(&rig.options()).await;
    assert!(
        matches!(
            &kept.preview.assistant,
            Some(AssistantStep::Present { version, digest, .. })
                if version == "0.42.1" && digest == newer.digest.as_str()
        ),
        "{:?}",
        kept.preview.assistant
    );
    let outcome = apply(&host.installation.context, kept, &host.planner)
        .await
        .expect("a kept serving selection completes the run");
    assert_eq!(outcome.verdict.assistant_gap, None);
    assert!(
        host.assistant_packages()
            .await
            .iter()
            .any(|(_, digest, selected)| digest == newer.digest.as_str() && *selected),
        "the newer version stays selected"
    );

    // An owner's disable of the selected version is the hold #2558 puts into
    // the shared decision: the plan names `plugin enable` for the disabled
    // selection, and the apply ends the run incomplete without changing it.
    let mut client = host.installation.client().await;
    client
        .call::<method::PackageSetEnabled>(protocol::PackageSetEnabledParams {
            digest: newer.digest.clone(),
            enabled: false,
        })
        .await
        .expect("disable the selected version");
    let disabled = host.plan_assistant(&rig.options()).await;
    assert!(
        matches!(
            &disabled.preview.assistant,
            Some(AssistantStep::Hold { detail, command })
                if detail.contains("version 0.42.1 is selected but disabled")
                    && command.contains("pohunek plugin enable")
                    && command.contains(newer.digest.as_str())
        ),
        "{:?}",
        disabled.preview.assistant
    );
    let error = apply(&host.installation.context, disabled, &host.planner)
        .await
        .expect_err("an owner's disable ends the run incomplete");
    assert_eq!(error.code(), "setup_incomplete");
    assert!(
        host.assistant_package_states()
            .await
            .iter()
            .any(|(digest, _, enabled)| digest == newer.digest.as_str() && !enabled),
        "the disabled selection stays disabled"
    );

    // A selection that does not serve for a reason that is not the owner's —
    // its root is gone, which the daemon reports as a fault — is replaced by
    // the listed version.
    let mut client = host.installation.client().await;
    client
        .call::<method::PackageSetEnabled>(protocol::PackageSetEnabledParams {
            digest: newer.digest.clone(),
            enabled: true,
        })
        .await
        .expect("enable the selected version again");
    let root = host
        .installation
        .context
        .paths()
        .plugins_dir()
        .join("packages")
        .join(
            newer
                .digest
                .as_str()
                .strip_prefix("sha256:")
                .expect("digest prefix"),
        );
    fs::remove_dir_all(&root).expect("remove the selected version's root");
    let replaced = host.plan_assistant(&rig.options()).await;
    assert!(
        matches!(
            &replaced.preview.assistant,
            Some(AssistantStep::Install { digest, replaces: Some(current), .. })
                if digest == older.digest.as_str() && current == "0.42.1"
        ),
        "{:?}",
        replaced.preview.assistant
    );
    apply(&host.installation.context, replaced, &host.planner)
        .await
        .expect("the listed version replaces the version that does not serve");
    assert!(
        host.assistant_packages()
            .await
            .iter()
            .any(|(_, digest, selected)| digest == older.digest.as_str() && *selected),
        "the listed version serves"
    );
}

/// A serving selection is kept even while the index lists another installed
/// digest: the kept-selection rule is read before the listed digest, and the
/// listed digest stays as the owner left it unless the selection changed. A
/// selection the owner disables is the hold #2558 puts into the shared
/// decision, so the run changes nothing there either.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"
)]
#[expect(
    clippy::too_many_lines,
    reason = "one run follows the same host through the served, disabled and restored selection"
)]
async fn an_installed_listed_digest_does_not_hide_a_serving_selection() {
    let host = FreshHost::new();
    let rig = AssistantRig::publish(&host);
    let listed = rig.archive.digest.as_str();
    let planned = host.plan_assistant(&rig.options()).await;
    apply(&host.installation.context, planned, &host.planner)
        .await
        .expect("the first run installs the listed digest");

    // A newer listing replaces the selection; the listed digest stays
    // installed and is no longer selected.
    let newer = rig.serve_version("0.42.1");
    let planned = host.plan_assistant(&rig.options()).await;
    apply(&host.installation.context, planned, &host.planner)
        .await
        .expect("the newer listing replaces the selection");
    let installed = host.assistant_packages().await;
    assert!(
        installed
            .iter()
            .any(|(_, digest, selected)| digest == newer.digest.as_str() && *selected),
        "{installed:?}"
    );
    assert!(
        installed
            .iter()
            .any(|(_, digest, selected)| digest == listed && !*selected),
        "{installed:?}"
    );

    // The index lists the installed digest again. The serving selection is
    // kept, so the run completes instead of asking for a selection the owner
    // already made.
    rig.serve(&rig.archive);
    let kept = host.plan_assistant(&rig.options()).await;
    assert!(
        matches!(
            &kept.preview.assistant,
            Some(AssistantStep::Present { version, digest, .. })
                if version == "0.42.1" && digest == newer.digest.as_str()
        ),
        "{:?}",
        kept.preview.assistant
    );
    let outcome = apply(&host.installation.context, kept, &host.planner)
        .await
        .expect("a kept serving selection completes the run");
    assert_eq!(outcome.verdict.assistant_gap, None);
    let installed = host.assistant_packages().await;
    assert!(
        installed
            .iter()
            .any(|(_, digest, selected)| digest == newer.digest.as_str() && *selected),
        "the serving selection stays selected: {installed:?}"
    );

    // A selection the owner disables is the hold #2558 puts into the shared
    // decision, read before the listed digest: the run names `plugin enable`
    // for the disabled selection and leaves the listed digest exactly as the
    // owner set it, so switching the selection to it stays the owner's call.
    let mut client = host.installation.client().await;
    client
        .call::<method::PackageSetEnabled>(protocol::PackageSetEnabledParams {
            digest: newer.digest.clone(),
            enabled: false,
        })
        .await
        .expect("disable the selected version");
    let disabled = host.plan_assistant(&rig.options()).await;
    assert!(
        matches!(
            &disabled.preview.assistant,
            Some(AssistantStep::Hold { detail, command })
                if detail.contains("version 0.42.1 is selected but disabled")
                    && command.contains("pohunek plugin enable")
                    && command.contains(newer.digest.as_str())
                    && !command.contains("plugin select")
        ),
        "{:?}",
        disabled.preview.assistant
    );
    let error = apply(&host.installation.context, disabled, &host.planner)
        .await
        .expect_err("a selection the owner disabled ends the run incomplete");
    assert_eq!(error.code(), "setup_incomplete");
    let states = host.assistant_package_states().await;
    assert_eq!(
        states.len(),
        2,
        "the gap run installs and removes nothing: {states:?}"
    );
    assert!(
        states
            .iter()
            .any(|(digest, selected, enabled)| digest == listed && !*selected && *enabled),
        "the listed digest stays enabled and unselected: {states:?}"
    );
    assert!(
        states.iter().any(
            |(digest, selected, enabled)| digest == newer.digest.as_str() && *selected && !*enabled
        ),
        "the disabled selection stays selected and disabled: {states:?}"
    );

    // Restoring the selection serves again, whatever the listed digest is.
    let mut client = host.installation.client().await;
    client
        .call::<method::PackageSetEnabled>(protocol::PackageSetEnabledParams {
            digest: newer.digest.clone(),
            enabled: true,
        })
        .await
        .expect("enable the selected version again");
    client
        .call::<method::PackageSetEnabled>(protocol::PackageSetEnabledParams {
            digest: rig.archive.digest.clone(),
            enabled: false,
        })
        .await
        .expect("disable the listed version");
    let serving = host.plan_assistant(&rig.options()).await;
    assert!(
        matches!(
            &serving.preview.assistant,
            Some(AssistantStep::Present { version, digest, .. })
                if version == "0.42.1" && digest == newer.digest.as_str()
        ),
        "{:?}",
        serving.preview.assistant
    );
    let outcome = apply(&host.installation.context, serving, &host.planner)
        .await
        .expect("a serving selection completes the run");
    assert_eq!(outcome.verdict.assistant_gap, None);
    let installed = host.assistant_packages().await;
    assert!(
        installed
            .iter()
            .any(|(_, digest, selected)| digest == newer.digest.as_str() && *selected),
        "the serving selection stays selected: {installed:?}"
    );
    let states = host.assistant_package_states().await;
    assert!(
        states
            .iter()
            .any(|(digest, selected, enabled)| digest == listed && !*selected && !*enabled),
        "the listed digest stays disabled and unselected: {states:?}"
    );
}

/// The hook selection does not change the assistant step: with `--hooks none`
/// the package is still installed.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"
)]
async fn the_assistant_step_does_not_depend_on_the_hook_selection() {
    let host = FreshHost::new();
    let rig = AssistantRig::publish(&host);
    let options = SetupOptions::new(HookSelection::None).with_assistant(AssistantIndex::Url(
        rig.server.url(assistant_index::INDEX_PATH),
    ));
    let planned = host.plan_assistant(&options).await;
    assert!(
        matches!(
            planned.preview.assistant,
            Some(AssistantStep::Install { .. })
        ),
        "{:?}",
        planned.preview.assistant
    );
    let outcome = apply(&host.installation.context, planned, &host.planner)
        .await
        .expect("the run applies");
    assert_eq!(outcome.verdict.assistant_gap, None);
    assert!(outcome.hooks.is_empty(), "{:?}", outcome.hooks);
    assert_eq!(host.assistant_packages().await.len(), 1);
}

/// An installed assistant package with no selection at all — `plugin
/// install --no-enable` of one version while the listed one is selected,
/// then uninstalling that selected version — is the hold's no-selection
/// branch: the plan reports `Hold` naming the `plugin enable` and `plugin
/// select` of the newest installed digest, which need not be the listed one,
/// and the apply ends `setup_incomplete` without changing anything.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires POHUNEK_SYSTEMD_E2E=1, a systemd user manager, and built daemon/worker binaries"
)]
async fn an_installed_assistant_package_with_no_selection_is_held() {
    let host = FreshHost::new();
    let rig = AssistantRig::publish(&host);
    let planned = host.plan_assistant(&rig.options()).await;
    apply(&host.installation.context, planned, &host.planner)
        .await
        .expect("the first run installs the listed package");
    let listed = rig.archive.digest.as_str();

    // `plugin install --no-enable` of another version installs it disabled
    // and unselected; uninstalling the selected listed version clears the
    // selection, which leaves the package installed with none.
    let mid = assistant_index::assistant_archive("0.41.0", "mid");
    let mid_path = host.installation.root.join("assistant-mid.tar.zst");
    fs::write(&mid_path, &mid.bytes).expect("write the archive");
    // The assistant package id is inside the official namespace, so a second
    // version installs through a signed index rather than an explicit digest.
    let mid_entry = assistant_index::assistant_entry(
        &mid,
        "0.41.0",
        rig.server.url(&assistant_index::archive_path("0.41.0")),
    );
    let mid_index = host.installation.root.join("assistant-mid-index.json");
    fs::write(&mid_index, rig.keys.signed(vec![mid_entry])).expect("write the index");
    let run = |arguments: &[&str]| {
        let output = host.run_cli(arguments);
        assert!(
            output.status.success(),
            "{arguments:?}: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    };
    run(&[
        "plugin",
        "install",
        mid_path.to_str().expect("UTF-8 path"),
        "--index",
        mid_index.to_str().expect("UTF-8 path"),
        "--yes",
        "--no-enable",
    ]);
    run(&[
        "plugin",
        "uninstall",
        assistant_index::ASSISTANT_PACKAGE,
        "--digest",
        listed,
        "--yes",
    ]);
    let states = host.assistant_package_states().await;
    assert!(
        states
            .iter()
            .all(|(digest, selected, _)| digest != listed && !selected),
        "no version is selected and the listed one is gone: {states:?}"
    );

    let held = host.plan_assistant(&rig.options()).await;
    assert!(
        matches!(
            &held.preview.assistant,
            Some(AssistantStep::Hold { detail, command })
                if detail.contains("a version is installed and none is selected")
                    && detail.contains("leaves as it is")
                    && command.contains("pohunek plugin enable")
                    && command.contains("pohunek plugin select")
                    && command.contains(mid.digest.as_str())
        ),
        "{:?}",
        held.preview.assistant
    );
    let before = host.assistant_package_states().await;
    let error = apply(&host.installation.context, held, &host.planner)
        .await
        .expect_err("a package with no selection ends the run incomplete");
    assert_eq!(error.code(), "setup_incomplete");
    assert_eq!(
        host.assistant_package_states().await,
        before,
        "the hold changes nothing"
    );
}
