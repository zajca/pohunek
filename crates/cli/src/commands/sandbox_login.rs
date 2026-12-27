//! `pohunek sandbox login`: register, list and remove the credentials a
//! sandboxed session may use to reach a model provider.
//!
//! A credential is never accepted on the command line: it is read from stdin
//! with `--key-stdin` or typed at a terminal without echo. Only the digest of a
//! proposal is shown and passed back with `--expect` to confirm a login.

// Rust guideline compliant 2026-12-25

use std::fmt::Write as _;
use std::io::{self, Read as _, Write as _};
use std::process::ExitCode;

use clap::Subcommand;
use protocol::{
    method, ErrorClass, ProtocolError, SandboxLoginAddParams, SandboxLoginAddResult,
    SandboxLoginAuth, SandboxLoginListResult, SandboxLoginProposal, SandboxLoginProtocol,
    SandboxLoginRemoveParams, SandboxLoginRemoveResult, SandboxLoginSource, SandboxLoginSummary,
    SandboxSecret, SANDBOX_LOGIN_NEEDS_CONFIRMATION_CODE, SANDBOX_LOGIN_REFUSED_CODE,
};

use super::sandbox::{confirm_loss, may_ask};
use crate::client::Client;
use crate::commands::plugin::sanitize;
use crate::commands::render_json;
use crate::error::CliError;
use crate::paths::Paths;

/// `pohunek sandbox login` subcommands.
#[derive(Debug, Subcommand)]
pub(crate) enum Action {
    /// Add or replace a login the sandbox may use.
    Add(Box<AddArgs>),
    /// List the logins the sandbox may use.
    List {
        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,
    },
    /// Remove a login by name.
    #[command(name = "rm")]
    Remove(RemoveArgs),
}

impl Action {
    /// Whether the command asked for machine-readable output.
    pub(crate) fn wants_json(&self) -> bool {
        match self {
            Self::Add(args) => args.json,
            Self::List { json } => *json,
            Self::Remove(args) => args.json,
        }
    }
}

/// Arguments of `sandbox login rm` and of its alias `sandbox logout`.
#[derive(Debug, clap::Args)]
pub(crate) struct RemoveArgs {
    /// Name of the login to remove.
    pub(super) name: String,
    /// Emit machine-readable JSON instead of human text.
    #[arg(long)]
    pub(super) json: bool,
}

impl RemoveArgs {
    /// The action both spellings of the removal run.
    pub(crate) fn into_action(self) -> Action {
        Action::Remove(self)
    }
}

/// Arguments of `sandbox login add`.
#[derive(Debug, clap::Args)]
#[command(group = clap::ArgGroup::new("source").required(true).args(["api_key", "gateway", "claude_subscription", "openai_plan", "from_package"]))]
#[expect(clippy::struct_excessive_bools, reason = "one field per command flag")]
pub(crate) struct AddArgs {
    /// Name of the login.
    pub(super) name: String,
    /// Store an API key for an HTTPS origin.
    #[arg(long, requires = "origin")]
    api_key: bool,
    /// HTTPS origin the login reaches, with `--api-key`.
    #[arg(long, value_name = "URL")]
    origin: Option<String>,
    /// Store a login for a gateway URL.
    #[arg(long, value_name = "URL")]
    gateway: Option<String>,
    /// Reuse the owner's Claude subscription.
    #[arg(long)]
    claude_subscription: bool,
    /// Use the `ChatGPT` plan of the owner's account.
    #[arg(long)]
    openai_plan: bool,
    /// Propose a login from an installed runtime package's `[[sandbox.proposal]]`.
    #[arg(long, value_name = "RUNTIME", conflicts_with_all = ["origin", "protocol", "no_key", "accept_claude_terms_risk"])]
    from_package: Option<String>,
    /// Accept the Claude subscription terms without the typed prompt.
    // The other sources are named as conflicts instead of a requirement: a
    // requirement on a member of the exclusive source group is not reported
    // by the parser.
    #[arg(long, conflicts_with_all = ["api_key", "gateway", "openai_plan"])]
    accept_claude_terms_risk: bool,
    /// Protocol the provider speaks.
    #[arg(long, value_enum, conflicts_with_all = ["claude_subscription", "openai_plan"], required_unless_present_any = ["claude_subscription", "openai_plan", "from_package"])]
    protocol: Option<CliProtocol>,
    /// Model the login may use; repeat for more.
    #[arg(long = "model", value_name = "MODEL", required_unless_present_any = ["claude_subscription", "openai_plan", "from_package"])]
    models: Vec<String>,
    /// Extra route the login may reach, as `METHOD /path`; repeat for more.
    #[arg(long = "path", value_name = "ROUTE")]
    extra_paths: Vec<String>,
    /// How the credential is sent to the provider.
    #[arg(long, value_enum, requires_if("none", "no_key"))]
    auth: Option<CliAuth>,
    /// Store a gateway login that sends no credential.
    // The other sources are named as conflicts instead of a requirement: a
    // requirement on a member of the exclusive source group is not reported
    // by the parser.
    #[arg(long, conflicts_with_all = ["api_key", "claude_subscription", "openai_plan"])]
    no_key: bool,
    /// Replace an existing login with the same name.
    #[arg(long)]
    replace: bool,
    /// Read the key from stdin instead of prompting.
    #[arg(long)]
    key_stdin: bool,
    /// Confirm the login whose proposal has this digest.
    #[arg(long, value_name = "DIGEST")]
    expect: Option<String>,
    /// Emit machine-readable JSON instead of human text.
    #[arg(long)]
    pub(super) json: bool,
}

/// The protocols a login may speak.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum CliProtocol {
    /// The `OpenAI` responses API.
    #[value(name = "openai-responses")]
    OpenaiResponses,
    /// The `OpenAI` chat completions API.
    #[value(name = "openai-chat")]
    OpenaiChat,
    /// The Anthropic messages API.
    Anthropic,
    /// The Google Gemini `generateContent` API.
    #[value(name = "gemini")]
    Gemini,
}

impl From<CliProtocol> for SandboxLoginProtocol {
    fn from(value: CliProtocol) -> Self {
        match value {
            CliProtocol::OpenaiResponses => Self::OpenaiResponses,
            CliProtocol::OpenaiChat => Self::OpenaiChat,
            CliProtocol::Anthropic => Self::Anthropic,
            CliProtocol::Gemini => SandboxLoginProtocol::Gemini,
        }
    }
}

/// How a credential is sent to the provider.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum CliAuth {
    /// The `Authorization: Bearer` header.
    Bearer,
    /// The `X-Api-Key` header.
    #[value(name = "x-api-key")]
    XApiKey,
    /// No credential header at all.
    None,
}

impl From<CliAuth> for SandboxLoginAuth {
    fn from(value: CliAuth) -> Self {
        match value {
            CliAuth::Bearer => Self::Bearer,
            CliAuth::XApiKey => Self::XApiKey,
            CliAuth::None => Self::None,
        }
    }
}

/// Runs one `sandbox login` action.
pub(crate) async fn run(host: &str, paths: &Paths, action: Action) -> Result<ExitCode, CliError> {
    match action {
        Action::List { json } => {
            let mut client = Client::connect(host, paths).await?;
            let result = client.call::<method::SandboxLoginList>(()).await?;
            if json {
                print!("{}", render_json(&result)?);
            } else {
                report_list(&result);
            }
            Ok(ExitCode::SUCCESS)
        }
        Action::Remove(args) => {
            let mut client = Client::connect(host, paths).await?;
            let result = client
                .call::<method::SandboxLoginRemove>(SandboxLoginRemoveParams {
                    name: args.name.clone(),
                })
                .await?;
            if args.json {
                print!("{}", render_json(&result)?);
            } else {
                report_remove(&args.name, &result);
            }
            Ok(ExitCode::SUCCESS)
        }
        Action::Add(args) => run_add(host, paths, *args).await,
    }
}

/// Adds one login: the daemon proposes it, the owner confirms it, the
/// credential is read and the login is stored.
#[expect(
    clippy::too_many_lines,
    reason = "one add flow: proposal, confirmation, secret, save"
)]
async fn run_add(host: &str, paths: &Paths, args: AddArgs) -> Result<ExitCode, CliError> {
    if !crate::target::is_local_host(host) {
        return Err(CliError::LocalOnlyCommand {
            command: "sandbox login add",
            host: host.to_owned(),
        });
    }
    let source = source_of(&args)?;
    let mut params = SandboxLoginAddParams {
        name: args.name.clone(),
        source,
        // The Claude subscription and the `ChatGPT` plan have a protocol of
        // their own; the daemon picks it.
        protocol: match source {
            SandboxLoginSource::OpenaiPlan | SandboxLoginSource::ClaudeSubscription => None,
            _ => args.protocol.map(SandboxLoginProtocol::from),
        },
        origin: match source {
            SandboxLoginSource::ApiKey => args.origin.clone(),
            SandboxLoginSource::Gateway => args.gateway.clone(),
            _ => None,
        },
        extra_paths: args.extra_paths.clone(),
        auth: args.auth.map(SandboxLoginAuth::from),
        models: args.models.clone(),
        no_key: args.no_key,
        replace: args.replace,
        secret: None,
        expect: None,
        accept_claude_terms_risk: false,
        from_package: args.from_package.clone(),
    };

    let is_claude = params.source == SandboxLoginSource::ClaudeSubscription;
    let mut accepted_terms = args.accept_claude_terms_risk;
    let mut digest = args.expect.clone();
    // A credential is asked for only at a terminal of the owner, and never in
    // a `--json` run.
    let interactive = may_ask(args.json);

    // The first call proposes the login: it carries neither the credential nor
    // the confirmation digest, unless the owner named one.
    if digest.is_none() {
        let proposal = match client_call(host, paths, params.clone()).await {
            Ok(SandboxLoginAddResult::Proposed(proposal)) => Some(proposal),
            Ok(SandboxLoginAddResult::Saved(summary)) => {
                return Ok(report_saved(&summary, args.json, args.replace));
            }
            Err(error) => {
                // A login that sends no credential is refused before it is
                // proposed; the refusal names the digest to confirm.
                let Some(named) = digest_from_confirmation(&error) else {
                    return Err(error);
                };
                if !interactive {
                    return Err(error);
                }
                if let CliError::Protocol(refused) = &error {
                    eprintln!("{}", sanitize(&refused.msg));
                }
                eprintln!("Digest: {}", sanitize(&named));
                if !confirm_loss("Save this login? [y/N] ") {
                    return Err(declined());
                }
                digest = Some(named);
                None
            }
        };
        if let Some(proposal) = proposal {
            if !interactive {
                if args.json {
                    print!(
                        "{}",
                        render_json(&SandboxLoginAddResult::Proposed(proposal))?
                    );
                    return Ok(ExitCode::SUCCESS);
                }
                return Err(needs_confirmation_error(&proposal));
            }
            show_proposal(&proposal);
            if is_claude && !accepted_terms {
                if !accept_terms_prompt() {
                    return Err(declined());
                }
                accepted_terms = true;
            } else if !confirm_loss("Save this login? [y/N] ") {
                return Err(declined());
            }
            digest = Some(proposal.digest);
        }
    } else if is_claude && !accepted_terms {
        // The terms are shown even when the owner already named the digest.
        let first = client_call(host, paths, params.clone()).await?;
        let SandboxLoginAddResult::Proposed(proposal) = first else {
            return Err(unknown_result());
        };
        show_proposal(&proposal);
        if !interactive {
            return Err(refusal(
                "the Claude subscription terms need a terminal to accept",
                "run the command at a terminal, or pass --accept-claude-terms-risk",
            ));
        }
        if !accept_terms_prompt() {
            return Err(declined());
        }
        accepted_terms = true;
    }

    let Some(digest) = digest else {
        return Err(usage("pass --expect <digest>"));
    };
    params.expect = Some(digest);
    params.accept_claude_terms_risk = accepted_terms;
    params.secret = match (params.source, params.no_key) {
        (SandboxLoginSource::ApiKey, _) | (SandboxLoginSource::Gateway, false) => {
            let key = read_secret(args.key_stdin, interactive, params.source)?;
            Some(SandboxSecret::new(key).map_err(|error| {
                refusal(
                    "the secret is refused",
                    &format!("{error}; use 6 to 8192 visible ASCII characters"),
                )
            })?)
        }
        _ => None,
    };

    let saved = client_call(host, paths, params).await?;
    match saved {
        SandboxLoginAddResult::Saved(summary) => {
            Ok(report_saved(&summary, args.json, args.replace))
        }
        SandboxLoginAddResult::Proposed(proposal) => {
            if args.json {
                print!(
                    "{}",
                    render_json(&SandboxLoginAddResult::Proposed(proposal))?
                );
                Ok(ExitCode::SUCCESS)
            } else {
                Err(needs_confirmation_error(&proposal))
            }
        }
    }
}

/// Adds one login with the daemon.
async fn client_call(
    host: &str,
    paths: &Paths,
    params: SandboxLoginAddParams,
) -> Result<SandboxLoginAddResult, CliError> {
    let mut client = Client::connect(host, paths).await?;
    let result = client.call::<method::SandboxLoginAdd>(params).await?;
    Ok(result)
}

/// The source the flags of `add` name.
fn source_of(args: &AddArgs) -> Result<SandboxLoginSource, CliError> {
    if args.api_key {
        Ok(SandboxLoginSource::ApiKey)
    } else if args.gateway.is_some() {
        Ok(SandboxLoginSource::Gateway)
    } else if args.claude_subscription {
        Ok(SandboxLoginSource::ClaudeSubscription)
    } else if args.openai_plan {
        Ok(SandboxLoginSource::OpenaiPlan)
    } else if args.from_package.is_some() {
        Ok(SandboxLoginSource::ApiKey)
    } else {
        Err(usage(
            "pass one of --api-key, --gateway, --claude-subscription, --openai-plan or --from-package",
        ))
    }
}

/// Shows the proposal the daemon made, without a credential in it.
fn show_proposal(proposal: &SandboxLoginProposal) {
    eprintln!("Origin: {}", sanitize(&proposal.origin));
    if !proposal.addresses.is_empty() {
        let addresses = proposal
            .addresses
            .iter()
            .map(|address| sanitize(address))
            .collect::<Vec<_>>()
            .join(", ");
        eprintln!("Addresses: {addresses}");
    }
    if !proposal.paths.is_empty() {
        let paths = proposal
            .paths
            .iter()
            .map(|path| sanitize(path))
            .collect::<Vec<_>>()
            .join(", ");
        eprintln!("Paths: {paths}");
    }
    eprintln!("Digest: {}", sanitize(&proposal.digest));
    if let Some(version) = &proposal.terms_version {
        eprintln!("Terms version: {}", sanitize(version));
    }
    if let Some(text) = &proposal.terms_text {
        eprintln!("{}", sanitize(text));
    }
}

/// Asks for the exact acceptance of the Claude subscription terms.
///
/// The typed answer is the only acceptance: no flag and no `--yes` stand in
/// for it.
fn accept_terms_prompt() -> bool {
    eprint!("Type `I accept` to accept the Claude subscription terms: ");
    let _ = io::stderr().flush();
    let mut line = String::new();
    if io::stdin().read_line(&mut line).is_err() {
        return false;
    }
    line.trim_end_matches(['\r', '\n']) == "I accept"
}

/// Reads the credential: from stdin with `--key-stdin`, else from a terminal
/// that does not echo it.
fn read_secret(
    key_stdin: bool,
    interactive: bool,
    source: SandboxLoginSource,
) -> Result<String, CliError> {
    if key_stdin {
        let mut key = String::new();
        io::stdin().read_to_string(&mut key).map_err(|error| {
            refusal("the key could not be read from stdin", &format!("{error}"))
        })?;
        let trimmed = key.trim_end_matches(['\r', '\n']).to_owned();
        if trimmed.is_empty() {
            return Err(refusal(
                "stdin held no key",
                "pass the key on stdin after --key-stdin",
            ));
        }
        return Ok(trimmed);
    }
    if !interactive {
        return Err(refusal(
            "no key was provided",
            "pass --key-stdin or run the command at a terminal",
        ));
    }
    prompt_secret(source)
}

/// Reads the credential at a terminal, without echoing it.
fn prompt_secret(source: SandboxLoginSource) -> Result<String, CliError> {
    let label = match source {
        SandboxLoginSource::ClaudeSubscription => "Claude credential",
        _ => "Key",
    };
    eprint!("{label} (input hidden): ");
    let _ = io::stderr().flush();
    let original = nix::sys::termios::tcgetattr(io::stdin())
        .map_err(|error| refusal("the terminal could not be read", &format!("{error}")))?;
    let mut hidden = original.clone();
    hidden
        .local_flags
        .remove(nix::sys::termios::LocalFlags::ECHO);
    nix::sys::termios::tcsetattr(io::stdin(), nix::sys::termios::SetArg::TCSAFLUSH, &hidden)
        .map_err(|error| refusal("the terminal could not be hidden", &format!("{error}")))?;
    let mut line = String::new();
    let read = io::stdin().read_line(&mut line);
    let _ =
        nix::sys::termios::tcsetattr(io::stdin(), nix::sys::termios::SetArg::TCSAFLUSH, &original);
    eprintln!();
    read.map_err(|error| refusal("the key could not be read", &format!("{error}")))?;
    let trimmed = line.trim_end_matches(['\r', '\n']).to_owned();
    if trimmed.is_empty() {
        return Err(refusal("no key was typed", "type the key at the prompt"));
    }
    Ok(trimmed)
}

/// Reports the login the daemon stored.
fn report_saved(summary: &SandboxLoginSummary, json: bool, replaced: bool) -> ExitCode {
    if json {
        print!(
            "{}",
            render_json(&SandboxLoginAddResult::Saved(summary.clone())).expect("json")
        );
    } else {
        let verb = if replaced { "Replaced" } else { "Added" };
        println!(
            "{verb} sandbox login {} ({}, {}) for {}.",
            sanitize(&summary.name),
            source_label(summary.source),
            protocol_label(summary.protocol),
            sanitize(&summary.origin)
        );
        if !summary.models.is_empty() {
            let models = summary
                .models
                .iter()
                .map(|model| sanitize(model))
                .collect::<Vec<_>>()
                .join(", ");
            println!("Models: {models}");
        }
    }
    ExitCode::SUCCESS
}

/// Reports the logins the daemon holds.
fn report_list(result: &SandboxLoginListResult) {
    if result.logins.is_empty() {
        println!("No sandbox logins.");
        return;
    }
    for login in &result.logins {
        let mut line = String::new();
        let _ = write!(
            line,
            "{}  {}  {}  {}",
            sanitize(&login.name),
            source_label(login.source),
            protocol_label(login.protocol),
            sanitize(&login.origin)
        );
        if !login.models.is_empty() {
            let models = login
                .models
                .iter()
                .map(|model| sanitize(model))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = write!(line, "  models: {models}");
        }
        let _ = write!(line, "  created: {}", sanitize(&login.created_at));
        if let Some(last_used) = &login.last_used_at {
            let _ = write!(line, "  last used: {}", sanitize(last_used));
        }
        println!("{line}");
    }
}

/// Reports whether the login was removed.
fn report_remove(name: &str, result: &SandboxLoginRemoveResult) {
    let name = sanitize(name);
    if result.removed {
        println!("Removed sandbox login {name}.");
    } else {
        println!("No sandbox login named {name}.");
    }
}

/// The name a source is shown under.
fn source_label(source: SandboxLoginSource) -> &'static str {
    match source {
        SandboxLoginSource::ApiKey => "api-key",
        SandboxLoginSource::Gateway => "gateway",
        SandboxLoginSource::ClaudeSubscription => "claude-subscription",
        SandboxLoginSource::OpenaiPlan => "openai-plan",
        SandboxLoginSource::Unknown => "unknown",
    }
}

/// The name a protocol is shown under.
fn protocol_label(protocol: SandboxLoginProtocol) -> &'static str {
    match protocol {
        SandboxLoginProtocol::OpenaiResponses => "openai-responses",
        SandboxLoginProtocol::OpenaiChat => "openai-chat",
        SandboxLoginProtocol::Anthropic => "anthropic",
        SandboxLoginProtocol::Gemini => "gemini",
        SandboxLoginProtocol::Unknown => "unknown",
    }
}

/// The arguments of the command are not a login yet.
fn usage(remedy: &str) -> CliError {
    CliError::Protocol(ProtocolError::new(
        ErrorClass::Configuration,
        "cli_usage",
        "the sandbox login arguments are incomplete",
        Some(remedy.to_owned()),
    ))
}

/// The daemon refuses what the command asked for.
fn refusal(message: &str, remedy: &str) -> CliError {
    CliError::Protocol(ProtocolError::new(
        ErrorClass::Configuration,
        SANDBOX_LOGIN_REFUSED_CODE,
        message,
        Some(remedy.to_owned()),
    ))
}

/// The login was not confirmed, and the digest to confirm it is named.
fn needs_confirmation_error(proposal: &SandboxLoginProposal) -> CliError {
    CliError::Protocol(ProtocolError::new(
        ErrorClass::Configuration,
        SANDBOX_LOGIN_NEEDS_CONFIRMATION_CODE,
        format!(
            "the login for {} has not been confirmed",
            sanitize(&proposal.origin)
        ),
        Some(format!("pass --expect {}", sanitize(&proposal.digest))),
    ))
}

/// The digest the daemon asks for, when it refuses a login that is not
/// confirmed yet.
fn digest_from_confirmation(error: &CliError) -> Option<String> {
    let CliError::Protocol(error) = error else {
        return None;
    };
    if error.code != SANDBOX_LOGIN_NEEDS_CONFIRMATION_CODE {
        return None;
    }
    error
        .recover
        .as_deref()?
        .strip_prefix("pass --expect ")
        .map(str::to_owned)
}

/// The owner declined the login.
fn declined() -> CliError {
    CliError::StartDeclined("No sandbox login was saved.".to_owned())
}

/// The daemon answered with something this client does not know.
fn unknown_result() -> CliError {
    CliError::Protocol(ProtocolError::new(
        ErrorClass::Daemon,
        "sandbox_login_unknown",
        "this client does not know the daemon's answer",
        None,
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use protocol::Request;
    use serde_json::{json, Value};

    use super::*;
    use crate::test_daemon::ScriptedDaemon;

    /// The command line of `sandbox login add` with the given extra arguments.
    fn add_argv<S: AsRef<str>>(extra: &[S]) -> Vec<String> {
        let mut argv: Vec<String> = vec![
            "pohunek",
            "sandbox",
            "login",
            "add",
            "work",
            "--api-key",
            "--origin",
            "https://api.example.com",
            "--protocol",
            "openai-responses",
            "--model",
            "gpt-5",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        argv.extend(extra.iter().map(|value| value.as_ref().to_owned()));
        argv
    }

    /// Parses a command line of the login commands.
    fn parse(argv: &[String]) -> Result<crate::Cli, clap::Error> {
        crate::Cli::try_parse_from(argv.iter().map(String::as_str))
    }

    #[test]
    fn protocol_and_auth_map_to_wire_values() {
        assert_eq!(
            SandboxLoginProtocol::from(CliProtocol::OpenaiResponses),
            SandboxLoginProtocol::OpenaiResponses
        );
        assert_eq!(
            SandboxLoginProtocol::from(CliProtocol::Anthropic),
            SandboxLoginProtocol::Anthropic
        );
        assert_eq!(
            SandboxLoginProtocol::from(CliProtocol::Gemini),
            SandboxLoginProtocol::Gemini
        );
        assert_eq!(
            SandboxLoginAuth::from(CliAuth::XApiKey),
            SandboxLoginAuth::XApiKey
        );
        assert_eq!(
            SandboxLoginAuth::from(CliAuth::None),
            SandboxLoginAuth::None
        );
    }

    #[test]
    fn add_requires_one_source() {
        let parsed = crate::Cli::try_parse_from([
            "pohunek",
            "sandbox",
            "login",
            "add",
            "work",
            "--protocol",
            "openai-responses",
            "--model",
            "gpt-5",
        ]);
        let _ = parsed.expect_err("one source flag is required");
    }

    #[test]
    fn add_refuses_two_sources() {
        let argv = add_argv(&["--gateway", "https://gw.example.com"]);
        let _ = parse(&argv).expect_err("the sources are exclusive");
    }

    #[test]
    fn api_key_needs_an_origin() {
        let parsed = crate::Cli::try_parse_from([
            "pohunek",
            "sandbox",
            "login",
            "add",
            "work",
            "--api-key",
            "--protocol",
            "openai-responses",
            "--model",
            "gpt-5",
        ]);
        let _ = parsed.expect_err("the origin is required");
    }

    #[test]
    fn no_key_needs_a_gateway() {
        let argv = add_argv(&["--no-key"]);
        let _ = parse(&argv).expect_err("a login without a key is a gateway login");
        let argv = add_argv(&["--no-key", "--gateway", "https://gw.example.com"]);
        let _ = parse(&argv).expect_err("the sources are exclusive");
    }

    #[test]
    fn claude_terms_flag_needs_the_claude_source() {
        let argv = add_argv(&["--accept-claude-terms-risk"]);
        let _ = parse(&argv).expect_err("the terms belong to the Claude source");
    }

    #[test]
    fn claude_source_takes_no_protocol() {
        let argv = [
            "pohunek",
            "sandbox",
            "login",
            "add",
            "work",
            "--claude-subscription",
            "--protocol",
            "anthropic",
        ]
        .map(str::to_owned);
        let _ = parse(&argv).expect_err("the Claude source has a protocol of its own");
    }

    #[test]
    fn auth_none_needs_no_key() {
        let parsed = crate::Cli::try_parse_from([
            "pohunek",
            "sandbox",
            "login",
            "add",
            "work",
            "--gateway",
            "https://gw.example.com",
            "--protocol",
            "openai-responses",
            "--model",
            "gpt-5",
            "--auth",
            "none",
        ]);
        let _ = parsed.expect_err("the `none` auth mode sends no credential");
    }

    #[test]
    fn gemini_protocol_parses_for_api_key_and_gateway() {
        for command_line in [
            vec![
                "pohunek",
                "sandbox",
                "login",
                "add",
                "work",
                "--api-key",
                "--origin",
                "https://generativelanguage.googleapis.com",
                "--protocol",
                "gemini",
                "--model",
                "gemini-2.5-pro",
            ],
            vec![
                "pohunek",
                "sandbox",
                "login",
                "add",
                "work",
                "--gateway",
                "https://gw.example.com",
                "--protocol",
                "gemini",
                "--model",
                "gemini-2.5-pro",
            ],
        ] {
            let parsed = crate::Cli::try_parse_from(command_line).expect("gemini parses");
            let args = match parsed.command {
                crate::Commands::Sandbox {
                    action:
                        crate::commands::sandbox::Action::Login {
                            action: super::Action::Add(args),
                        },
                } => *args,
                other => panic!("unexpected command: {other:?}"),
            };
            assert!(
                matches!(args.protocol, Some(CliProtocol::Gemini)),
                "the gemini protocol was parsed"
            );
        }
    }

    #[test]
    fn gemini_protocol_is_refused_for_the_claude_subscription() {
        let argv = [
            "pohunek",
            "sandbox",
            "login",
            "add",
            "work",
            "--claude-subscription",
            "--protocol",
            "gemini",
        ];
        let _ = crate::Cli::try_parse_from(argv).expect_err("the Claude source takes no protocol");
    }

    #[test]
    fn gateway_source_parses() {
        let command_line = [
            "pohunek",
            "sandbox",
            "login",
            "add",
            "work",
            "--gateway",
            "https://gw.example.com",
            "--protocol",
            "openai-chat",
            "--model",
            "gpt-5",
            "--path",
            "POST /extra",
            "--no-key",
            "--replace",
        ]
        .map(str::to_owned);
        let parsed = parse(&command_line).expect("parses");
        let args = match parsed.command {
            crate::Commands::Sandbox {
                action:
                    crate::commands::sandbox::Action::Login {
                        action: super::Action::Add(args),
                    },
            } => *args,
            other => panic!("unexpected command: {other:?}"),
        };
        assert_eq!(
            source_of(&args).expect("source"),
            SandboxLoginSource::Gateway
        );
        assert_eq!(args.extra_paths, vec!["POST /extra".to_owned()]);
        assert!(args.no_key);
        assert!(args.replace);
    }

    #[test]
    fn logout_alias_maps_to_remove() {
        let parsed = crate::Cli::try_parse_from(["pohunek", "sandbox", "logout", "work", "--json"])
            .expect("parses");
        match parsed.command {
            crate::Commands::Sandbox {
                action: crate::commands::sandbox::Action::Logout(args),
            } => {
                assert_eq!(args.name, "work");
                assert!(args.json);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn l9_key_argument_is_a_usage_error_and_never_echoed() {
        const SECRET: &str = "sk-l9-never-echo-this-value";
        let variants: Vec<Vec<String>> = vec![
            vec!["--key".to_owned(), SECRET.to_owned()],
            vec![format!("--key={SECRET}")],
            vec!["--secret".to_owned(), SECRET.to_owned()],
            vec![SECRET.to_owned()],
        ];
        for extra in variants {
            let argv = add_argv(&extra);
            let error = parse(&argv).expect_err("a key argument is refused");
            let text = error.to_string();
            assert!(!text.contains(SECRET), "the secret was echoed: {text}");
            assert!(
                text.contains("unexpected") || text.contains("--key"),
                "usage text: {text}"
            );
        }
    }

    #[test]
    fn openai_plan_parses_to_openai_plan_source() {
        let parsed = crate::Cli::try_parse_from([
            "pohunek",
            "sandbox",
            "login",
            "add",
            "work",
            "--openai-plan",
            "--json",
        ])
        .expect("parses");
        let args = match parsed.command {
            crate::Commands::Sandbox {
                action:
                    crate::commands::sandbox::Action::Login {
                        action: super::Action::Add(args),
                    },
            } => *args,
            other => panic!("unexpected command: {other:?}"),
        };
        assert_eq!(
            source_of(&args).expect("source"),
            SandboxLoginSource::OpenaiPlan
        );
        assert!(args.json);
    }

    #[test]
    fn remove_and_list_parse() {
        let parsed =
            crate::Cli::try_parse_from(["pohunek", "sandbox", "login", "rm", "work", "--json"])
                .expect("rm parses");
        match parsed.command {
            crate::Commands::Sandbox {
                action:
                    crate::commands::sandbox::Action::Login {
                        action: Action::Remove(args),
                    },
            } => {
                assert_eq!(args.name, "work");
                assert!(args.json);
            }
            other => panic!("unexpected command: {other:?}"),
        }
        let parsed = crate::Cli::try_parse_from(["pohunek", "sandbox", "login", "list", "--json"])
            .expect("list parses");
        match parsed.command {
            crate::Commands::Sandbox {
                action:
                    crate::commands::sandbox::Action::Login {
                        action: Action::List { json },
                    },
            } => assert!(json),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    /// The methods a run asked, with their parameters.
    type Seen = Arc<Mutex<Vec<(String, Value)>>>;

    /// A daemon that answers the login methods and records what it was asked.
    fn daemon(
        answer: impl Fn(&Request) -> Result<Value, ProtocolError> + Send + Sync + 'static,
    ) -> (ScriptedDaemon, Seen) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        let daemon = ScriptedDaemon::start_refusing(move |request| {
            record
                .lock()
                .expect("record")
                .push((request.method().to_owned(), request.params().clone()));
            answer(request)
        });
        (daemon, seen)
    }

    /// The methods a run asked, without the handshake.
    fn methods(seen: &Mutex<Vec<(String, Value)>>) -> Vec<String> {
        seen.lock()
            .expect("record")
            .iter()
            .map(|(method, _)| method.clone())
            .collect()
    }

    /// A saved login as the daemon reports it.
    fn summary() -> Value {
        json!({
            "id": "login-1",
            "name": "work",
            "source": "api_key",
            "protocol": "openai_responses",
            "origin": "https://api.example.com",
            "models": ["gpt-5"],
            "created_at": "2026-12-25T09:00:00Z"
        })
    }

    /// The arguments of a gateway login that sends no credential.
    fn add_args() -> AddArgs {
        AddArgs {
            name: "work".to_owned(),
            api_key: false,
            origin: None,
            gateway: Some("https://gw.example.com".to_owned()),
            claude_subscription: false,
            openai_plan: false,
            from_package: None,
            accept_claude_terms_risk: false,
            protocol: Some(CliProtocol::OpenaiResponses),
            models: vec!["gpt-5".to_owned()],
            extra_paths: Vec::new(),
            auth: None,
            no_key: true,
            replace: false,
            key_stdin: false,
            expect: None,
            json: false,
        }
    }

    #[tokio::test]
    async fn the_saved_logins_are_listed() {
        let (daemon, seen) = daemon(|request| {
            Ok(match request.method() {
                method::SANDBOX_LOGIN_LIST => json!({"logins": [summary()]}),
                _ => json!({}),
            })
        });

        let code = run("local", &daemon.paths, Action::List { json: false })
            .await
            .expect("lists");

        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(methods(&seen), [method::SANDBOX_LOGIN_LIST]);
    }

    #[tokio::test]
    async fn a_login_is_removed_by_its_name() {
        let (daemon, seen) = daemon(|request| {
            Ok(match request.method() {
                method::SANDBOX_LOGIN_REMOVE => json!({"removed": true, "name": "work"}),
                _ => json!({}),
            })
        });

        let code = run(
            "local",
            &daemon.paths,
            Action::Remove(RemoveArgs {
                name: "work".to_owned(),
                json: false,
            }),
        )
        .await
        .expect("removes");

        assert_eq!(code, ExitCode::SUCCESS);

        assert_eq!(methods(&seen), [method::SANDBOX_LOGIN_REMOVE]);
        let seen = seen.lock().expect("record");
        assert_eq!(seen[0].1["name"], "work", "{:?}", seen[0].1);
    }

    #[tokio::test]
    async fn an_unconfirmed_login_names_the_digest_to_confirm() {
        let (daemon, seen) = daemon(|request| {
            Ok(match request.method() {
                method::SANDBOX_LOGIN_ADD => json!({
                    "outcome": "proposed",
                    "origin": "https://gw.example.com",
                    "addresses": ["93.184.216.34:443"],
                    "paths": ["POST /v1/responses"],
                    "digest": "digest-1"
                }),
                _ => json!({}),
            })
        });

        let error = run("local", &daemon.paths, Action::Add(Box::new(add_args())))
            .await
            .expect_err("the login is not confirmed");

        let error = error.to_protocol_error();
        assert_eq!(
            error.code, SANDBOX_LOGIN_NEEDS_CONFIRMATION_CODE,
            "{error:?}"
        );
        assert_eq!(
            error.recover.as_deref(),
            Some("pass --expect digest-1"),
            "{error:?}"
        );
        // The first call carries neither the credential nor the digest.
        assert_eq!(methods(&seen), [method::SANDBOX_LOGIN_ADD]);
        let seen = seen.lock().expect("record");
        let params = &seen[0].1;
        assert!(params.get("expect").is_none(), "{params}");
        assert!(params.get("secret").is_none(), "{params}");
    }

    #[tokio::test]
    async fn a_confirmed_login_is_saved_with_its_digest() {
        let (daemon, seen) = daemon(|request| {
            Ok(match request.method() {
                method::SANDBOX_LOGIN_ADD => json!({
                    "outcome": "saved",
                    "id": "login-1",
                    "name": "work",
                    "source": "gateway",
                    "protocol": "openai_responses",
                    "origin": "https://gw.example.com",
                    "models": ["gpt-5"],
                    "created_at": "2026-12-25T09:00:00Z"
                }),
                _ => json!({}),
            })
        });

        let mut args = add_args();
        args.expect = Some("digest-1".to_owned());
        let code = run("local", &daemon.paths, Action::Add(Box::new(args)))
            .await
            .expect("saves");

        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(methods(&seen), [method::SANDBOX_LOGIN_ADD]);
        let seen = seen.lock().expect("record");
        let params = &seen[0].1;
        assert_eq!(params["name"], "work", "{params}");
        assert_eq!(params["source"], "gateway", "{params}");
        assert_eq!(params["expect"], "digest-1", "{params}");
        assert_eq!(params["no_key"], true, "{params}");
        assert!(params.get("secret").is_none(), "{params}");
    }

    #[tokio::test]
    async fn a_refused_login_reaches_the_owner() {
        let (daemon, _seen) = daemon(|_request| {
            Err(ProtocolError::new(
                ErrorClass::Configuration,
                SANDBOX_LOGIN_REFUSED_CODE,
                "the ChatGPT plan is not available in this release: it could not be tested with a \
paid plan. Use --api-key or --gateway",
                Some("pass --api-key or --gateway".to_owned()),
            ))
        });

        let mut args = add_args();
        args.no_key = false;
        args.gateway = None;
        args.api_key = true;
        args.origin = Some("https://api.example.com".to_owned());
        let error = run("local", &daemon.paths, Action::Add(Box::new(args)))
            .await
            .expect_err("the plan is refused");

        let error = error.to_protocol_error();
        assert_eq!(error.code, SANDBOX_LOGIN_REFUSED_CODE, "{error:?}");
        assert!(
            error
                .msg
                .contains("the ChatGPT plan is not available in this release"),
            "{error:?}"
        );
    }

    #[test]
    fn the_digest_of_a_refusal_is_read_from_its_remedy() {
        let error = CliError::Protocol(ProtocolError::new(
            ErrorClass::Configuration,
            SANDBOX_LOGIN_NEEDS_CONFIRMATION_CODE,
            "confirm the login for https://gw.example.com",
            Some("pass --expect digest-1".to_owned()),
        ));
        assert_eq!(
            digest_from_confirmation(&error).as_deref(),
            Some("digest-1")
        );
        let error = CliError::Protocol(ProtocolError::new(
            ErrorClass::Configuration,
            SANDBOX_LOGIN_NEEDS_CONFIRMATION_CODE,
            "the login has no secret",
            Some("pass the secret or use --no-key for a gateway login".to_owned()),
        ));
        assert_eq!(digest_from_confirmation(&error), None);
    }

    #[tokio::test]
    async fn a_remote_host_is_refused_before_anything_is_read() {
        let dir = pohunek_test_support::tempdir().expect("tempdir");
        let root = dir.path();
        let paths = Paths {
            runtime_dir: root.to_path_buf(),
            socket: root.join("daemon.sock"),
            data_dir: root.join("data"),
            log_dir: root.join("logs"),
            cache_dir: root.join("cache"),
            config_home: root.join("config-home"),
            config_dir: root.join("config"),
            origin_source: pohunek_client::OriginSource::Omitted,
        };
        let mut args = add_args();
        args.key_stdin = true;
        args.expect = Some("digest-1".to_owned());
        let error = run("remote-box", &paths, Action::Add(Box::new(args)))
            .await
            .expect_err("a remote host is refused");
        match error {
            CliError::LocalOnlyCommand { command, host } => {
                assert_eq!(command, "sandbox login add");
                assert_eq!(host, "remote-box");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }
}
