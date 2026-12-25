//! The guard on the command line of a sandbox login.
//!
//! The credential of a login is never an argument: it is read from stdin with
//! `--key-stdin` or typed at a terminal without echo. The guard refuses such
//! an argument before the parser sees it, so its value never reaches an error
//! message, a log line or a shell history.

// Rust guideline compliant 2026-12-25

use std::ffi::OsString;

use clap::error::{ContextKind, ContextValue};

use crate::Cli;

/// The arguments that would carry a credential.
const SECRET_FLAGS: [&str; 2] = ["--key", "--secret"];

impl Cli {
    /// Parses the command line, refusing a key passed as an argument without
    /// ever echoing its value (case L9).
    pub(crate) fn try_parse_from<I, T>(itr: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        let args: Vec<OsString> = itr.into_iter().map(Into::into).collect();
        parse(args, <Self as clap::Parser>::try_parse_from)
    }
}

/// Parses a command line, refusing a credential that is passed as an argument.
///
/// The parser's own error would name the value, so an unknown value of
/// `sandbox login add` is reported without it.
pub(crate) fn parse<T, F>(args: Vec<OsString>, parse: F) -> Result<T, clap::Error>
where
    F: FnOnce(Vec<OsString>) -> Result<T, clap::Error>,
{
    let login_add = is_login_add(&args);
    if login_add && carries_a_secret(&args) {
        return Err(secret_usage_error());
    }
    match parse(args) {
        Err(error) if login_add && names_a_value(&error) => Err(secret_usage_error()),
        other => other,
    }
}

/// Whether the command line adds a login.
fn is_login_add(args: &[OsString]) -> bool {
    ["sandbox", "login", "add"]
        .iter()
        .all(|word| args.iter().any(|arg| arg == word))
}

/// Whether the command line names a credential as an argument.
fn carries_a_secret(args: &[OsString]) -> bool {
    args.iter().any(|arg| {
        let text = arg.to_string_lossy();
        SECRET_FLAGS
            .iter()
            .any(|flag| text == *flag || text.starts_with(&format!("{flag}=")))
    })
}

/// Whether the error of the parser names a value that the command line does
/// not allow.
///
/// A flag names itself, so the user sees the typo. A value is a credential
/// the command line refused, so the error must not repeat it.
fn names_a_value(error: &clap::Error) -> bool {
    if error.kind() != clap::error::ErrorKind::UnknownArgument {
        return false;
    }
    let Some(ContextValue::String(argument)) = error.get(ContextKind::InvalidArg) else {
        return false;
    };
    !argument.starts_with("--")
}

/// The usage error a credential on the command line earns.
fn secret_usage_error() -> clap::Error {
    clap::Error::raw(
        clap::error::ErrorKind::UnknownArgument,
        "unexpected argument found\n\nA sandbox login key is never accepted on the command line; \
         pass it with --key-stdin or type it at the terminal prompt.\n",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The value a test never wants to see in an error.
    const SECRET: &str = "sk-guard-never-echo-this-value";

    /// A command line of `pohunek sandbox login add`.
    fn login_add(extra: &[&str]) -> Vec<OsString> {
        let mut args: Vec<OsString> = ["pohunek", "sandbox", "login", "add", "work"]
            .iter()
            .map(OsString::from)
            .collect();
        args.extend(extra.iter().map(OsString::from));
        args
    }

    /// The error of a parser that refuses an argument it names.
    fn refusing_parser(
        argument: &str,
    ) -> impl FnOnce(Vec<OsString>) -> Result<(), clap::Error> + use<> {
        let argument = argument.to_owned();
        move |_args| {
            let mut error = clap::Error::raw(
                clap::error::ErrorKind::UnknownArgument,
                format!("unexpected argument '{argument}' found"),
            );
            error.insert(ContextKind::InvalidArg, ContextValue::String(argument));
            Err(error)
        }
    }

    #[test]
    fn a_key_argument_is_refused_without_its_value() {
        for extra in [
            vec!["--key", SECRET],
            vec!["--key=sk-value"],
            vec!["--secret", SECRET],
        ] {
            let error = parse(login_add(&extra), refusing_parser("unused"))
                .expect_err("the credential is refused");
            assert!(!error.to_string().contains(SECRET), "{error}");
            assert!(error.to_string().contains("--key-stdin"), "{error}");
        }
    }

    #[test]
    fn an_unknown_value_of_the_login_command_is_reported_without_its_value() {
        let error = parse(login_add(&[SECRET]), refusing_parser(SECRET))
            .expect_err("the unknown value is refused");
        assert!(!error.to_string().contains(SECRET), "{error}");
    }

    #[test]
    fn an_unknown_flag_of_the_login_command_names_the_flag() {
        let error = parse(login_add(&["--jsn"]), refusing_parser("--jsn"))
            .expect_err("the unknown flag is refused");
        assert!(error.to_string().contains("--jsn"), "{error}");
    }

    #[test]
    fn a_key_outside_the_login_command_is_left_to_the_parser() {
        let args: Vec<OsString> = ["pohunek", "session", "list"]
            .iter()
            .map(OsString::from)
            .collect();
        let error = parse(args, refusing_parser(SECRET)).expect_err("the parser decides");
        assert!(error.to_string().contains(SECRET), "{error}");
    }
}
