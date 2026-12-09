use std::process::ExitCode;

fn main() -> ExitCode {
    // Runs before any thread starts, so removing the variable from the
    // environment races no reader.
    pohunek_cli::service::inherited::capture();
    pohunek_cli::run_cli()
}
