//! Command-line parsing of the Hermes integration policy flags.
//!
//! A submodule of the crate test module, so the parsing helpers of the tests
//! stay reachable through `super`.

// Rust guideline compliant 2026-12-14

use super::*;

#[test]
fn integration_parses_explicit_hermes_install_policy() {
    let cli = Cli::try_parse_from([
        "pohunek",
        "integration",
        "install",
        "--agent",
        "hermes",
        "--hermes-profile",
        "default",
        "--access-mode",
        "read_only",
        "--allow-host",
        "local",
        "--tool-timeout-ms",
        "8000",
        "--max-output-bytes",
        "262144",
        "--max-screen-bytes",
        "65536",
        "--max-concurrency",
        "1",
        "--json",
    ])
    .expect("parse explicit Hermes install");

    match cli.command {
        Commands::Integration {
            action:
                IntegrationAction::Install {
                    agent: Some(commands::integration::HookAgentArg::Hermes),
                    hermes,
                    json,
                    ..
                },
        } => {
            assert_eq!(hermes.hermes_profile.as_deref(), Some("default"));
            assert_eq!(hermes.allow_host, ["local"]);
            assert_eq!(hermes.tool_timeout_ms, Some(8_000));
            assert_eq!(hermes.max_output_bytes, Some(262_144));
            assert_eq!(hermes.max_screen_bytes, Some(65_536));
            assert_eq!(hermes.max_concurrency, Some(1));
            assert!(json);
        }
        other => panic!("unexpected command: {other:?}"),
    }
}

#[test]
fn integration_parses_explicit_hermes_update_policy_bounds() {
    let cli = Cli::try_parse_from([
        "pohunek",
        "integration",
        "update",
        "--agent",
        "hermes",
        "--hermes-profile",
        "default",
        "--tool-timeout-ms",
        "8000",
        "--max-output-bytes",
        "262144",
        "--max-screen-bytes",
        "65536",
        "--max-concurrency",
        "1",
    ])
    .expect("parse explicit Hermes update bounds");

    match cli.command {
        Commands::Integration {
            action:
                IntegrationAction::Update {
                    agent: commands::integration::HookAgentArg::Hermes,
                    hermes,
                    json: false,
                    ..
                },
        } => {
            assert_eq!(hermes.tool_timeout_ms, Some(8_000));
            assert_eq!(hermes.max_output_bytes, Some(262_144));
            assert_eq!(hermes.max_screen_bytes, Some(65_536));
            assert_eq!(hermes.max_concurrency, Some(1));
        }
        other => panic!("unexpected command: {other:?}"),
    }
}

#[test]
fn integration_rejects_hermes_policy_bounds_for_other_actions() {
    for action in ["status", "doctor", "uninstall"] {
        for (flag, value) in [
            ("--tool-timeout-ms", "8000"),
            ("--max-output-bytes", "262144"),
            ("--max-screen-bytes", "65536"),
            ("--max-concurrency", "1"),
        ] {
            let error = Cli::try_parse_from([
                "pohunek",
                "integration",
                action,
                "--agent",
                "hermes",
                "--hermes-profile",
                "default",
                flag,
                value,
            ])
            .expect_err("policy bound must be rejected for this action");
            assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument);
        }
    }
}
