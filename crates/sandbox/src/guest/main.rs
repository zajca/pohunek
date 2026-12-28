//! `pohunek-sandbox-guest`: the guest's `/init`.
//!
//! It passes the launch gate before it mounts any disk, puts an overlay on the
//! read-only root image, runs the program on a terminal of its own and carries
//! that terminal and the program's end to the host. It is linked statically and
//! shipped in the initial ramdisk.

// Rust guideline compliant 2026-12-22

#![forbid(unsafe_code)]

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod export;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod login;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod machine;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod memory;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod network;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod tools;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod user;

fn main() -> std::process::ExitCode {
    pohunek_sandbox::retain_build_markers();
    // The installer checks each program it copies by this answer, and a
    // workspace build has this program on every platform.
    if std::env::args_os()
        .nth(1)
        .is_some_and(|name| name == "--version")
    {
        return print_version();
    }
    run()
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn run() -> std::process::ExitCode {
    machine::main()
}

fn print_version() -> std::process::ExitCode {
    use std::io::Write as _;

    let version = env!("CARGO_PKG_VERSION");
    match writeln!(std::io::stdout(), "pohunek-sandbox-guest {version}") {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(_closed) => std::process::ExitCode::FAILURE,
    }
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn run() -> std::process::ExitCode {
    use std::io::Write as _;

    // A closed standard error leaves only the exit status to report with.
    let _ = writeln!(std::io::stderr(), "the guest helper runs on Linux x86_64");
    std::process::ExitCode::FAILURE
}
