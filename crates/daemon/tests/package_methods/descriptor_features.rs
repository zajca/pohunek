//! Descriptor feature-gate and validation tests (moved out of
//! `package_methods.rs` for the file-size ratchet, #2702).

use super::*;

#[tokio::test]
async fn a_descriptor_with_an_invalid_transcript_declaration_is_refused() {
    use pohunek_daemon::agent::host::{MAX_TRANSCRIPT_DIR_BYTES, MAX_TRANSCRIPT_DIR_COMPONENTS};

    let servers = spawn_servers("pkg-transcripts").await;
    let mut local = connect_unix(&servers.socket).await;
    let declared =
        |parser: &str, dir: &str| format!("{CONFIG_HOME_TABLE}{}", transcripts_table(parser, dir));
    let refused = [
        ("unknown-parser", declared("jsonl-head-v9", "sessions")),
        ("escaping-dir", declared("jsonl-head-v1", "../sessions")),
        (
            "nested-escape",
            declared("jsonl-head-v1", "logs/../../sessions"),
        ),
        ("absolute-dir", declared("jsonl-head-v1", "/var/log/acme")),
        ("empty-segment", declared("jsonl-head-v1", "logs//chats")),
        ("dot-segment", declared("jsonl-head-v1", "./sessions")),
        ("empty-dir", declared("jsonl-head-v1", "")),
        (
            "over-long-dir",
            declared("jsonl-head-v1", &"a".repeat(MAX_TRANSCRIPT_DIR_BYTES + 1)),
        ),
        (
            "over-deep-dir",
            declared(
                "jsonl-head-v1",
                &["a"; MAX_TRANSCRIPT_DIR_COMPONENTS + 1].join("/"),
            ),
        ),
        (
            "without-config-home",
            transcripts_table("jsonl-head-v1", "sessions"),
        ),
        (
            "unknown-key",
            format!("{}extra = 1\n", declared("jsonl-head-v1", "sessions")),
        ),
        (
            "missing-dir",
            format!("{CONFIG_HOME_TABLE}\n[transcripts]\nparser = \"jsonl-head-v1\"\n"),
        ),
    ];
    for (name, tables) in &refused {
        let error = install_with_tables(&mut local, &servers.plugins, name, tables)
            .await
            .expect_err(name);
        assert_eq!(error.code, "package_descriptor_invalid", "{name}");
    }
    let listed: PackageListResult = call(&mut local, method::PACKAGE_LIST, Value::Null).await;
    assert!(
        listed.packages.is_empty(),
        "a refused descriptor records nothing"
    );

    install_with_tables(
        &mut local,
        &servers.plugins,
        "valid",
        &declared("jsonl-head-v1", "logs/chats"),
    )
    .await
    .expect("a valid declaration installs");
    assert!(supported_agents(&mut local)
        .await
        .contains(&RUNTIME.to_owned()));

    drop(local);
    servers.stop().await;
}

#[tokio::test]
async fn a_descriptor_requiring_an_unknown_runtime_feature_is_refused() {
    let servers = spawn_servers("pkg-requires").await;
    let mut local = connect_unix(&servers.socket).await;
    let plain = descriptor("/bin/sh");
    let requiring = |requires: &str| {
        plain.replace(
            "runtime_api = 1\n",
            &format!("runtime_api = 1\nrequires = {requires}\n"),
        )
    };

    let (_digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "unknown-feature",
        &requiring("[\"later-v1\"]"),
        false,
    )
    .await;
    let error = result.expect_err("an unknown feature is refused");
    assert_eq!(error.code, "runtime_feature_unsupported");
    let many = (0..=16)
        .map(|number| format!("\"f-v{number}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let malformed = [
        ("not-an-id", "[\"Later\"]".to_owned()),
        ("no-version", "[\"later\"]".to_owned()),
        ("duplicate", "[\"a-v1\", \"a-v1\"]".to_owned()),
        ("too-long", format!("[\"{}-v1\"]", "a".repeat(64))),
        ("too-many", format!("[{many}]")),
    ];
    for (name, requires) in &malformed {
        let (_digest, result) = install_descriptor(
            &mut local,
            &servers.plugins,
            name,
            &requiring(requires),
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

    let (_digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "empty-requires",
        &requiring("[]"),
        false,
    )
    .await;
    result.expect("an empty requires installs");

    drop(local);
    servers.stop().await;
}

/// The Pi-shaped descriptor listing `requires` (a TOML array body) before its
/// first table, followed by `tables`.
pub(super) fn descriptor_requiring(requires: &str, tables: &str) -> String {
    descriptor("/bin/sh").replace(
        "runtime_api = 1\n",
        &format!("runtime_api = 1\nrequires = [{requires}]\n"),
    ) + tables
}

/// A `[config_home]` table declaring `subdir` below `ACME_HOME`.
fn subdir_home_table(subdir: &str) -> String {
    format!("\n[config_home]\nenv = \"ACME_HOME\"\nsubdir = \"{subdir}\"\ndefault = \".acme\"\n")
}

#[tokio::test]
async fn a_config_home_subdir_installs_only_with_its_feature_and_as_a_plain_path() {
    use pohunek_daemon::agent::host::{MAX_TRANSCRIPT_DIR_BYTES, MAX_TRANSCRIPT_DIR_COMPONENTS};

    let servers = spawn_servers("pkg-subdir").await;
    let mut local = connect_unix(&servers.socket).await;
    let feature = "\"config-home-subdir-v1\"";

    let (_digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "without-requires",
        &descriptor_requiring("", &subdir_home_table("muse")),
        false,
    )
    .await;
    assert_eq!(
        result.expect_err("a gated key without requires").code,
        "runtime_feature_unsupported"
    );

    let too_long = "a".repeat(MAX_TRANSCRIPT_DIR_BYTES + 1);
    let too_deep = ["a"; MAX_TRANSCRIPT_DIR_COMPONENTS + 1].join("/");
    for (name, subdir) in [
        ("absolute", "/etc"),
        ("empty", ""),
        ("parent", "../muse"),
        ("nested-parent", "a/../b"),
        ("empty-segment", "a//b"),
        ("tilde", "~/muse"),
        ("glob", "mu*"),
        ("space", "a b"),
        ("too-long", too_long.as_str()),
        ("too-deep", too_deep.as_str()),
    ] {
        let (_digest, result) = install_descriptor(
            &mut local,
            &servers.plugins,
            name,
            &descriptor_requiring(feature, &subdir_home_table(subdir)),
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

    let (_digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "valid",
        &descriptor_requiring(feature, &subdir_home_table("muse")),
        false,
    )
    .await;
    result.expect("a plain subdir with its feature installs");

    drop(local);
    servers.stop().await;
}

/// `[config_home]` plus an `[agent_skill]` table naming `root` and `dir`.
fn agent_skill_tables(root: &str, dir: &str) -> String {
    format!("{CONFIG_HOME_TABLE}\n[agent_skill]\nroot = \"{root}\"\ndir = \"{dir}\"\n")
}

#[tokio::test]
async fn an_agent_skill_location_installs_only_with_its_feature_and_as_a_closed_skills_path() {
    let servers = spawn_servers("pkg-agent-skill").await;
    let mut local = connect_unix(&servers.socket).await;
    let feature = "\"agent-skill-v1\"";

    let (_digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "without-requires",
        &descriptor_requiring("", &agent_skill_tables("config_home", "skills")),
        false,
    )
    .await;
    assert_eq!(
        result.expect_err("a gated table without requires").code,
        "runtime_feature_unsupported"
    );

    for (name, root, dir) in [
        ("unknown-root", "system", "skills"),
        ("config-home-not-skills", "config_home", "plugins"),
        ("config-home-parent", "config_home", "../skills"),
        ("config-home-absolute", "config_home", "/skills"),
        ("user-home-other", "user_home", "skills"),
        ("user-home-nested", "user_home", ".agents/skills/x"),
    ] {
        let (_digest, result) = install_descriptor(
            &mut local,
            &servers.plugins,
            name,
            &descriptor_requiring(feature, &agent_skill_tables(root, dir)),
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

    for (name, root, dir) in [
        ("valid-config-home", "config_home", "tools/skills"),
        ("valid-user-home", "user_home", ".agents/skills"),
    ] {
        let (_digest, result) = install_descriptor(
            &mut local,
            &servers.plugins,
            name,
            &descriptor_requiring(feature, &agent_skill_tables(root, dir)),
            true,
        )
        .await;
        result.unwrap_or_else(|error| panic!("{name} validates: {error:?}"));
    }

    drop(local);
    servers.stop().await;
}

const DATA_ROOT_FEATURE: &str = "\"transcripts-data-root-v1\"";

/// A `[transcripts]` table whose tree lies below a root of its own.
fn data_root_transcripts(parser: &str, extra: &str) -> String {
    format!(
        "\n[transcripts]\nparser = \"{parser}\"\ndir = \"acme/sessions\"\n\
         root_env = \"ACME_DATA\"\nroot_home = \".local/share\"\n{extra}"
    )
}

/// The Pi-shaped descriptor with a `hook` strategy declaring `existence`.
fn hook_descriptor(requires: &str, existence: &str, tables: &str) -> String {
    descriptor_requiring(requires, tables)
        .replace(
            "strategy = \"assigned\"\nlaunch_args = [\"--session-id\", \"{reference}\"]\n",
            "strategy = \"hook\"\n",
        )
        .replace("check = \"none\"\n", &format!("{existence}\n"))
}

/// A `[native_reference.existence]` body naming the conversation directory.
const DIR_NAME_EXISTENCE: &str = "check = \"file\"\nroot_env = \"ACME_DATA\"\n\
     root_home = \".local/share\"\ndir = \"acme/sessions\"\ndir_name = \"{reference}\"\n\
     file_name = \"session.jsonl\"\nmax_depth = 3";

/// Installs each `(name, document)` and asserts the result code of all of them.
async fn assert_install_codes(
    local: &mut Framed<UnixStream, LinesCodec>,
    plugins: &Path,
    cases: &[(&str, String)],
    code: &str,
) {
    for (name, document) in cases {
        let (_digest, result) = install_descriptor(local, plugins, name, document, false).await;
        assert_eq!(result.expect_err(name).code, code, "{name}");
    }
}

/// Descriptors whose `[transcripts]` table (derived from `plain`) is invalid.
fn invalid_data_root_tables(plain: &str) -> Vec<(&'static str, String)> {
    [
        (
            "only-root-env",
            "\n[transcripts]\nparser = \"jsonl-head-v1\"\ndir = \"a\"\nroot_env = \"ACME_DATA\"\n"
                .to_owned(),
        ),
        (
            "only-root-home",
            "\n[transcripts]\nparser = \"jsonl-head-v1\"\ndir = \"a\"\nroot_home = \".local\"\n"
                .to_owned(),
        ),
        (
            "no-root-no-home",
            "\n[transcripts]\nparser = \"jsonl-head-v1\"\ndir = \"a\"\n".to_owned(),
        ),
        ("lower-env", plain.replace("ACME_DATA", "acme_data")),
        ("reserved-env", plain.replace("ACME_DATA", "POHUNEK_DATA")),
        ("absolute-home", plain.replace(".local/share", "/srv/share")),
        ("parent-home", plain.replace(".local/share", "../share")),
        (
            "dir-too-deep",
            plain.replace("acme/sessions", &["a"; 9].join("/")),
        ),
        (
            "depth-zero",
            data_root_transcripts("jsonl-head-v1", "max_depth = 0\n"),
        ),
        (
            "depth-over",
            data_root_transcripts("jsonl-head-v1", "max_depth = 7\n"),
        ),
        (
            "depth-huge",
            data_root_transcripts("jsonl-head-v1", "max_depth = 300\n"),
        ),
        (
            "depth-negative",
            data_root_transcripts("jsonl-head-v1", "max_depth = -1\n"),
        ),
        (
            "depth-text",
            data_root_transcripts("jsonl-head-v1", "max_depth = \"4\"\n"),
        ),
    ]
    .into_iter()
    .map(|(name, tables)| (name, descriptor_requiring(DATA_ROOT_FEATURE, &tables)))
    .collect()
}

#[tokio::test]
async fn a_transcript_root_of_its_own_installs_only_with_its_feature_and_valid() {
    let servers = spawn_servers("pkg-data-root").await;
    let mut local = connect_unix(&servers.socket).await;
    let plain = data_root_transcripts("jsonl-head-v1", "");

    // Every key and the parser the feature owns is refused without `requires`.
    let gated = [
        ("root-keys", plain.clone()),
        (
            "max-depth",
            "\n[config_home]\nenv = \"ACME_HOME\"\ndefault = \".acme\"\n\
             [transcripts]\nparser = \"jsonl-head-v1\"\ndir = \"sessions\"\nmax_depth = 2\n"
                .to_owned(),
        ),
        (
            "parser",
            "\n[config_home]\nenv = \"ACME_HOME\"\ndefault = \".acme\"\n\
             [transcripts]\nparser = \"muse-session-v1\"\ndir = \"sessions\"\n"
                .to_owned(),
        ),
    ]
    .map(|(name, tables)| (name, descriptor_requiring("", &tables)));
    assert_install_codes(
        &mut local,
        &servers.plugins,
        &gated,
        "runtime_feature_unsupported",
    )
    .await;

    let refused = invalid_data_root_tables(&plain);
    assert_install_codes(
        &mut local,
        &servers.plugins,
        &refused,
        "package_descriptor_invalid",
    )
    .await;
    // The variable that relocates the root is not a `[launch_env]` name.
    let both = format!("{DATA_ROOT_FEATURE}, \"launch-env-v1\"");
    let owned = [(
        "launch-env-root",
        descriptor_requiring(
            &both,
            &(plain.replace("ACME_DATA", "PI_DATA") + "\n[launch_env]\nPI_DATA = \"1\"\n"),
        ),
    )];
    assert_install_codes(
        &mut local,
        &servers.plugins,
        &owned,
        "package_descriptor_invalid",
    )
    .await;
    let listed: PackageListResult = call(&mut local, method::PACKAGE_LIST, Value::Null).await;
    assert!(
        listed.packages.is_empty(),
        "a refused descriptor records nothing"
    );

    let accepted = [
        ("own-root", plain),
        (
            "bounded-walk",
            data_root_transcripts("jsonl-head-v1", "max_depth = 6\n"),
        ),
        (
            "muse-parser",
            data_root_transcripts("muse-session-v1", "max_depth = 4\n"),
        ),
    ];
    for (index, (name, tables)) in accepted.iter().enumerate() {
        let document = descriptor_requiring(DATA_ROOT_FEATURE, tables)
            .replace("version = \"1.0.0\"", &format!("version = \"1.0.{index}\""));
        let (_digest, result) =
            install_descriptor(&mut local, &servers.plugins, name, &document, false).await;
        result.unwrap_or_else(|error| panic!("{name} installs: {error:?}"));
    }

    drop(local);
    servers.stop().await;
}

const CLINE_SESSION_FEATURE: &str = "\"transcripts-cline-session-v1\"";

#[tokio::test]
async fn the_cline_session_parser_installs_only_with_its_feature() {
    let servers = spawn_servers("pkg-cline-session").await;
    let mut local = connect_unix(&servers.socket).await;
    let tables = head_paths_transcripts("cline-session-v1", "");

    // The parser id is refused without `requires`.
    let gated = [("parser", descriptor_requiring("", &tables))];
    assert_install_codes(
        &mut local,
        &servers.plugins,
        &gated,
        "runtime_feature_unsupported",
    )
    .await;
    // The fixed layout of the parser takes no key paths.
    let head_paths = [(
        "head-paths",
        descriptor_requiring(
            &format!("{CLINE_SESSION_FEATURE}, {HEAD_PATHS_FEATURE}"),
            &head_paths_transcripts("cline-session-v1", "id_path = [\"session_id\"]\n"),
        ),
    )];
    assert_install_codes(
        &mut local,
        &servers.plugins,
        &head_paths,
        "package_descriptor_invalid",
    )
    .await;
    let listed: PackageListResult = call(&mut local, method::PACKAGE_LIST, Value::Null).await;
    assert!(
        listed.packages.is_empty(),
        "a refused descriptor records nothing"
    );

    let document = descriptor_requiring(CLINE_SESSION_FEATURE, &tables);
    let (_digest, result) =
        install_descriptor(&mut local, &servers.plugins, "accepted", &document, false).await;
    result.unwrap_or_else(|error| panic!("the parser installs with its feature: {error:?}"));

    drop(local);
    servers.stop().await;
}

const HEAD_PATHS_FEATURE: &str = "\"transcripts-head-paths-v1\"";

/// A `[transcripts]` table below the config home with the given extra keys.
fn head_paths_transcripts(parser: &str, extra: &str) -> String {
    format!(
        "\n[config_home]\nenv = \"ACME_HOME\"\ndefault = \".acme\"\n\
         [transcripts]\nparser = \"{parser}\"\ndir = \"sessions\"\n{extra}"
    )
}

#[tokio::test]
async fn transcript_head_paths_install_only_with_their_feature_and_valid() {
    let servers = spawn_servers("pkg-head-paths").await;
    let mut local = connect_unix(&servers.socket).await;
    let valid = "id_path = [\"payload\", \"id\"]\ncwd_path = [\"payload\", \"cwd\"]\n";

    // Either key is refused without `requires`.
    let gated = [
        (
            "id-path",
            head_paths_transcripts("jsonl-head-v1", "id_path = [\"payload\", \"id\"]\n"),
        ),
        (
            "cwd-path",
            head_paths_transcripts("jsonl-head-v1", "cwd_path = [\"payload\", \"cwd\"]\n"),
        ),
    ]
    .map(|(name, tables)| (name, descriptor_requiring("", &tables)));
    assert_install_codes(
        &mut local,
        &servers.plugins,
        &gated,
        "runtime_feature_unsupported",
    )
    .await;

    let refused = [
        ("empty-path", "id_path = []\n".to_owned()),
        (
            "too-deep",
            "id_path = [\"a\", \"b\", \"c\", \"d\"]\n".to_owned(),
        ),
        ("empty-key", "id_path = [\"payload\", \"\"]\n".to_owned()),
        ("dotted-key", "id_path = [\"payload.id\"]\n".to_owned()),
        ("indexed-key", "cwd_path = [\"items[0]\"]\n".to_owned()),
        ("wildcard-key", "cwd_path = [\"*\"]\n".to_owned()),
        ("long-key", format!("id_path = [\"{}\"]\n", "k".repeat(33))),
        ("text-path", "id_path = \"payload.id\"\n".to_owned()),
        ("number-key", "id_path = [1]\n".to_owned()),
    ]
    .map(|(name, extra)| {
        (
            name,
            descriptor_requiring(
                HEAD_PATHS_FEATURE,
                &head_paths_transcripts("jsonl-head-v1", &extra),
            ),
        )
    });
    assert_install_codes(
        &mut local,
        &servers.plugins,
        &refused,
        "package_descriptor_invalid",
    )
    .await;
    // The fixed layout of the other parser takes no key paths.
    let other_parser = [(
        "muse-parser",
        descriptor_requiring(
            &format!("{HEAD_PATHS_FEATURE}, \"transcripts-data-root-v1\""),
            &head_paths_transcripts("muse-session-v1", valid),
        ),
    )];
    assert_install_codes(
        &mut local,
        &servers.plugins,
        &other_parser,
        "package_descriptor_invalid",
    )
    .await;
    let listed: PackageListResult = call(&mut local, method::PACKAGE_LIST, Value::Null).await;
    assert!(
        listed.packages.is_empty(),
        "a refused descriptor records nothing"
    );

    let document = descriptor_requiring(
        HEAD_PATHS_FEATURE,
        &head_paths_transcripts("jsonl-head-v1", valid),
    );
    let (_digest, result) =
        install_descriptor(&mut local, &servers.plugins, "nested", &document, false).await;
    result.expect("a valid head path with its feature installs");

    drop(local);
    servers.stop().await;
}

/// Hook descriptors whose directory-name existence is invalid.
fn invalid_dir_name_existences() -> Vec<(&'static str, String)> {
    let with = |existence: &str| hook_descriptor(DATA_ROOT_FEATURE, existence, "");
    let without = |field: &str| {
        DIR_NAME_EXISTENCE
            .lines()
            .filter(|line| !line.starts_with(field))
            .collect::<Vec<_>>()
            .join("\n")
    };
    [
        (
            "assigned-strategy",
            descriptor_requiring(DATA_ROOT_FEATURE, "")
                .replace("check = \"none\"\n", &format!("{DIR_NAME_EXISTENCE}\n")),
        ),
        (
            "other-dir-name",
            with(&DIR_NAME_EXISTENCE.replace("dir_name = \"{reference}\"", "dir_name = \"x\"")),
        ),
        (
            "name-match",
            with(&format!("{DIR_NAME_EXISTENCE}\nname_match = \"exact\"")),
        ),
        (
            "store-env",
            with(&format!(
                "{DIR_NAME_EXISTENCE}\nstore_env = \"ACME_STORE\"\nstore_max_depth = 1"
            )),
        ),
        (
            "relocating-args",
            with(&format!(
                "{DIR_NAME_EXISTENCE}\nrelocating_args = [\"--store\"]"
            )),
        ),
        (
            "relocating-settings",
            with(&format!(
                "{DIR_NAME_EXISTENCE}\nrelocating_settings = [{{ base = \"root\", path = \"s.json\", key = \"k\" }}]"
            )),
        ),
        (
            "store-depth-only",
            with(&format!("{DIR_NAME_EXISTENCE}\nstore_max_depth = 1")),
        ),
        (
            "placeholder-file",
            with(&DIR_NAME_EXISTENCE.replace("session.jsonl", "{reference}.jsonl")),
        ),
        (
            "path-file",
            with(&DIR_NAME_EXISTENCE.replace("session.jsonl", "a/session.jsonl")),
        ),
        ("no-file", with(&without("file_name"))),
        ("no-depth", with(&without("max_depth"))),
        (
            "deep",
            with(&DIR_NAME_EXISTENCE.replace("max_depth = 3", "max_depth = 5")),
        ),
        (
            "no-root",
            with(&without("root_env").replace("root_home = \".local/share\"\n", "")),
        ),
        (
            "check-none",
            with(&DIR_NAME_EXISTENCE.replace("check = \"file\"", "check = \"none\"")),
        ),
    ]
    .into()
}

#[tokio::test]
async fn a_directory_name_existence_installs_only_for_a_hook_runtime_with_its_feature() {
    let servers = spawn_servers("pkg-dir-name").await;
    let mut local = connect_unix(&servers.socket).await;

    let gated = [(
        "without-requires",
        hook_descriptor("", DIR_NAME_EXISTENCE, ""),
    )];
    assert_install_codes(
        &mut local,
        &servers.plugins,
        &gated,
        "runtime_feature_unsupported",
    )
    .await;

    let with = |existence: &str| hook_descriptor(DATA_ROOT_FEATURE, existence, "");
    let refused = invalid_dir_name_existences();
    assert_install_codes(
        &mut local,
        &servers.plugins,
        &refused,
        "package_descriptor_invalid",
    )
    .await;
    let listed: PackageListResult = call(&mut local, method::PACKAGE_LIST, Value::Null).await;
    assert!(
        listed.packages.is_empty(),
        "a refused descriptor records nothing"
    );

    let (_digest, result) = install_descriptor(
        &mut local,
        &servers.plugins,
        "valid",
        &with(DIR_NAME_EXISTENCE),
        false,
    )
    .await;
    result.expect("a directory-name existence of a hook runtime installs");

    drop(local);
    servers.stop().await;
}
