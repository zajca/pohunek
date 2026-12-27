//! `[naming]`, assigned-reference-prefix, and index-trust tests (moved out of
//! `package_methods.rs` for the file-size ratchet, #2702).

use super::*;

const NAMING_FEATURE: &str = "\"naming-launch-args-v1\"";

/// A `[naming]` table declaring `tokens` as `launch_args`.
fn naming_table(tokens: &[&str]) -> String {
    let quoted: Vec<String> = tokens.iter().map(|token| format!("\"{token}\"")).collect();
    format!("\n[naming]\nlaunch_args = [{}]\n", quoted.join(", "))
}

/// A program that prints each argument on a line of its own, then a marker.
pub(super) fn argv_program(plugins: &Path) -> PathBuf {
    write_program(
        plugins,
        "agent-argv",
        "#!/bin/sh\nfor a in \"$@\"; do printf 'ARG<%s>\\n' \"$a\"; done\nprintf 'ARGV_END\\n'\nexec sleep 600\n",
    )
}

/// The `fixture` descriptor launching the argv-printing `program`.
fn naming_descriptor(program: &Path, version: &str, naming: &str) -> String {
    let requires = if naming.is_empty() {
        ""
    } else {
        NAMING_FEATURE
    };
    descriptor_requiring(requires, naming)
        .replace(
            "program = \"/bin/sh\"",
            &format!("program = \"{}\"", program.display()),
        )
        .replace("version = \"1.0.0\"", &format!("version = \"{version}\""))
}

/// The arguments the session's agent printed.
pub(super) async fn printed_argv<S>(
    framed: &mut Framed<S, LinesCodec>,
    id: &protocol::SessionId,
) -> Vec<String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let text = wait_for_text(framed, id, "ARGV_END").await;
    text.lines()
        .filter_map(|line| {
            let line = line.trim_end_matches('\r');
            line.strip_prefix("ARG<")?
                .strip_suffix('>')
                .map(str::to_owned)
        })
        .collect()
}

/// `argv` with the generated native reference value dropped: the argument
/// after the first of `flags`.
pub(super) fn without_reference(argv: &[String], flags: &[&str]) -> Vec<String> {
    let mut kept = Vec::new();
    let mut skip = false;
    for arg in argv {
        if std::mem::take(&mut skip) {
            continue;
        }
        skip = flags.contains(&arg.as_str());
        kept.push(arg.clone());
    }
    kept
}

pub(super) fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

#[tokio::test]
async fn naming_args_follow_the_name_each_launch_uses() {
    let servers = spawn_servers_over("pkg-naming-launch", Some("")).await;
    let mut local = connect_unix(&servers.socket).await;
    let cwd = servers
        .plugins
        .parent()
        .expect("the socket directory")
        .to_path_buf();
    let program = argv_program(&servers.plugins);
    let document = naming_descriptor(&program, "1.0.0", &naming_table(&["--name={session_name}"]));
    let (_digest, installed) = install_descriptor(
        &mut local,
        &servers.plugins,
        "agent-naming",
        &document,
        false,
    )
    .await;
    installed.expect("the package installs");
    let create_flags = ["--session-id"];

    // The name sits between the frozen arguments and the native reference.
    let named = start_named_session(&mut local, RUNTIME, &cwd, Some("Alpha")).await;
    let argv = printed_argv(&mut local, &named).await;
    assert_eq!(
        without_reference(&argv, &create_flags),
        strings(&["--model", "fast", "--name=Alpha", "--session-id"])
    );

    // An unnamed session and a whitespace-only name get no group.
    for name in [None, Some("   ")] {
        let id = start_named_session(&mut local, RUNTIME, &cwd, name).await;
        let argv = printed_argv(&mut local, &id).await;
        assert_eq!(
            without_reference(&argv, &create_flags),
            strings(&["--model", "fast", "--session-id"]),
            "{name:?}"
        );
        let _: protocol::SessionStopResult =
            call(&mut local, method::SESSION_STOP, json!(id)).await;
    }

    // A dash-leading name stays one element of the joined form.
    let dashed = start_named_session(&mut local, RUNTIME, &cwd, Some("--help")).await;
    let argv = printed_argv(&mut local, &dashed).await;
    assert_eq!(
        without_reference(&argv, &create_flags),
        strings(&["--model", "fast", "--name=--help", "--session-id"])
    );
    let _: protocol::SessionStopResult =
        call(&mut local, method::SESSION_STOP, json!(dashed)).await;

    // A resume carries the name the record holds now.
    let _: protocol::SessionStopResult = call(&mut local, method::SESSION_STOP, json!(named)).await;
    let _: protocol::SessionRenameResult = call(
        &mut local,
        method::SESSION_RENAME,
        json!({ "session_id": named, "name": "Beta" }),
    )
    .await;
    let resumed: protocol::SessionResumeResult =
        call(&mut local, method::SESSION_RESUME, json!(named)).await;
    let argv = printed_argv(&mut local, &resumed.session.id).await;
    assert_eq!(
        without_reference(&argv, &["--session"]),
        strings(&["--model", "fast", "--name=Beta", "--session"])
    );

    // The persisted resume snapshot never holds a naming token.
    let store = store_text(&servers);
    assert!(store.contains("Beta"), "the record holds the current name");
    assert!(
        !store.contains("--name"),
        "the store holds no naming argument"
    );

    let _: protocol::SessionStopResult =
        call(&mut local, method::SESSION_STOP, json!(resumed.session.id)).await;
    drop(local);
    servers.stop().await;
}

// ---------------------------------------------------------------------------
// `[native_reference] assigned_prefix`: the literal core puts before the id.
// ---------------------------------------------------------------------------

const ASSIGNED_PREFIX_FEATURE: &str = "\"assigned-reference-prefix-v1\"";

/// The `fixture` descriptor launching `program` with `assigned_prefix` set to
/// `prefix` and `requires` as its TOML array body.
fn assigned_prefix_descriptor(program: &Path, requires: &str, prefix: &str) -> String {
    descriptor_requiring(requires, "")
        .replace(
            "program = \"/bin/sh\"",
            &format!("program = \"{}\"", program.display()),
        )
        .replace(
            "launch_args = [\"--session-id\", \"{reference}\"]\n",
            &format!("launch_args = [\"--session-id\", \"{{reference}}\"]\nassigned_prefix = \"{prefix}\"\n"),
        )
}

/// Whether `value` is the hyphenated lowercase UUID tail core generates.
fn is_hyphenated_uuid(value: &str) -> bool {
    value.len() == 36
        && value.chars().enumerate().all(|(index, character)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                character == '-'
            } else {
                matches!(character, '0'..='9' | 'a'..='f')
            }
        })
}

#[tokio::test]
async fn an_assigned_prefix_shapes_the_generated_id_and_survives_resume() {
    let servers = spawn_servers_over("pkg-assigned-prefix", Some("")).await;
    let mut local = connect_unix(&servers.socket).await;
    let cwd = servers
        .plugins
        .parent()
        .expect("the socket directory")
        .to_path_buf();
    let program = argv_program(&servers.plugins);
    let document = assigned_prefix_descriptor(&program, ASSIGNED_PREFIX_FEATURE, "ses_");
    let (_digest, installed) = install_descriptor(
        &mut local,
        &servers.plugins,
        "agent-assigned-prefix",
        &document,
        false,
    )
    .await;
    installed.expect("the package installs");

    let created = start_named_session(&mut local, RUNTIME, &cwd, None).await;
    let info: protocol::SessionInfo =
        call(&mut local, method::SESSION_INSPECT, json!(created)).await;
    let reference = info
        .native_session_id
        .expect("an assigned runtime records its reference");
    let tail = reference
        .strip_prefix("ses_")
        .unwrap_or_else(|| panic!("the declared prefix is in the id: {reference}"));
    assert!(is_hyphenated_uuid(tail), "the tail is a UUID: {reference}");

    // The reference crosses the launch as one argv token, on create and on
    // resume alike.
    let argv = printed_argv(&mut local, &created).await;
    let flag = argv
        .iter()
        .position(|argument| argument == "--session-id")
        .expect("the create launch passes the reference");
    assert_eq!(argv.get(flag + 1), Some(&reference), "{argv:?}");

    let _: protocol::SessionStopResult =
        call(&mut local, method::SESSION_STOP, json!(created)).await;
    let resumed: protocol::SessionResumeResult =
        call(&mut local, method::SESSION_RESUME, json!(created)).await;
    let argv = printed_argv(&mut local, &resumed.session.id).await;
    let flag = argv
        .iter()
        .position(|argument| argument == "--session")
        .expect("the resume launch passes the reference");
    assert_eq!(argv.get(flag + 1), Some(&reference), "{argv:?}");

    // The durable record holds the value the launch passed.
    assert!(
        store_text(&servers).contains(&reference),
        "the store holds the generated reference"
    );

    let _: protocol::SessionStopResult =
        call(&mut local, method::SESSION_STOP, json!(resumed.session.id)).await;
    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn an_assigned_prefix_installs_only_as_a_short_plain_literal() {
    let servers = spawn_servers("pkg-assigned-prefix-forms").await;
    let mut local = connect_unix(&servers.socket).await;
    let program = argv_program(&servers.plugins);

    for prefix in ["ses_", "x", "a_b_c", "________"] {
        let (_digest, result) = install_descriptor(
            &mut local,
            &servers.plugins,
            "accepted",
            &assigned_prefix_descriptor(&program, ASSIGNED_PREFIX_FEATURE, prefix),
            true,
        )
        .await;
        result.unwrap_or_else(|error| panic!("{prefix:?} is accepted: {error:?}"));
    }

    for prefix in ["", "ses-", "Ses_", "ses_1", "_________", "ses_é"] {
        let (_digest, result) = install_descriptor(
            &mut local,
            &servers.plugins,
            "refused",
            &assigned_prefix_descriptor(&program, ASSIGNED_PREFIX_FEATURE, prefix),
            true,
        )
        .await;
        assert_eq!(
            result.expect_err(prefix).code,
            "package_descriptor_invalid",
            "{prefix:?}"
        );
    }

    // The key belongs to its feature.
    let (_digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "without-its-feature",
        &assigned_prefix_descriptor(&program, "", "ses_"),
        true,
    )
    .await;
    assert_eq!(
        result.expect_err("a prefix needs its feature").code,
        "runtime_feature_unsupported"
    );

    // Only an assigned strategy generates a reference core can prefix.
    let hook = assigned_prefix_descriptor(&program, ASSIGNED_PREFIX_FEATURE, "ses_")
        .replace(
            "strategy = \"assigned\"\nlaunch_args = [\"--session-id\", \"{reference}\"]\nassigned_prefix = \"ses_\"",
            "strategy = \"hook\"\nassigned_prefix = \"ses_\"",
        );
    assert!(
        !hook.contains("launch_args"),
        "the hook form carries no template"
    );
    let (_digest, result) =
        install_descriptor(&mut local, &servers.plugins, "hook-strategy", &hook, true).await;
    assert_eq!(
        result.expect_err("a hook runtime generates nothing").code,
        "package_descriptor_invalid"
    );

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn a_profile_backed_launch_gets_the_naming_args() {
    let servers = spawn_servers("pkg-naming-profile").await;
    let mut local = connect_unix(&servers.socket).await;
    let cwd = servers
        .plugins
        .parent()
        .expect("the socket directory")
        .to_path_buf();
    let program = argv_program(&servers.plugins);
    let document = naming_descriptor(&program, "1.0.0", &naming_table(&["--name={session_name}"]));
    let (digest, installed) = install_descriptor(
        &mut local,
        &servers.plugins,
        "agent-naming",
        &document,
        false,
    )
    .await;
    installed.expect("the package installs");
    std::fs::write(
        servers.agents.join("profiled.toml"),
        format!(
            "base = \"{RUNTIME}\"\npackage = \"acme.runtime.pi\"\ndigest = \"{}\"\nprogram = \"{}\"\nargs = [\"--from-profile\"]\n",
            digest.as_str(),
            program.display()
        ),
    )
    .expect("write the profile");

    let id = start_named_session(&mut local, "profiled", &cwd, Some("Prof")).await;
    let argv = printed_argv(&mut local, &id).await;
    assert_eq!(
        without_reference(&argv, &["--session-id"]),
        strings(&["--from-profile", "--name=Prof", "--session-id"])
    );
    let _: protocol::SessionStopResult = call(&mut local, method::SESSION_STOP, json!(id)).await;
    drop(local);
    servers.stop().await;
}

/// Creates sessions named with plain and dash-leading names and checks the pair
/// group each launch carries and the warning a withheld group logs.
async fn assert_pair_creates(
    local: &mut Framed<UnixStream, LinesCodec>,
    cwd: &Path,
    log_dir: &Path,
) {
    let create_flags = ["--session-id"];

    for (name, expected) in [
        (
            "Two Words",
            strings(&["--model", "fast", "--name", "Two Words", "--session-id"]),
        ),
        ("--offline", strings(&["--model", "fast", "--session-id"])),
        ("-n", strings(&["--model", "fast", "--session-id"])),
    ] {
        let id = start_named_session(local, RUNTIME, cwd, Some(name)).await;
        let argv = printed_argv(local, &id).await;
        assert_eq!(without_reference(&argv, &create_flags), expected, "{name}");
        // The withheld group is logged with the session id, never the name.
        let warned: Vec<Value> = logged_records(log_dir, "starts with a dash")
            .into_iter()
            .filter(|record| record["fields"]["session_id"] == id.0.as_str())
            .collect();
        assert_eq!(
            warned.len(),
            usize::from(name.starts_with('-')),
            "{name}: {warned:?}"
        );
        for record in &warned {
            assert_eq!(record["level"], "WARN", "{record}");
            assert!(!record.to_string().contains(name), "{record}");
        }
        let _: protocol::SessionStopResult = call(local, method::SESSION_STOP, json!(id)).await;
    }
}

/// The pair form `["--name", "{session_name}"]` hands the name over as a
/// separate element, after the contributor arguments and before the native
/// reference; a name with interior spaces stays one element, a dash-leading
/// name is withheld with its flag at create and resume, and a resume carries
/// the name the record holds now.
#[tokio::test]
async fn pair_naming_args_follow_the_name_each_launch_uses() {
    let servers = spawn_servers_over("pkg-naming-pair", Some("")).await;
    let log = DaemonLog::start();
    let log_dir = log.path();
    let mut local = connect_unix(&servers.socket).await;
    let cwd = servers
        .plugins
        .parent()
        .expect("the socket directory")
        .to_path_buf();
    let program = argv_program(&servers.plugins);
    let document = naming_descriptor(
        &program,
        "1.0.0",
        &naming_table(&["--name", "{session_name}"]),
    );
    let (_digest, installed) = install_descriptor(
        &mut local,
        &servers.plugins,
        "agent-naming-pair",
        &document,
        false,
    )
    .await;
    installed.expect("the pair form installs");
    assert_pair_creates(&mut local, &cwd, &log_dir).await;

    // A rename to a plain name reaches the next resume; a rename to a
    // dash-leading name withholds the group from it.
    let named = start_named_session(&mut local, RUNTIME, &cwd, Some("Alpha")).await;
    let _: protocol::SessionStopResult = call(&mut local, method::SESSION_STOP, json!(named)).await;
    for (rename, expected) in [
        (
            "Beta",
            strings(&["--model", "fast", "--name", "Beta", "--session"]),
        ),
        ("--Gamma", strings(&["--model", "fast", "--session"])),
    ] {
        let _: protocol::SessionRenameResult = call(
            &mut local,
            method::SESSION_RENAME,
            json!({ "session_id": named, "name": rename }),
        )
        .await;
        let resumed: protocol::SessionResumeResult =
            call(&mut local, method::SESSION_RESUME, json!(named)).await;
        let argv = printed_argv(&mut local, &resumed.session.id).await;
        assert_eq!(
            without_reference(&argv, &["--session"]),
            expected,
            "{rename}"
        );
        let _: protocol::SessionStopResult =
            call(&mut local, method::SESSION_STOP, json!(named)).await;
    }

    drop(local);
    servers.stop().await;
}

/// Every record of the production JSON log files in `log_dir`.
pub(super) fn log_records(log_dir: &Path) -> Vec<Value> {
    let mut records = Vec::new();
    for entry in std::fs::read_dir(log_dir).expect("the capture directory") {
        let text = std::fs::read_to_string(entry.expect("a log file").path()).unwrap_or_default();
        records.extend(
            text.lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok()),
        );
    }
    records
}

/// The production JSON log records in `log_dir` whose message mentions
/// `needle`.
pub(super) fn logged_records(log_dir: &Path, needle: &str) -> Vec<Value> {
    log_records(log_dir)
        .into_iter()
        .filter(|record| {
            record["fields"]["message"]
                .as_str()
                .is_some_and(|message| message.contains(needle))
        })
        .collect()
}

/// `[naming]` tables the grammar refuses, next to the valid `valid` table.
fn refused_naming_tables(valid: &str) -> Vec<(&'static str, String)> {
    let nine = [
        "--a",
        "--b",
        "--c",
        "--d",
        "--e",
        "--f",
        "--g",
        "--h",
        "--n={session_name}",
    ];
    vec![
        ("bare", naming_table(&["{session_name}"])),
        ("after-double-dash", naming_table(&["--", "{session_name}"])),
        ("after-single-dash", naming_table(&["-", "{session_name}"])),
        (
            "after-joined-flag",
            naming_table(&["--zq9=y", "{session_name}"]),
        ),
        (
            "after-literal",
            naming_table(&["zq9name", "{session_name}"]),
        ),
        (
            "after-triple-dash",
            naming_table(&["---zq9", "{session_name}"]),
        ),
        (
            "two-pairs",
            naming_table(&["--name", "{session_name}", "--zq9also", "{session_name}"]),
        ),
        (
            "two",
            naming_table(&["--name={session_name}", "--zq9also={session_name}"]),
        ),
        ("none", naming_table(&["--name"])),
        (
            "text-after",
            naming_table(&["--marker-flag={session_name}tail"]),
        ),
        ("no-dash", naming_table(&["name={session_name}"])),
        ("no-equals", naming_table(&["-n{session_name}"])),
        (
            "reference",
            naming_table(&["--name={session_name}", "{reference}"]),
        ),
        (
            "other-brace",
            naming_table(&["--name={session_name}", "{x}"]),
        ),
        ("empty-list", naming_table(&[])),
        ("empty-token", naming_table(&["--name={session_name}", ""])),
        ("nine", naming_table(&nine)),
        (
            "long-prefix",
            naming_table(&[&format!("--{}={{session_name}}", "p".repeat(1000))]),
        ),
        ("unknown-key", format!("{valid}other = 1\n")),
    ]
}

#[tokio::test]
async fn naming_args_install_only_with_their_feature_and_in_a_valid_shape() {
    let servers = spawn_servers("pkg-naming-install").await;
    let mut local = connect_unix(&servers.socket).await;
    let valid = naming_table(&["--name={session_name}"]);

    let (_digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "without-requires",
        &descriptor_requiring("", &valid),
        false,
    )
    .await;
    assert_eq!(
        result.expect_err("a gated table without requires").code,
        "runtime_feature_unsupported"
    );

    let cases = refused_naming_tables(&valid);
    for (name, tables) in &cases {
        let (_digest, result) = install_descriptor(
            &mut local,
            &servers.plugins,
            name,
            &descriptor_requiring(NAMING_FEATURE, tables),
            false,
        )
        .await;
        let error = result.expect_err(name);
        assert_eq!(error.code, "package_descriptor_invalid", "{name}");
        // A refusal never reflects a token of the table it refuses; tokens of
        // one or two characters would match the reason's own words.
        for token in tables
            .lines()
            .filter_map(|line| line.strip_prefix("launch_args = ["))
            .flat_map(|list| list.trim_end_matches(']').split(", "))
            .map(|token| token.trim_matches('"'))
            .filter(|token| token.len() > 2 && *token != "{session_name}")
        {
            assert!(!error.msg.contains(token), "{name}: {token}: {}", error.msg);
        }
    }

    // The placeholder is not a launch argument of the runtime itself.
    let (_digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "in-args",
        &descriptor("/bin/sh").replace(
            "args = [\"--model\", \"fast\"]",
            "args = [\"--model\", \"--name={session_name}\"]",
        ),
        false,
    )
    .await;
    assert_eq!(
        result.expect_err("a placeholder in runtime.args").code,
        "package_descriptor_invalid"
    );

    let listed: PackageListResult = call(&mut local, method::PACKAGE_LIST, Value::Null).await;
    assert!(
        listed.packages.is_empty(),
        "a refused descriptor records nothing"
    );
    let (_digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "valid",
        &descriptor_requiring(NAMING_FEATURE, &valid),
        false,
    )
    .await;
    result.expect("the joined form installs with its feature");

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn a_session_pinned_before_naming_args_resumes_without_the_name() {
    let servers = spawn_servers("pkg-naming-pinned").await;
    let mut local = connect_unix(&servers.socket).await;
    let cwd = servers
        .plugins
        .parent()
        .expect("the socket directory")
        .to_path_buf();
    let program = argv_program(&servers.plugins);
    let (_digest, installed) = install_descriptor(
        &mut local,
        &servers.plugins,
        "agent-plain",
        &naming_descriptor(&program, "1.0.0", ""),
        false,
    )
    .await;
    installed.expect("the plain package installs");
    let id = start_named_session(&mut local, RUNTIME, &cwd, Some("Delta")).await;
    let _ = printed_argv(&mut local, &id).await;
    let _: protocol::SessionStopResult = call(&mut local, method::SESSION_STOP, json!(id)).await;

    let (_digest, installed) = install_descriptor(
        &mut local,
        &servers.plugins,
        "agent-naming",
        &naming_descriptor(&program, "1.0.1", &naming_table(&["--name={session_name}"])),
        false,
    )
    .await;
    installed.expect("the naming package installs");

    let resumed: protocol::SessionResumeResult =
        call(&mut local, method::SESSION_RESUME, json!(id)).await;
    let argv = printed_argv(&mut local, &resumed.session.id).await;
    assert_eq!(
        without_reference(&argv, &["--session"]),
        strings(&["--model", "fast", "--session"])
    );
    let _: protocol::SessionStopResult =
        call(&mut local, method::SESSION_STOP, json!(resumed.session.id)).await;
    drop(local);
    servers.stop().await;
}

/// The trust of a host whose anchor holds a throwaway root, with the plugin
/// index channel naming that root when `channel` is set.
fn index_trust(channel: bool) -> CatalogTrust {
    let root = root_of(&test_key(), WINDOW_START, WINDOW_END);
    let anchor = HostTrustAnchor::new(vec![root.clone()], Vec::new()).expect("anchor");
    CatalogTrust::Loaded(if channel {
        anchor.with_index(IndexTrust::Loaded(Box::new(root)))
    } else {
        anchor
    })
}

/// Whether `host.inspect` reports plugin index installs, over a request that
/// probes runtimes (`full`) or only asks for the flags.
async fn index_flag<S>(framed: &mut Framed<S, LinesCodec>, params: Value) -> bool
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let capabilities: HostCapabilities = call(framed, method::HOST_INSPECT, params).await;
    capabilities.package_install_index_supported
}

#[tokio::test]
async fn the_index_trust_kind_is_served_only_with_a_loaded_channel() {
    let (bytes, _digest) = archive("/bin/sh");
    for (tag, trust, flag, code) in [
        (
            "index-wire-channel",
            index_trust(true),
            true,
            "package_source_unreadable",
        ),
        (
            "index-wire-no-channel",
            index_trust(false),
            false,
            "official_trust_unavailable",
        ),
        (
            "index-wire-no-anchor",
            CatalogTrust::Absent,
            false,
            "official_trust_unavailable",
        ),
    ] {
        let servers = spawn_servers_trusting(tag, None, trust).await;
        let mut local = connect_unix(&servers.socket).await;
        assert_eq!(index_flag(&mut local, Value::Null).await, flag, "{tag}");
        assert_eq!(
            index_flag(&mut local, json!({ "skip_runtime_probes": true })).await,
            flag,
            "{tag}"
        );

        // A missing index file is refused as unreadable only when the host
        // serves the kind; the dispatch itself is what the code proves.
        let archive_path = servers.plugins.with_file_name("pi.tar.zst");
        std::fs::write(&archive_path, &bytes).expect("write the archive");
        let missing = servers.plugins.with_file_name("absent-index.json");
        let refused = refusal(
            &mut local,
            method::PACKAGE_INSTALL,
            json!({
                "archive_path": archive_path,
                "trust": { "kind": "index", "index_path": missing },
                "enable": false,
                "select": false,
                "dry_run": false
            }),
        )
        .await;
        assert_eq!(refused, code, "{tag}");
        servers.stop().await;
    }
}
