//! Version-probe parser, range, prerelease, composer-absent, and doctor check
//! tests (moved out of `package_methods.rs` for the file-size ratchet, #2702).

use super::*;

pub(super) const REVISION_PARSER: &str = "semver-revision-line-v1";
pub(super) const REVISION_FEATURE: &str = "\"version-probe-revision-v1\"";

#[tokio::test]
async fn the_revision_parser_installs_only_with_its_feature_and_a_line_template() {
    let servers = spawn_servers("pkg-revision-install").await;
    let mut local = connect_unix(&servers.socket).await;
    let program = probe_program(&servers.plugins, "probe-gate", "fixture 1.4.13-R2");

    let (_digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "no-requires",
        &probed_descriptor(&program, "1.0.0", REVISION_PARSER, ("1.4.13", "2.0.0"), ""),
        false,
    )
    .await;
    assert_eq!(
        result.expect_err("the parser needs its feature").code,
        "runtime_feature_unsupported"
    );
    // A range that names a revision on a strict parser, and the revision parser
    // without a line template, are not valid descriptors.
    let (_digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "strict-range",
        &probed_descriptor(
            &program,
            "1.0.0",
            "semver-line-v1",
            ("1.4.13-R1", "2.0.0"),
            "",
        ),
        false,
    )
    .await;
    assert_eq!(
        result.expect_err("a strict parser takes no revision").code,
        "package_descriptor_invalid"
    );
    let no_line = probed_descriptor(
        &program,
        "1.0.0",
        REVISION_PARSER,
        ("1.4.13", "2.0.0"),
        REVISION_FEATURE,
    )
    .replace(", line = \"fixture {version}\"", "");
    let (_digest, result) =
        install_descriptor(&mut local, &servers.plugins, "no-line", &no_line, false).await;
    assert_eq!(
        result.expect_err("the parser needs a line template").code,
        "package_descriptor_invalid"
    );
    let listed: PackageListResult = call(&mut local, method::PACKAGE_LIST, Value::Null).await;
    assert!(
        listed.packages.is_empty(),
        "a refused descriptor records nothing"
    );

    drop(local);
    servers.stop().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines, reason = "one exhaustive revision matrix")]
async fn revision_versions_are_read_by_inspect_and_the_launch_gate() {
    let servers = spawn_servers("pkg-revision-read").await;
    let mut local = connect_unix(&servers.socket).await;
    let cwd = servers
        .plugins
        .parent()
        .expect("the socket directory")
        .to_path_buf();

    // (printed release, min, below, reported version, supported); a printed
    // release that is not read reports no version.
    let reads = |printed: &'static str, min, below, supported| {
        (printed, min, below, Some(printed), supported)
    };
    let mut cases = vec![
        reads("1.4.13-R2", "1.4.13", "2.0.0", true),
        reads("1.4.12-R9", "1.4.13", "2.0.0", false),
        reads("1.4.13", "1.4.13-R0", "2.0.0", true),
        reads("1.4.13-R0", "1.4.13", "2.0.0", true),
        reads("1.4.13", "1.4.13-R1", "2.0.0", false),
        // The boundary itself, in the minimum's major:
        // forward-compatible, so it launches untested (#2917) and reports
        // `version_untested`; `supported` stays false and the launch gate
        // skips the refusal assertion below via the untested flag.
        reads("1.4.13-R2.1", "1.4.13-R2", "1.4.13-R2.1", false),
        reads("1.4.13-R5", "1.4.13", "1.4.13-R3", false),
        reads("1.4.13-R2.1", "1.4.13-R2", "1.4.13-R3", true),
        reads("1.4.13-R2.0", "1.4.13-R2", "1.4.13-R2.1", true),
    ];
    for printed in [
        "1.4.13-r2",
        "1.4.13-R",
        "1.4.13-R02",
        "1.4.13-R1.2.3",
        "1.4.13-R1.",
        "1.4.13-R2-x",
        "1.4.13-R4294967296",
        "1.4.13-R99999999999999999999999999999999999999999999999999999999999",
        "1.4.13+b",
        "1.4-R2",
    ] {
        cases.push((printed, "1.4.13", "2.0.0", None, false));
    }
    for (index, (printed, min, below, version, supported)) in cases.into_iter().enumerate() {
        let program = probe_program(
            &servers.plugins,
            &format!("probe-{index}"),
            &format!("fixture {printed}"),
        );
        let (_digest, result) = install_descriptor(
            &mut local,
            &servers.plugins,
            &format!("case-{index}"),
            &probed_descriptor(
                &program,
                &format!("1.0.{index}"),
                REVISION_PARSER,
                (min, below),
                REVISION_FEATURE,
            ),
            false,
        )
        .await;
        result.unwrap_or_else(|error| panic!("{printed}: the descriptor installs: {error:?}"));

        let runtime = inspected_runtime(&mut local).await;
        assert_eq!(
            runtime.version.as_deref(),
            version,
            "{printed} [{min}, {below})"
        );
        assert_eq!(
            runtime.supported,
            Some(supported),
            "{printed} [{min}, {below})"
        );

        // The launch gate refuses exactly what the inventory reports as
        // unsupported; a supported runtime is not launched here. A
        // forward-compatible untested release (#2917) reports
        // `version_untested` and actually launches, carrying exactly one
        // untested warning.
        if !supported && runtime.version_untested {
            let id = start_session(&mut local, RUNTIME, &cwd).await;
            let Value::Array(list) = call(&mut local, method::SESSION_LIST, Value::Null).await
            else {
                panic!("session.list answers an array");
            };
            let info = list
                .iter()
                .find(|entry| entry["id"] == serde_json::to_value(&id).expect("id value"))
                .expect("the launched session is listed");
            let warnings = info["warnings"]
                .as_array()
                .expect("the session carries warnings");
            let untested: Vec<&Value> = warnings
                .iter()
                .filter(|warning| warning["kind"] == "runtime_version_untested")
                .collect();
            assert_eq!(untested.len(), 1, "{printed}: {warnings:?}");
            let stop: protocol::SessionStopResult = call(
                &mut local,
                method::SESSION_STOP,
                serde_json::to_value(id.clone()).expect("id"),
            )
            .await;
            let _ = stop;
        } else if !supported {
            let error = refused_launch(&mut local, &cwd).await;
            assert_eq!(error.code, "agent_runtime_unsupported", "{printed}");
            let expected = if version.is_some() {
                "outside its runtime's supported range"
            } else {
                "does not match its runtime's declared format"
            };
            assert!(error.msg.contains(expected), "{printed}: {error:?}");
        }
    }

    // The strict parsers still refuse a revision.
    let program = probe_program(&servers.plugins, "probe-strict", "fixture 1.4.13-R2");
    let (_digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "strict",
        &probed_descriptor(&program, "2.0.0", "semver-line-v1", ("1.4.13", "2.0.0"), ""),
        false,
    )
    .await;
    result.expect("the strict descriptor installs");
    let runtime = inspected_runtime(&mut local).await;
    assert_eq!((runtime.version, runtime.supported), (None, Some(false)));

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn a_newer_minor_in_the_minimums_major_launches_untested_and_warns() {
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let servers = spawn_servers("pkg-forward-compat").await;
    let mut local = connect_unix(&servers.socket).await;
    let cwd = servers
        .plugins
        .parent()
        .expect("the socket directory")
        .to_path_buf();
    let program = probe_program(&servers.plugins, "probe-forward", "fixture 1.6.1");
    let descriptor =
        probed_descriptor(&program, "0.1.0", "semver-line-v1", ("1.5.13", "1.6.0"), "");
    let (_digest, result) =
        install_descriptor(&mut local, &servers.plugins, "forward", &descriptor, false).await;
    result.unwrap_or_else(|error| panic!("the descriptor installs: {error:?}"));

    let runtime = inspected_runtime(&mut local).await;
    assert_eq!(runtime.version.as_deref(), Some("1.6.1"));
    assert_eq!(runtime.supported, Some(false));
    assert!(runtime.version_untested, "1.6.1 launches untested (#2917)");

    // The session launches on the newer minor and carries the untested
    // warning, exactly once.
    let id = start_session(&mut local, RUNTIME, &cwd).await;
    let Value::Array(list) = call(&mut local, method::SESSION_LIST, Value::Null).await else {
        panic!("session.list answers an array");
    };
    let info = list
        .iter()
        .find(|entry| entry["id"] == serde_json::to_value(&id).expect("id value"))
        .expect("the launched session is listed");
    let warnings = info["warnings"]
        .as_array()
        .expect("the session carries warnings");
    let untested: Vec<&Value> = warnings
        .iter()
        .filter(|warning| warning["kind"] == "runtime_version_untested")
        .collect();
    assert_eq!(untested.len(), 1, "{warnings:?}");
    assert!(
        untested[0]["message"]
            .as_str()
            .expect("the warning message")
            .contains("1.6.1"),
        "{warnings:?}"
    );
    let stop: protocol::SessionStopResult = call(
        &mut local,
        method::SESSION_STOP,
        serde_json::to_value(id.clone()).expect("id"),
    )
    .await;
    let _ = stop;

    // Below the declared minimum (and a different major) stay refused.
    for (name, printed, version) in [
        ("probe-old", "fixture 1.5.12", "0.2.0"),
        ("probe-major", "fixture 2.0.0", "0.3.0"),
    ] {
        let program = probe_program(&servers.plugins, name, printed);
        let descriptor =
            probed_descriptor(&program, version, "semver-line-v1", ("1.5.13", "1.6.0"), "");
        let (_digest, result) =
            install_descriptor(&mut local, &servers.plugins, name, &descriptor, false).await;
        result.unwrap_or_else(|error| panic!("{printed} installs: {error:?}"));
        let runtime = inspected_runtime(&mut local).await;
        assert!(!runtime.version_untested, "{printed}");
        let error = refused_launch(&mut local, &cwd).await;
        assert_eq!(error.code, "agent_runtime_unsupported", "{printed}");
    }
}

#[tokio::test]
async fn a_deny_listed_release_is_refused_wherever_it_stands() {
    // A release the package denies by exact version is refused wherever it
    // stands (#2917): deny-listed 1.6.1 (forward class) and 1.5.13 (inside
    // the range) both refuse, naming the deny list.
    if !pohunek_test_support::process_env::in_own_process() {
        return;
    }
    let servers = spawn_servers("pkg-deny-list").await;
    let mut local = connect_unix(&servers.socket).await;
    let cwd = servers
        .plugins
        .parent()
        .expect("the socket directory")
        .to_path_buf();
    let denied = |program: &Path, version: &str| {
        probed_descriptor(
            program,
            version,
            "semver-line-v1",
            ("1.5.13", "1.6.0"),
            "\"version-probe-deny-list-v1\"",
        )
        .replace(
            "below = \"1.6.0\"",
            "below = \"1.6.0\", deny = [\"1.6.1\", \"1.5.13\"]",
        )
    };
    for (name, printed, version) in [
        ("probe-deny-forward", "fixture 1.6.1", "0.4.0"),
        ("probe-deny-inside", "fixture 1.5.13", "0.5.0"),
    ] {
        let program = probe_program(&servers.plugins, name, printed);
        let descriptor = denied(&program, version);
        let (_digest, result) =
            install_descriptor(&mut local, &servers.plugins, name, &descriptor, false).await;
        result.unwrap_or_else(|error| panic!("{printed} installs: {error:?}"));
        let runtime = inspected_runtime(&mut local).await;
        assert_eq!(runtime.supported, Some(false), "{printed}");
        assert!(!runtime.version_untested, "{printed}");
        let error = refused_launch(&mut local, &cwd).await;
        assert_eq!(error.code, "agent_runtime_unsupported", "{printed}");
        assert!(
            error.msg.contains("denies as a known-broken release"),
            "{printed}: {error:?}"
        );
    }
}

const PRERELEASE_PARSER: &str = "semver-prerelease-line-v1";
const PRERELEASE_FEATURE: &str = "\"version-probe-prerelease-v1\"";

#[tokio::test]
async fn the_prerelease_parser_installs_only_with_its_feature_and_a_line_template() {
    let servers = spawn_servers("pkg-prerelease-install").await;
    let mut local = connect_unix(&servers.socket).await;
    let program = probe_program(&servers.plugins, "probe-gate", "fixture 1.5.0-alpha.1");

    let (_digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "no-requires",
        &probed_descriptor(
            &program,
            "1.0.0",
            PRERELEASE_PARSER,
            ("1.4.13", "2.0.0"),
            "",
        ),
        false,
    )
    .await;
    assert_eq!(
        result.expect_err("the parser needs its feature").code,
        "runtime_feature_unsupported"
    );
    // A range that names a pre-release on a strict parser, and the pre-release
    // parser with a pre-release bound, are not valid descriptors: the range
    // stays a half-open interval of releases.
    let (_digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "strict-range",
        &probed_descriptor(
            &program,
            "1.0.0",
            "semver-line-v1",
            ("1.4.13-alpha.1", "2.0.0"),
            "",
        ),
        false,
    )
    .await;
    assert_eq!(
        result
            .expect_err("a strict parser takes no pre-release")
            .code,
        "package_descriptor_invalid"
    );
    let (_digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "prerelease-min",
        &probed_descriptor(
            &program,
            "1.0.0",
            PRERELEASE_PARSER,
            ("1.4.13-alpha.1", "2.0.0"),
            PRERELEASE_FEATURE,
        ),
        false,
    )
    .await;
    assert_eq!(
        result
            .expect_err("the minimum is a release, not a pre-release")
            .code,
        "package_descriptor_invalid"
    );
    let no_line = probed_descriptor(
        &program,
        "1.0.0",
        PRERELEASE_PARSER,
        ("1.4.13", "2.0.0"),
        PRERELEASE_FEATURE,
    )
    .replace(", line = \"fixture {version}\"", "");
    let (_digest, result) =
        install_descriptor(&mut local, &servers.plugins, "no-line", &no_line, false).await;
    assert_eq!(
        result.expect_err("the parser needs a line template").code,
        "package_descriptor_invalid"
    );
    let listed: PackageListResult = call(&mut local, method::PACKAGE_LIST, Value::Null).await;
    assert!(
        listed.packages.is_empty(),
        "a refused descriptor records nothing"
    );

    drop(local);
    servers.stop().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines, reason = "one exhaustive version matrix")]
async fn prerelease_versions_are_read_by_inspect_and_the_launch_gate() {
    const OUT_OF_RANGE: &str = "outside its runtime's supported range";
    const UNPARSEABLE: &str = "does not match its runtime's declared format";
    // The refusal of a pre-release of a supported release names the suffix, not
    // a broken program (#2674).
    const SUFFIX_ALONE: &str =
        "a pre-release of 1.4.13 that sorts below its runtime's supported minimum 1.4.13";

    let servers = spawn_servers("pkg-prerelease-read").await;
    let mut local = connect_unix(&servers.socket).await;
    let cwd = servers
        .plugins
        .parent()
        .expect("the socket directory")
        .to_path_buf();

    // (printed version, min, below, reported version, supported, refusal); a
    // printed version that is not read reports no version.
    let reads = |printed: &'static str, min, below, supported, refusal| {
        (printed, min, below, Some(printed), supported, refusal)
    };
    let mut cases = vec![
        reads("1.5.0-alpha.1", "1.4.13", "2.0.0", true, None),
        reads("1.4.13", "1.4.13", "2.0.0", true, None),
        reads(
            "1.4.13-alpha.1",
            "1.4.13",
            "2.0.0",
            false,
            Some(SUFFIX_ALONE),
        ),
        reads(
            "1.4.12-alpha.9",
            "1.4.13",
            "2.0.0",
            false,
            Some(OUT_OF_RANGE),
        ),
        reads("1.4.13-rc.1", "1.3.0", "2.0.0", true, None),
        reads(
            "2.0.0-alpha.1",
            "1.4.13",
            "2.0.0",
            false,
            Some(OUT_OF_RANGE),
        ),
        reads(
            "0.9.0-alpha.1",
            "1.4.13",
            "2.0.0",
            false,
            Some(OUT_OF_RANGE),
        ),
    ];
    for printed in [
        "1.4.13+b",
        "1.4.13-01",
        "1.4.13-",
        "1.4.13-alpha..1",
        "1.4-alpha.1",
        "1.4.13-alpha_1",
    ] {
        cases.push((printed, "1.4.13", "2.0.0", None, false, Some(UNPARSEABLE)));
    }
    for (index, (printed, min, below, version, supported, refusal)) in cases.into_iter().enumerate()
    {
        let program = probe_program(
            &servers.plugins,
            &format!("probe-{index}"),
            &format!("fixture {printed}"),
        );
        let (_digest, result) = install_descriptor(
            &mut local,
            &servers.plugins,
            &format!("case-{index}"),
            &probed_descriptor(
                &program,
                &format!("1.0.{index}"),
                PRERELEASE_PARSER,
                (min, below),
                PRERELEASE_FEATURE,
            ),
            false,
        )
        .await;
        result.unwrap_or_else(|error| panic!("{printed}: the descriptor installs: {error:?}"));

        let runtime = inspected_runtime(&mut local).await;
        assert_eq!(
            runtime.version.as_deref(),
            version,
            "{printed} [{min}, {below})"
        );
        assert_eq!(
            runtime.supported,
            Some(supported),
            "{printed} [{min}, {below})"
        );

        // The launch gate refuses exactly what the inventory reports as
        // unsupported; a supported runtime is not launched here.
        if let Some(refusal) = refusal {
            let error = refused_launch(&mut local, &cwd).await;
            assert_eq!(error.code, "agent_runtime_unsupported", "{printed}");
            assert!(error.msg.contains(refusal), "{printed}: {error:?}");
        }
    }

    // The strict parsers still refuse a pre-release.
    let program = probe_program(&servers.plugins, "probe-strict", "fixture 1.5.0-alpha.1");
    let (_digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "strict",
        &probed_descriptor(&program, "2.0.0", "semver-line-v1", ("1.4.13", "2.0.0"), ""),
        false,
    )
    .await;
    result.expect("the strict descriptor installs");
    let runtime = inspected_runtime(&mut local).await;
    assert_eq!((runtime.version, runtime.supported), (None, Some(false)));

    drop(local);
    servers.stop().await;
}

const COMPOSER_ABSENT_MANIFEST: &str = r#"[[rules]]
id = "question"
state = "blocked"
priority = 100
region = "whole_recent"
contains = "which option"
composer_absent = true
"#;

#[tokio::test]
async fn a_manifest_with_composer_absent_installs_only_with_its_feature() {
    let servers = spawn_servers("pkg-composer-absent").await;
    let mut local = connect_unix(&servers.socket).await;
    let program = probe_program(&servers.plugins, "probe-composer", "fixture 1.4.13");

    // The matcher belongs to the feature: without it the package is refused
    // the way a core that does not know the feature refuses it.
    let (_digest, result) = install_with_manifest(
        &mut local,
        &servers.plugins,
        "composer-no-requires",
        &probed_descriptor(&program, "1.0.0", "semver-line-v1", ("1.0.0", "2.0.0"), ""),
        COMPOSER_ABSENT_MANIFEST,
        false,
    )
    .await;
    assert_eq!(
        result.expect_err("composer_absent needs its feature").code,
        "runtime_feature_unsupported"
    );
    let listed: PackageListResult = call(&mut local, method::PACKAGE_LIST, Value::Null).await;
    assert!(
        listed.packages.is_empty(),
        "a refused descriptor records nothing"
    );

    let (_digest, result) = install_with_manifest(
        &mut local,
        &servers.plugins,
        "composer-requires",
        &probed_descriptor(
            &program,
            "1.0.1",
            "semver-line-v1",
            ("1.0.0", "2.0.0"),
            "\"detect-composer-absent-v1\"",
        ),
        COMPOSER_ABSENT_MANIFEST,
        false,
    )
    .await;
    result.expect("the descriptor that requires the feature installs");

    drop(local);
    servers.stop().await;
}

/// A question dialog that replaces the composer, and the composer itself.
const COMPOSER_SCREEN_MANIFEST: &str = r#"[[rules]]
id = "question"
state = "blocked"
priority = 980
region = "whole_recent"
contains = ["which option do you want"]
composer_absent = true

[[rules]]
id = "composer"
state = "idle"
priority = 300
region = "whole_recent"
contains = ["ask anything"]
"#;

/// A program that draws the picker of a dialog whose list scrolled out of a
/// clipped region (the model text above it quotes a rule line, the dialog
/// draws none), or, once `<program>.composer` exists, the same question text
/// above a composer box.
fn dialog_program(plugins: &Path) -> PathBuf {
    write_program(
        plugins,
        "agent-dialog",
        concat!(
            "#!/bin/sh\n",
            "rule='────────────────────────────────────────'\n",
            "printf 'The plan has two steps:\\r\\n%s\\r\\n1. rename the module\\r\\n' \"$rule\"\n",
            "printf 'Which option do you want?\\r\\n'\n",
            "if [ -e \"$0.composer\" ]; then\n",
            "  printf '%s\\r\\nask anything\\r\\n%s\\r\\n' \"$rule\" \"$rule\"\n",
            "else\n",
            "  printf '> first option\\r\\n'\n",
            "fi\n",
            "exec sleep 600\n",
        ),
    )
}

/// The activity the daemon reports for session `id`, once it reports one.
async fn reported_activity<S>(
    framed: &mut Framed<S, LinesCodec>,
    id: &protocol::SessionId,
    expected: protocol::AgentActivity,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let shared = tokio::sync::Mutex::new(framed);
    let shared = &shared;
    pohunek_test_support::wait::wait_until(
        &format!("the session to read {expected:?}"),
        || async move {
            let mut framed = shared.lock().await;
            let info: protocol::SessionInfo =
                call(&mut **framed, method::SESSION_INSPECT, json!(id)).await;
            (info.activity == Some(expected)).then_some(())
        },
    )
    .await;
}

/// A runtime that refuses input while blocked and gates its question dialog on
/// `composer_absent` answers no typed input while the clipped picker is on
/// screen, and answers input again once the screen shows the composer box.
#[tokio::test]
async fn typed_input_is_refused_while_a_composer_absent_dialog_reads_blocked() {
    use protocol::AgentActivity;

    let servers = spawn_servers("pkg-composer-input").await;
    let mut local = connect_unix(&servers.socket).await;
    let program = dialog_program(&servers.plugins);
    let document = descriptor_requiring(
        "\"detect-composer-absent-v1\", \"input-refuse-while-blocked-v1\"",
        "",
    )
    .replace(
        "program = \"/bin/sh\"",
        &format!("program = \"{}\"", program.display()),
    )
    .replace(
        "text_policy = \"unrestricted\"\n",
        "text_policy = \"unrestricted\"\nrefuse_while_blocked = true\n",
    );
    let (_digest, installed) = install_with_manifest(
        &mut local,
        &servers.plugins,
        "agent-dialog",
        &document,
        COMPOSER_SCREEN_MANIFEST,
        false,
    )
    .await;
    installed.expect("the package installs");
    let cwd = servers
        .plugins
        .parent()
        .expect("the socket directory")
        .to_path_buf();

    let typed = json!({ "text": "1" });
    let input = |id: &protocol::SessionId| {
        let mut params = typed.clone();
        params["session_id"] = json!(id);
        params
    };

    let dialog = start_session(&mut local, RUNTIME, &cwd).await;
    reported_activity(&mut local, &dialog, AgentActivity::Blocked).await;
    assert_eq!(
        refusal(&mut local, method::SESSION_INPUT, input(&dialog)).await,
        "session_input_blocked"
    );
    let _: protocol::SessionStopResult =
        call(&mut local, method::SESSION_STOP, json!(dialog)).await;

    // The same question text above a composer box is not a dialog.
    std::fs::write(format!("{}.composer", program.display()), "").expect("select the composer");
    let composer = start_session(&mut local, RUNTIME, &cwd).await;
    reported_activity(&mut local, &composer, AgentActivity::Idle).await;
    let accepted: Value = call(&mut local, method::SESSION_INPUT, input(&composer)).await;
    drop(accepted);
    let _: protocol::SessionStopResult =
        call(&mut local, method::SESSION_STOP, json!(composer)).await;

    drop(local);
    servers.stop().await;
}

const OPEN_RANGE_FEATURE: &str = "\"version-probe-open-range-v1\"";

/// [`probed_descriptor`] for the open-ended range `[min, ..)`: `below` is
/// omitted.
fn open_range_descriptor(program: &Path, version: &str, min: &str, requires: &str) -> String {
    probed_descriptor(
        program,
        version,
        "semver-line-v1",
        (min, "99.0.0"),
        requires,
    )
    .replace(", below = \"99.0.0\"", "")
}

#[tokio::test]
async fn an_open_ended_range_installs_only_with_its_feature_and_as_a_bound_policy() {
    let servers = spawn_servers("pkg-open-range").await;
    let mut local = connect_unix(&servers.socket).await;
    let program = probe_program(&servers.plugins, "probe-open-gate", "fixture 1.4.13");

    // The omission of `below` belongs to the feature: without it the package
    // is refused the way a core that does not know the feature refuses it.
    let (_digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "open-no-requires",
        &open_range_descriptor(&program, "1.0.0", "1.0.0", ""),
        false,
    )
    .await;
    assert_eq!(
        result.expect_err("an open range needs its feature").code,
        "runtime_feature_unsupported"
    );
    // An upper bound without a lower one, and a probe without a bound at all,
    // are not policies.
    for (name, document) in [
        (
            "below-only",
            probed_descriptor(
                &program,
                "1.0.0",
                "semver-line-v1",
                ("1.0.0", "2.0.0"),
                OPEN_RANGE_FEATURE,
            )
            .replace(", min = \"1.0.0\"", ""),
        ),
        (
            "neither",
            open_range_descriptor(&program, "1.0.0", "1.0.0", OPEN_RANGE_FEATURE)
                .replace(", min = \"1.0.0\"", ""),
        ),
    ] {
        let (_digest, result) =
            install_descriptor(&mut local, &servers.plugins, name, &document, false).await;
        assert_eq!(
            result.expect_err(name).code,
            "package_descriptor_invalid",
            "{name}"
        );
    }
    let listed: PackageListResult = call(&mut local, method::PACKAGE_LIST, Value::Null).await;
    assert!(
        listed.packages.is_empty(),
        "a refused descriptor records nothing"
    );

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn an_open_ended_range_admits_every_release_from_min_and_names_the_minimum_it_refuses() {
    let servers = spawn_servers("pkg-open-range-read").await;
    let mut local = connect_unix(&servers.socket).await;
    let cwd = servers
        .plugins
        .parent()
        .expect("the socket directory")
        .to_path_buf();

    // (printed release, supported): the lower bound is inclusive and nothing
    // above it is refused, however far the major moves.
    let cases = [
        ("1.0.0", true),
        ("1.0.1", true),
        ("2.0.0", true),
        ("27.3.1", true),
        ("0.9.9", false),
    ];
    for (index, (printed, supported)) in cases.into_iter().enumerate() {
        let program = probe_program(
            &servers.plugins,
            &format!("probe-open-{index}"),
            &format!("fixture {printed}"),
        );
        let (_digest, result) = install_descriptor(
            &mut local,
            &servers.plugins,
            &format!("open-{index}"),
            &open_range_descriptor(
                &program,
                &format!("1.0.{index}"),
                "1.0.0",
                OPEN_RANGE_FEATURE,
            ),
            false,
        )
        .await;
        result.unwrap_or_else(|error| panic!("{printed}: the open range installs: {error:?}"));

        let runtime = inspected_runtime(&mut local).await;
        assert_eq!(runtime.version.as_deref(), Some(printed), "{printed}");
        assert_eq!(runtime.supported, Some(supported), "{printed}");
        if !supported {
            let error = refused_launch(&mut local, &cwd).await;
            assert_eq!(error.code, "agent_runtime_unsupported", "{printed}");
            assert!(
                error
                    .msg
                    .contains("reports version 0.9.9, below its runtime's supported minimum 1.0.0"),
                "{printed}: {error:?}"
            );
            assert!(
                !error.msg.contains('['),
                "an open range names no interval: {error:?}"
            );
            assert!(error.recover.is_some(), "{printed}: {error:?}");
        }
    }

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn the_revision_parser_takes_an_open_range_and_a_closed_range_with_the_feature_listed() {
    let servers = spawn_servers("pkg-open-revision").await;
    let mut local = connect_unix(&servers.socket).await;
    let cwd = servers
        .plugins
        .parent()
        .expect("the socket directory")
        .to_path_buf();
    for (index, (printed, supported)) in [
        ("1.4.13-R2", true),
        ("1.4.12-R9", false),
        ("127.0.0-R1", true),
    ]
    .into_iter()
    .enumerate()
    {
        let program = probe_program(
            &servers.plugins,
            &format!("probe-open-revision-{index}"),
            &format!("fixture {printed}"),
        );
        let document = probed_descriptor(
            &program,
            &format!("1.2.{index}"),
            REVISION_PARSER,
            ("1.4.13", "99.0.0"),
            &format!("{REVISION_FEATURE}, {OPEN_RANGE_FEATURE}"),
        )
        .replace(", below = \"99.0.0\"", "");
        let (_digest, result) = install_descriptor(
            &mut local,
            &servers.plugins,
            &format!("open-revision-{index}"),
            &document,
            false,
        )
        .await;
        result.unwrap_or_else(|error| panic!("{printed}: the revision range installs: {error:?}"));
        let runtime = inspected_runtime(&mut local).await;
        assert_eq!(runtime.version.as_deref(), Some(printed), "{printed}");
        assert_eq!(runtime.supported, Some(supported), "{printed}");
    }

    // Listing the feature does not oblige a descriptor to leave `below` out.
    let program = probe_program(&servers.plugins, "probe-closed", "fixture 2.0.0");
    let (_digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "closed-with-feature",
        &probed_descriptor(
            &program,
            "1.1.0",
            "semver-line-v1",
            ("1.0.0", "2.0.0"),
            OPEN_RANGE_FEATURE,
        ),
        false,
    )
    .await;
    result.expect("a closed range installs with the feature listed");
    let runtime = inspected_runtime(&mut local).await;
    assert_eq!(
        runtime.supported,
        Some(false),
        "2.0.0 is the first release outside"
    );
    // 2.0.0 is a different major than `min` (1), so it is refused (#2917):
    // the forward-compatible class of `[1.0.0, 2.0.0)` is empty, because
    // `below` is already the next major.
    assert!(!runtime.version_untested, "2.0.0 is refused");
    let error = refused_launch(&mut local, &cwd).await;
    assert!(
        error.msg.contains(
            "reports version 2.0.0, outside its runtime's supported range [1.0.0, 2.0.0)"
        ),
        "{error:?}"
    );
    let program = probe_program(&servers.plugins, "probe-closed-3", "fixture 3.0.0");
    let (_digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "closed-with-feature-3",
        &probed_descriptor(
            &program,
            "1.1.1",
            "semver-line-v1",
            ("1.0.0", "2.0.0"),
            OPEN_RANGE_FEATURE,
        ),
        false,
    )
    .await;
    result.expect("the different-major descriptor installs");
    let error = refused_launch(&mut local, &cwd).await;
    assert!(
        error.msg.contains(
            "reports version 3.0.0, outside its runtime's supported range [1.0.0, 2.0.0)"
        ),
        "{error:?}"
    );

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn a_version_probe_receives_the_descriptors_launch_env() {
    let servers = spawn_servers("pkg-probe-env").await;
    let mut local = connect_unix(&servers.socket).await;
    let cwd = servers
        .plugins
        .parent()
        .expect("the socket directory")
        .to_path_buf();
    // The program prints an in-range release only when the runtime's launch
    // flag is set, so the printed release shows what the probe's environment held.
    let script = "#!/bin/sh\nif [ \"$PI_QUICK_VERSION\" = 1 ]; then printf '%s\\n' 'fixture 1.4.13'; else printf '%s\\n' 'fixture 0.0.1'; fi\n";
    let program = write_program(&servers.plugins, "probe-needs-flag", script);
    for (index, (value, version, supported)) in [("1", "1.4.13", true), ("0", "0.0.1", false)]
        .into_iter()
        .enumerate()
    {
        let mut document = probed_descriptor(
            &program,
            &format!("1.0.{index}"),
            "semver-line-v1",
            ("1.0.0", "2.0.0"),
            LAUNCH_ENV_FEATURE,
        );
        document.push_str(&launch_env_table(&[format!(
            "PI_QUICK_VERSION = \"{value}\""
        )]));
        let (_digest, result) = install_descriptor(
            &mut local,
            &servers.plugins,
            &format!("flag-{value}"),
            &document,
            false,
        )
        .await;
        result.unwrap_or_else(|error| panic!("flag {value} installs: {error:?}"));
        let runtime = inspected_runtime(&mut local).await;
        assert_eq!(
            (runtime.version.as_deref(), runtime.supported),
            (Some(version), Some(supported)),
            "the probe sees the descriptor's launch env (flag {value})"
        );
        // The launch gate probes under the same pairs: the runtime is admitted
        // with its flag and refused without it.
        if supported {
            let id = start_session(&mut local, RUNTIME, &cwd).await;
            let _: protocol::SessionStopResult =
                call(&mut local, method::SESSION_STOP, json!(id)).await;
        } else {
            let error = refused_launch(&mut local, &cwd).await;
            assert_eq!(error.code, "agent_runtime_unsupported", "flag {value}");
            assert!(
                error.msg.contains(
                    "reports version 0.0.1, outside its runtime's supported range [1.0.0, 2.0.0)"
                ),
                "flag {value}: {error:?}"
            );
        }
    }

    drop(local);
    servers.stop().await;
}

/// The check `name` of the daemon's doctor report.
async fn doctor_check<S>(framed: &mut Framed<S, LinesCodec>, name: &str) -> protocol::DoctorCheck
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let report: protocol::DaemonDoctorResult =
        call(framed, method::DAEMON_DOCTOR, Value::Null).await;
    report
        .report
        .checks
        .into_iter()
        .find(|check| check.name == name)
        .unwrap_or_else(|| panic!("the doctor report carries no {name} check"))
}

/// Writes the host profile `name` over the installed fixture package.
fn write_package_profile(servers: &Servers, name: &str, digest: &PackageDigest) {
    std::fs::write(
        servers.agents.join(format!("{name}.toml")),
        format!(
            "base = \"{RUNTIME}\"\npackage = \"acme.runtime.pi\"\ndigest = \"{}\"\n",
            digest.as_str()
        ),
    )
    .expect("write the profile");
}

#[tokio::test]
async fn the_doctor_names_the_minimum_an_open_ended_range_refuses_for_a_profile() {
    let servers = spawn_servers("pkg-doctor-open-range").await;
    let mut local = connect_unix(&servers.socket).await;
    let program = probe_program(&servers.plugins, "probe-below", "fixture 0.9.9");
    let (digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "below-min",
        &open_range_descriptor(&program, "1.0.0", "1.0.0", OPEN_RANGE_FEATURE),
        false,
    )
    .await;
    result.expect("the open range installs");
    write_package_profile(&servers, "below", &digest);

    let check = doctor_check(&mut local, "agent_profile_below").await;
    assert_eq!(check.status, protocol::DoctorStatus::Fail);
    assert!(
        check.detail.starts_with(
            "The configured executable reports version 0.9.9, below its runtime's supported minimum 1.0.0;"
        ),
        "{check:?}"
    );
    assert!(
        !check.detail.contains('['),
        "an open range names no interval: {check:?}"
    );

    drop(local);
    servers.stop().await;
}
