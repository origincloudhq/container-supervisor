//! `origin-container-supervisor`: runs the one container of an Origin Cloud
//! container OS instance.

use std::process::ExitCode;

const USAGE: &str = "Usage: origin-container-supervisor [--version]";

fn main() -> ExitCode {
    match std::env::args().nth(1).as_deref() {
        Some("--version" | "-V") => {
            println!("origin-container-supervisor {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("unknown argument: {other}\n{USAGE}");
            ExitCode::from(2)
        }
        None => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}
