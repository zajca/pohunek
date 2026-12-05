//! The setup flow takes one response deadline, `SETUP_RESPONSE_TIMEOUT`.
//!
//! A setup call that connects with the client's default 5 s budget misses its
//! response on a loaded runner (#2595). The real-systemd scenarios only run in
//! CI, so this guard reads the setup sources and fails on a daemon call that
//! keeps the default.

const SETUP_SOURCES: [(&str, &str); 5] = [
    (
        "commands/service.rs",
        include_str!("../src/commands/service.rs"),
    ),
    (
        "commands/upgrade_assistant.rs",
        include_str!("../src/commands/upgrade_assistant.rs"),
    ),
    (
        "commands/setup_host.rs",
        include_str!("../src/commands/setup_host.rs"),
    ),
    (
        "commands/setup_assistant.rs",
        include_str!("../src/commands/setup_assistant.rs"),
    ),
    (
        "commands/assistant/mod.rs",
        include_str!("../src/commands/assistant/mod.rs"),
    ),
];

/// Connectors that carry the client's default response deadline.
const DEFAULT_DEADLINE_CONNECTORS: [&str; 3] =
    ["Client::connect(", "health::fetch(", "connect_read("];

#[test]
fn no_setup_call_connects_with_the_default_response_deadline() {
    let offenders: Vec<String> = SETUP_SOURCES
        .iter()
        .flat_map(|(file, source)| {
            source.lines().enumerate().filter_map(move |(index, line)| {
                let code = line.split("//").next().unwrap_or_default();
                DEFAULT_DEADLINE_CONNECTORS
                    .iter()
                    .any(|connector| code.contains(connector))
                    .then(|| format!("{file}:{}: {}", index + 1, line.trim()))
            })
        })
        .collect();
    assert!(
        offenders.is_empty(),
        "setup calls must connect with SETUP_RESPONSE_TIMEOUT:\n{}",
        offenders.join("\n")
    );
}

#[test]
fn the_hook_install_of_a_setup_takes_the_setup_deadline() {
    let integration = include_str!("../src/commands/integration.rs");
    let start = integration
        .find("pub(crate) async fn install_hooks(")
        .expect("install_hooks is defined");
    let body = &integration[start..];
    let end = body.find("\n}\n").expect("install_hooks ends");
    assert!(
        body[..end].contains("SETUP_RESPONSE_TIMEOUT"),
        "install_hooks must pass SETUP_RESPONSE_TIMEOUT"
    );
}
