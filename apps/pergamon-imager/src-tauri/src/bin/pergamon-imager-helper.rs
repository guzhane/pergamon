//! Privileged disk-flashing helper binary for Pergamon Imager.
//!
//! Invoked via OS elevation (Windows UAC, macOS admin prompt, Linux `pkexec`)
//! strictly for the short raw-disk flash + GPT + exFAT formatting step.

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("pergamon-imager-helper {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    eprintln!(
        "pergamon-imager-helper: privileged flash execution is not yet implemented in this scaffold"
    );
    ExitCode::from(2)
}
