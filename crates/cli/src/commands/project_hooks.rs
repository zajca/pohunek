//! `pohunek project hooks` — show the hook scripts of a project's repository
//! and change the answer on them.
//!
//! The daemon reads the scripts; the command serves the local daemon only,
//! because only the owner of that host may answer.

// Rust guideline compliant 2026-06-26

use std::path::{Path, PathBuf};

use protocol::{method, ErrorClass, HookReview, ProjectHookScriptsParams, ProtocolError};

use crate::client::Client;
use crate::commands::hooks_question::{self, escaped, Reply};
use crate::error::CliError;
use crate::paths::Paths;
use crate::target::is_local_host;

/// The arguments of `project hooks`.
#[derive(Debug, clap::Args)]
pub(crate) struct HooksArgs {
    /// Project reference: `<id|label>`.
    pub(crate) project: String,
    /// Read the scripts of this checkout instead of the main one.
    #[arg(long, value_name = "DIR", conflicts_with = "commit")]
    pub(crate) checkout: Option<PathBuf>,
    /// Read the scripts of this revision of the repository.
    #[arg(long, value_name = "REV")]
    pub(crate) commit: Option<String>,
    /// Allow every shown script without asking.
    #[arg(long)]
    pub(crate) yes: bool,
    /// Emit machine-readable JSON instead of human text.
    #[arg(long)]
    pub(crate) json: bool,
}

/// Printed when no shown script takes an answer.
const NOTHING_TO_ANSWER: &str = "Nothing to allow: none of these can be answered. A script \
that cannot run stays off; change it, or use a host script.";

/// Run `project hooks` against the daemon for `host`.
pub(crate) async fn run(host: &str, paths: &Paths, args: HooksArgs) -> Result<(), CliError> {
    if !is_local_host(host) {
        return Err(refusal(
            "local_only_method",
            "hook scripts are files of the daemon host",
            "run the command on that host",
        ));
    }
    let mut client = Client::connect(host, paths).await?;
    let params = ProjectHookScriptsParams {
        reference: args.project,
        checkout: args.checkout.as_deref().map(absolute).transpose()?,
        commit: args.commit,
    };
    let review = scripts(&mut client, params.clone()).await?;
    // A script without a digest cannot be answered: it can never run, or a
    // commit does not show what would.
    let answered = review
        .scripts
        .iter()
        .filter(|script| script.sha256.is_some())
        .count();
    let answerable = review.answerable && answered > 0;
    let interactive = !args.json && hooks_question::at_terminal();
    if args.yes && answered > 0 {
        hooks_question::answer(&mut client, &review, true).await?;
    } else if interactive && answerable {
        return ask(&mut client, &review).await;
    }
    if args.json {
        let shown = if args.yes {
            scripts(&mut client, params).await?
        } else {
            review
        };
        print!("{}", crate::commands::render_json(&shown)?);
        return Ok(());
    }
    if review.scripts.is_empty() {
        println!("No repository hook scripts.");
        return Ok(());
    }
    let shown = if args.yes {
        scripts(&mut client, params).await?
    } else {
        review
    };
    print!("{}", hooks_question::render(&shown.scripts, true).0);
    if answered == 0 {
        eprintln!("{NOTHING_TO_ANSWER}");
    } else if args.yes {
        println!(
            "Every script shown as allowed runs. post-create does not run for worktrees that \
             already exist."
        );
    } else {
        eprintln!(
            "Nothing was changed. To answer, run the command in a terminal on this host, outside \
             pohunek sessions, or pass --yes."
        );
    }
    Ok(())
}

/// Asks about every script shown that can be answered: yes allows all of them,
/// no turns all of them off, and leaving keeps the answers on record.
async fn ask(client: &mut Client, review: &HookReview) -> Result<(), CliError> {
    let count = review
        .scripts
        .iter()
        .filter(|script| script.sha256.is_some())
        .count();
    let intro = if count == 1 {
        "This repository has a script that runs on this computer as you:".to_owned()
    } else {
        format!("This repository has {count} scripts that run on this computer as you:")
    };
    let them = if count == 1 { "it" } else { "them" };
    let question = format!("Run {them}?  y = yes   n = no, turn {them} off");
    let left = if count < review.scripts.len() {
        " A script without an answer above stays off."
    } else {
        ""
    };
    match hooks_question::ask(intro, review.scripts.clone(), question, "keep").await? {
        Reply::Yes => {
            hooks_question::answer(client, review, true).await?;
            println!("Allowed. A changed script is asked about again.{left}");
        }
        Reply::No => {
            hooks_question::answer(client, review, false).await?;
            println!("Turned off.{left}");
        }
        Reply::Cancelled | Reply::Silent => println!("Nothing changed."),
    }
    Ok(())
}

/// The scripts `params` names, from a daemon that holds answers on them.
async fn scripts(
    client: &mut Client,
    params: ProjectHookScriptsParams,
) -> Result<HookReview, CliError> {
    match client.call::<method::ProjectHookScripts>(params).await {
        Err(CliError::Protocol(error)) if error.code == "method_not_found" => Err(refusal(
            "project_hooks_unsupported",
            "the daemon runs every repository hook script and holds no permission for them",
            "upgrade the daemon",
        )),
        other => other,
    }
}

/// `directory` as the daemon, whose working directory differs, reads it.
fn absolute(directory: &Path) -> Result<PathBuf, CliError> {
    std::fs::canonicalize(directory).map_err(|error| {
        refusal(
            "hooks_checkout_unreadable",
            &format!(
                "{} cannot be read: {error}",
                escaped(directory.as_os_str().as_encoded_bytes())
            ),
            "pass a checkout of the project with --checkout",
        )
    })
}

fn refusal(code: &str, msg: &str, recover: &str) -> CliError {
    CliError::Protocol(ProtocolError::new(
        ErrorClass::Configuration,
        code,
        msg.to_owned(),
        Some(recover.to_owned()),
    ))
}
