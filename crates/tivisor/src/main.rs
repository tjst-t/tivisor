//! Command line of TiVisor.

use std::process::ExitCode;

use tivisor::host::{Host, HostError};

const USAGE: &str = "\
Usage: tivisor <command>

Commands:
  check    List the required host features and whether each one is available
  help     Show this message
";

/// Exit code for a wrong command line. A failed command exits with 1.
const EXIT_USAGE: u8 = 2;

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [cmd] if cmd == "check" => check(),
        [cmd] if cmd == "help" || cmd == "--help" || cmd == "-h" => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        _ => {
            eprint!("{USAGE}");
            ExitCode::from(EXIT_USAGE)
        }
    }
}

fn check() -> ExitCode {
    match Host::open() {
        Ok(host) => {
            print!("{}", host.report());
            ExitCode::SUCCESS
        }
        Err(e) => {
            if let HostError::Missing(report) = &e {
                print!("{report}");
            }
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
