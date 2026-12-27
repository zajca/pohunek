//! `[launch_env]`, fork-data, secret-slot, and rejected-store-line tests
//! (moved out of `package_methods.rs` for the file-size ratchet, #2702).

use super::*;

pub(super) const LAUNCH_ENV_FEATURE: &str = "\"launch-env-v1\"";

/// A `[launch_env]` table with the given `KEY = "value"` lines.
pub(super) fn launch_env_table(lines: &[String]) -> String {
    format!("\n[launch_env]\n{}\n", lines.join("\n"))
}

/// Names a `pi` descriptor cannot declare: outside its namespace, or inside it
/// and saying where something lives, who it is or what to run.
const REFUSED_LAUNCH_ENV_NAMES: &[&str] = &[
    "SSH_AUTH_SOCK",
    "DISPLAY",
    "AWS_REGION",
    "OTHER_FLAG",
    "POHUNEK_X",
    "LD_PRELOAD",
    "DYLD_INSERT_LIBRARIES",
    "XDG_CONFIG_HOME",
    "LC_ALL",
    "PATH",
    "HOME",
    "TMPDIR",
    "NOTIFY_SOCKET",
    "pi_flag",
    "PI_",
    "PI_CONFIG_DIR",
    "PI_AUTH_PATH",
    // Every word after the namespace counts, last or not.
    "PI_EDITOR_DIRS",
    "PI_X_PATHS",
    "PI_RUN_CMD",
    "PI_BIN",
    "PI_NODE_OPTS",
    "PI_OPTIONS",
    "PI_ARGS",
    "PI_FLAGS",
    "PI_EXEC",
    "PI_SHELL",
    "PI_EDITOR",
    "PI_HOOK",
    "PI_PLUGIN",
    "PI_LIB",
    "PI_PRELOAD",
    "PI_CERT",
    "PI_CA",
    "PI_KEYRING",
    "PI_HOME_MODE",
    "PI_CONFIG_LEVEL",
    "PI_PATH_STYLE",
    "PI_PRELOAD_MODE",
    "PI_EXEC_TIMEOUT_MS",
    "PI_HOST",
    "PI_SESSION_ID",
    "PI_API_KEY",
    "PI_TOKEN",
    "PI_BAD-NAME",
];

#[tokio::test]
async fn a_launch_env_table_installs_only_with_its_feature_and_refuses_owned_names() {
    let servers = spawn_servers("pkg-launch-env").await;
    let mut local = connect_unix(&servers.socket).await;
    let pair = |name: &str| launch_env_table(&[format!("{name} = \"1\"")]);

    let (_digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "without-requires",
        &descriptor_requiring("", &pair("PI_NO_UPDATE")),
        false,
    )
    .await;
    assert_eq!(
        result.expect_err("a gated table without requires").code,
        "runtime_feature_unsupported"
    );

    let numbered: Vec<String> = (0..=16).map(|n| format!("PI_FLAG_{n} = \"1\"")).collect();
    // Names outside the runtime's namespace, names inside it that say where
    // something lives or who it is, then values and shapes outside the bounds.
    let mut refused: Vec<(String, String)> = REFUSED_LAUNCH_ENV_NAMES
        .iter()
        .map(|name| ((*name).to_owned(), pair(name)))
        .collect();
    refused.extend([
        (
            "config-home-variable".to_owned(),
            format!(
                "\n[config_home]\nenv = \"PI_STATE\"\ndefault = \".pi\"\n{}",
                pair("PI_STATE")
            ),
        ),
        ("too-many".to_owned(), launch_env_table(&numbered)),
        (
            "number-value".to_owned(),
            launch_env_table(&["PI_FLAG = 1".to_owned()]),
        ),
        (
            "nested-table".to_owned(),
            "\n[launch_env.PI_FLAG]\nvalue = \"1\"\n".to_owned(),
        ),
    ]);
    for (name, tables) in &refused {
        let (_digest, result) = install_descriptor(
            &mut local,
            &servers.plugins,
            name,
            &descriptor_requiring(LAUNCH_ENV_FEATURE, tables),
            false,
        )
        .await;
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
async fn a_runtime_in_a_reserved_namespace_has_no_launch_env() {
    use pohunek_daemon::agent::host::REFUSED_NAMESPACES;

    let servers = spawn_servers("pkg-launch-env-namespace").await;
    let mut local = connect_unix(&servers.socket).await;
    // One scenario per refused family: the runtime named after the family
    // declares a flag in its own namespace and is refused.
    for family in REFUSED_NAMESPACES {
        let runtime = family.trim_end_matches('_').to_ascii_lowercase();
        let name = format!("{}_FLAG", runtime.to_ascii_uppercase());
        let document = descriptor_requiring(
            LAUNCH_ENV_FEATURE,
            &launch_env_table(&[format!("{name} = \"1\"")]),
        )
        .replace("\nid = \"pi\"\n", &format!("\nid = \"{runtime}\"\n"));
        let (_digest, result) =
            install_descriptor(&mut local, &servers.plugins, &runtime, &document, false).await;
        assert_eq!(
            result.expect_err(&runtime).code,
            "package_descriptor_invalid",
            "{family}"
        );
    }

    // A namespace that only resembles a refused one is usable, and `-` and `.`
    // in the runtime id map to `_` in the namespace.
    for (index, (runtime, name)) in [
        ("sshx", "SSHX_FLAG"),
        ("my-agent.x", "MY_AGENT_X_FLAG"),
        // Only `GO_` and the exact Go variable names are refused.
        ("goose", "GOOSE_MODE"),
        // A word of the runtime's own namespace is not a word of the name.
        ("home-agent", "HOME_AGENT_FLAG"),
        ("containerx", "CONTAINERX_FLAG"),
    ]
    .into_iter()
    .enumerate()
    {
        let document = descriptor_requiring(
            LAUNCH_ENV_FEATURE,
            &launch_env_table(&[format!("{name} = \"1\"")]),
        )
        .replace("\nid = \"pi\"\n", &format!("\nid = \"{runtime}\"\n"))
        .replace("version = \"1.0.0\"", &format!("version = \"1.0.{index}\""));
        let (_digest, result) =
            install_descriptor(&mut local, &servers.plugins, runtime, &document, false).await;
        result.unwrap_or_else(|error| panic!("{runtime} installs: {error:?}"));
    }

    // The id itself stays installable; only its `[launch_env]` is refused.
    for (index, runtime) in ["glibc", "malloc", "lua", "dotnet", "cgo", "go"]
        .into_iter()
        .enumerate()
    {
        let document = descriptor_requiring("", "")
            .replace("\nid = \"pi\"\n", &format!("\nid = \"{runtime}\"\n"))
            .replace("version = \"1.0.0\"", &format!("version = \"1.1.{index}\""));
        let (_digest, result) = install_descriptor(
            &mut local,
            &servers.plugins,
            &format!("plain-{runtime}"),
            &document,
            false,
        )
        .await;
        result.unwrap_or_else(|error| panic!("{runtime} without a table installs: {error:?}"));
    }

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn launch_env_tables_within_the_bounds_install() {
    let servers = spawn_servers("pkg-launch-env-bounds").await;
    let mut local = connect_unix(&servers.socket).await;
    let pair = |name: &str| launch_env_table(&[format!("{name} = \"1\"")]);

    let sixteen: Vec<String> = (0..16).map(|n| format!("PI_FLAG_{n} = \"1\"")).collect();
    let accepted = [
        ("one-pair", pair("PI_NO_UPDATE")),
        // Whole words only: a refused word inside a longer one is fine.
        ("pathology", pair("PI_PATHOLOGY")),
        ("carbon", pair("PI_CARBON")),
        ("argsort", pair("PI_ARGSORT")),
        ("editorial", pair("PI_EDITORIAL")),
        ("log-level", pair("PI_LOG_LEVEL")),
        ("theme", pair("PI_THEME")),
        ("bounds", launch_env_table(&sixteen)),
    ];
    for (index, (name, tables)) in accepted.iter().enumerate() {
        let document = descriptor_requiring(LAUNCH_ENV_FEATURE, tables)
            .replace("version = \"1.0.0\"", &format!("version = \"1.0.{index}\""));
        let (_digest, result) =
            install_descriptor(&mut local, &servers.plugins, name, &document, false).await;
        result.unwrap_or_else(|error| panic!("{name} installs: {error:?}"));
    }

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn launch_env_values_are_flag_literals() {
    let servers = spawn_servers("pkg-launch-env-values").await;
    let mut local = connect_unix(&servers.socket).await;
    let long = format!("\"{}\"", "v".repeat(257));
    // TOML sources of values a flag cannot be: a program, a path, a host, a
    // port, a credential, an expansion, another spelling or no value.
    let refused = [
        "\"less\"",
        "\"x\"",
        "\"a/b\"",
        "\"https://h\"",
        "\"h:1\"",
        "\"user@h\"",
        "\"$HOME\"",
        "\"~\"",
        "\"\"",
        "\" 1\"",
        "\"1 \"",
        "\"TRUE\"",
        "\"yes\"",
        "\"2\"",
        "\"-1\"",
        "\"1.5\"",
        "\"8080\"",
        "\"a\\u0007b\"",
        long.as_str(),
    ];
    for (index, value) in refused.iter().enumerate() {
        let (_digest, result) = install_descriptor(
            &mut local,
            &servers.plugins,
            &format!("value-{index}"),
            &descriptor_requiring(
                LAUNCH_ENV_FEATURE,
                &launch_env_table(&[format!("PI_FLAG = {value}")]),
            ),
            false,
        )
        .await;
        assert_eq!(
            result.expect_err(value).code,
            "package_descriptor_invalid",
            "{value}"
        );
    }
    for (index, value) in ["0", "1", "true", "false"].into_iter().enumerate() {
        let document = descriptor_requiring(
            LAUNCH_ENV_FEATURE,
            &launch_env_table(&[format!("PI_FLAG = \"{value}\"")]),
        )
        .replace("version = \"1.0.0\"", &format!("version = \"1.0.{index}\""));
        let (_digest, result) =
            install_descriptor(&mut local, &servers.plugins, value, &document, false).await;
        result.unwrap_or_else(|error| panic!("{value} installs: {error:?}"));
    }

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn every_listed_name_word_is_refused_in_any_position() {
    use pohunek_daemon::agent::host::{GLUED_ENDINGS, LOCATION_WORDS, SECRET_WORDS};

    let servers = spawn_servers("pkg-launch-env-words").await;
    let mut local = connect_unix(&servers.socket).await;
    // Each listed word last, not last, and each glued ending after a letter, so
    // dropping an entry from a list fails here.
    let mut names: Vec<String> = Vec::new();
    for word in SECRET_WORDS.iter().chain(LOCATION_WORDS) {
        names.push(format!("PI_{word}"));
        names.push(format!("PI_{word}_MODE"));
    }
    names.extend(GLUED_ENDINGS.iter().map(|ending| format!("PI_X{ending}")));
    for name in &names {
        let (_digest, result) = install_descriptor(
            &mut local,
            &servers.plugins,
            name,
            &descriptor_requiring(
                LAUNCH_ENV_FEATURE,
                &launch_env_table(&[format!("{name} = \"1\"")]),
            ),
            false,
        )
        .await;
        assert_eq!(
            result.expect_err(name).code,
            "package_descriptor_invalid",
            "{name}"
        );
    }

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn launch_env_pairs_reach_the_version_probe_and_key_its_cache() {
    let servers = spawn_servers("pkg-probe-env").await;
    let mut local = connect_unix(&servers.socket).await;
    let features = format!("{REVISION_FEATURE}, {LAUNCH_ENV_FEATURE}");
    // The program prints its revision from PI_REVISION and nothing else
    // of its environment, so the version is the observation of the pair.
    let program = write_program(
        &servers.plugins,
        "probe-env",
        "#!/bin/sh\nprintf 'fixture 1.4.13-R%s\\n' \"$PI_REVISION\"\n",
    );
    let install = |version: &str, tables: &str| -> String {
        let mut document = probed_descriptor(
            &program,
            version,
            REVISION_PARSER,
            ("1.4.13", "2.0.0"),
            &features,
        );
        document.push_str(tables);
        document
    };

    // Without the table the variable is unset: the probe line has no revision.
    let (_digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "no-table",
        &install("1.0.0", ""),
        false,
    )
    .await;
    result.expect("installs");
    let runtime = inspected_runtime(&mut local).await;
    assert_eq!((runtime.version, runtime.supported), (None, Some(false)));

    // The same program path under a declared pair reports the pair's revision;
    // a later package with another value reports its own, so the probe cache
    // keys on the pairs.
    for (version, value) in [("1.0.1", "0"), ("1.0.2", "1")] {
        let table = launch_env_table(&[format!("PI_REVISION = \"{value}\"")]);
        let (_digest, result) = install_descriptor(
            &mut local,
            &servers.plugins,
            &format!("pair-{value}"),
            &install(version, &table),
            false,
        )
        .await;
        result.expect("installs");
        let runtime = inspected_runtime(&mut local).await;
        assert_eq!(
            runtime.version.as_deref(),
            Some(format!("1.4.13-R{value}").as_str())
        );
        assert_eq!(runtime.supported, Some(true));
    }

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn launch_env_pairs_reach_new_and_resumed_sessions_and_a_profile_overrides_them() {
    let servers = spawn_servers("pkg-launch-env-session").await;
    let mut local = connect_unix(&servers.socket).await;
    let cwd = servers
        .plugins
        .parent()
        .expect("the socket directory")
        .to_path_buf();
    // The program prints only the variable under test, never its environment.
    let program = write_program(
        &servers.plugins,
        "agent-env",
        "#!/bin/sh\nprintf 'LAUNCH_ENV_PAIR=<%s>\\n' \"$PI_MARK\"\nexec sleep 600\n",
    );
    let document = descriptor_requiring(
        LAUNCH_ENV_FEATURE,
        &launch_env_table(&["PI_MARK = \"1\"".to_owned()]),
    )
    .replace(
        "program = \"/bin/sh\"",
        &format!("program = \"{}\"", program.display()),
    );
    let (digest, installed) =
        install_descriptor(&mut local, &servers.plugins, "agent-env", &document, false).await;
    installed.expect("the package installs");
    std::fs::write(
        servers.agents.join("overridden.toml"),
        format!(
            "base = \"{RUNTIME}\"\npackage = \"acme.runtime.pi\"\ndigest = \"{}\"\n\n[env]\nPI_MARK = \"from-profile\"\n",
            digest.as_str()
        ),
    )
    .expect("write the profile");

    // A new session gets the descriptor pair.
    let id = start_session(&mut local, RUNTIME, &cwd).await;
    wait_for_text(&mut local, &id, "LAUNCH_ENV_PAIR=<1>").await;

    // A resumed session is relaunched with the pair of the definition that
    // serves the relaunch.
    let _: protocol::SessionStopResult = call(&mut local, method::SESSION_STOP, json!(id)).await;
    let resumed: protocol::SessionResumeResult =
        call(&mut local, method::SESSION_RESUME, json!(id)).await;
    wait_for_text(&mut local, &resumed.session.id, "LAUNCH_ENV_PAIR=<1>").await;
    let _: protocol::SessionStopResult =
        call(&mut local, method::SESSION_STOP, json!(resumed.session.id)).await;

    // A host profile's `[env]` entry of the same name wins.
    let overridden = start_session(&mut local, "overridden", &cwd).await;
    let text = wait_for_text(&mut local, &overridden, "LAUNCH_ENV_PAIR=<from-profile>").await;
    assert!(!text.contains("LAUNCH_ENV_PAIR=<1>"), "{text:?}");
    let _: protocol::SessionStopResult =
        call(&mut local, method::SESSION_STOP, json!(overridden)).await;

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn a_descriptor_with_or_without_fork_data_installs_and_shows_no_fork() {
    let log = DaemonLog::start();
    let servers = spawn_servers("pkg-fork-data").await;
    let mut local = connect_unix(&servers.socket).await;
    let plain = descriptor("/bin/sh");
    let launch_args = "launch_args = [\"--session-id\", \"{reference}\"]\n";
    let fork = "[fork]\nsupported = true\nargs = [\"--fork\", \"{reference}\"]\n";
    assert!(plain.contains(fork) && plain.contains(launch_args));
    // A descriptor of an earlier release: a `[fork]` table next to an
    // `assign_fork` key.
    let legacy = plain.replace(launch_args, &format!("{launch_args}assign_fork = true\n"));
    // A descriptor of this release: no fork data at all.
    let current = plain
        .replace(fork, "")
        .replace("version = \"1.0.0\"", "version = \"1.0.1\"");
    assert!(!current.contains("[fork]"));
    // The warning names the package id; each descriptor gets a package and a
    // runtime id no other test of the process uses, so the records below are
    // this scenario's alone and the two packages do not serve one runtime.
    let package_line = "id = \"acme.runtime.pi\"";
    let runtime_line = format!("id = \"{RUNTIME}\"");
    assert!(plain.contains(package_line) && plain.contains(&runtime_line));
    for (name, document, warns) in [
        ("legacy-fork", &legacy, true),
        ("current-no-fork", &current, false),
    ] {
        let package = format!("acme.runtime.{name}");
        let document = document
            .replace(package_line, &format!("id = \"{package}\""))
            .replace(&runtime_line, &format!("id = \"{name}\""));
        let (digest, installed) =
            install_descriptor(&mut local, &servers.plugins, name, &document, false).await;
        installed.unwrap_or_else(|error| panic!("{name} installs: {error:?}"));
        let warned = logged_records(&log.path(), "ignoring fork data in the runtime descriptor")
            .into_iter()
            .filter(|record| record["fields"]["runtime"] == package.as_str())
            .count();
        assert_eq!(warned > 0, warns, "{name}: {warned} warnings");
        let inspected: PackageInspectResult = call(
            &mut local,
            method::PACKAGE_INSPECT,
            json!({ "digest": digest }),
        )
        .await;
        let runtime = inspected.runtime.expect("descriptor");
        assert_eq!(
            runtime.launch_args,
            Some(vec!["--session-id".to_owned(), "{reference}".to_owned()]),
            "{name}"
        );
        assert!(runtime.resumable, "{name}");
        let wire = serde_json::to_value(&runtime).expect("serialize the runtime info");
        assert_eq!(wire["forkable"], false, "{name}: forkable is always false");
        for field in ["fork_args", "fork_launch_args"] {
            assert!(wire.get(field).is_none(), "{name}: {field} is not shown");
        }
    }

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn a_secret_slot_naming_a_launch_env_pair_is_refused_at_session_new() {
    const SECRET: &str = "SENTINEL_LAUNCH_ENV_SLOT_6f1e";
    let servers = spawn_servers("pkg-launch-env-slot").await;
    let mut local = connect_unix(&servers.socket).await;
    let (digest, installed) = install_descriptor(
        &mut local,
        &servers.plugins,
        "launch-env-slot",
        &descriptor_requiring(
            LAUNCH_ENV_FEATURE,
            &launch_env_table(&["PI_NO_UPDATE = \"1\"".to_owned()]),
        ),
        false,
    )
    .await;
    installed.expect("a descriptor with a launch_env pair installs");
    let profile = servers.agents.join("flagged.toml");
    std::fs::write(
        &profile,
        format!(
            "base = \"{RUNTIME}\"\npackage = \"acme.runtime.pi\"\ndigest = \"{digest}\"\nsecret_env = [\"PI_NO_UPDATE\"]\n"
        ),
    )
    .expect("write the profile");
    std::fs::set_permissions(&profile, std::fs::Permissions::from_mode(0o600))
        .expect("secure the profile");

    let refused = exchange(
        &mut local,
        method::SESSION_NEW,
        json!({
            "agent": "flagged", "cols": 80, "rows": 24,
            "secret_env": { "PI_NO_UPDATE": SECRET }
        }),
    )
    .await
    .into_result()
    .expect_err("a runtime launch flag is not a slot");

    assert_eq!(refused.code, "secret_env_not_declared", "{refused:?}");
    assert!(
        !format!("{refused:?}").contains(SECRET),
        "the refusal quotes the secret: {refused:?}"
    );
    servers.stop().await;
}

/// A current-schema line of `kind` that no loader accepts.
fn rejected_line(kind: &str) -> String {
    json!({
        "kind": kind,
        "schema_version": pohunek_daemon::store::STORE_SCHEMA_VERSION,
        "unexpected": 1
    })
    .to_string()
}

#[tokio::test]
async fn a_removal_refused_for_an_unreadable_line_keeps_the_package() {
    let unreadable = rejected_line("resume");
    let servers = spawn_servers_over("store-uninstall", Some(&format!("{unreadable}\n"))).await;
    let mut local = connect_unix(&servers.socket).await;
    let (bytes, digest) = archive("/bin/sh");
    let archive_path = servers.plugins.with_file_name("pi.tar.zst");
    std::fs::write(&archive_path, &bytes).expect("write the archive");
    let _: PackageInstallResult = call(
        &mut local,
        method::PACKAGE_INSTALL,
        json!({
            "archive_path": archive_path,
            "trust": { "kind": "explicit_digest", "digest": digest },
            "enable": false,
            "select": false,
            "dry_run": false
        }),
    )
    .await;
    let uninstall = json!({ "digest": digest, "remove_modified": false });

    assert_eq!(
        refusal(&mut local, method::PACKAGE_UNINSTALL, uninstall).await,
        "package_retention_uncertain",
        "a line that may pin the package keeps it installed"
    );

    drop(local);
    servers.stop().await;
}
