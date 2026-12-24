//! Command line of TiVisor.

#![deny(unsafe_op_in_unsafe_fn)]
#![warn(clippy::undocumented_unsafe_blocks)]

use std::io::{self, Write};
use std::process::ExitCode;

use tivisor::host::{Host, HostError};

mod output;
mod run;
mod signals;

const USAGE: &str = "\
Usage: tivisor <command>

Commands:
  run      Run a VM until its power is off
  check    List the required host features and whether each one is available
  help     Show this message

Arguments of run:
  --kernel FILE       Linux kernel for x86-64 (bzImage)
  --cpus N            Number of vCPUs, from 1 to 255
  --memory-mib N      RAM in MiB
  --memory-allocation on-demand|prepared
                      How the RAM is allocated (optional). on-demand, the default, only
                      uses what the guest needs, and 2 MiB pages if the settings
                      shmem_enabled and hugepages-2048kB/shmem_enabled of the host allow
                      them. prepared allocates all RAM at once and combines it to 2 MiB
                      pages, which works unless the settings forbid it. Every start and
                      restart takes longer then.
  --initramfs FILE    Initramfs (optional)
  --cmdline TEXT      Command line of the kernel (optional). The guest only shows
                      messages if this contains console=ttyS0.

The serial port of the guest goes to the standard output. Messages of TiVisor go to
the standard error. SIGINT and SIGTERM end the VM at once, without asking the guest.

Exit codes of run:
  0      The guest turned the power off
  1      The VM could not start
  2      The command line of tivisor is wrong
  3      The VM started, but could not continue
  130    SIGINT ended the VM
  143    SIGTERM ended the VM
";

/// Exit code for a wrong command line. A failed command exits with 1.
const EXIT_USAGE: u8 = 2;

// Unlike the macros, these do not panic if the stream is closed.
fn print(text: &str) {
    let _ = io::stdout().write_all(text.as_bytes());
    let _ = io::stdout().flush();
}

fn print_error(text: &str) {
    let _ = io::stderr().write_all(text.as_bytes());
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let is_help = |arg: &_| arg == "--help" || arg == "-h";
    let error = match args.as_slice() {
        [cmd] if cmd == "check" => return check(),
        [cmd] if cmd == "help" || is_help(cmd) => {
            print(USAGE);
            return ExitCode::SUCCESS;
        }
        [cmd, arg] if cmd == "run" && is_help(arg) => {
            print(USAGE);
            return ExitCode::SUCCESS;
        }
        [cmd, rest @ ..] if cmd == "run" => match run::Arguments::parse(rest) {
            Ok(arguments) => return run::run(&arguments),
            Err(e) => e,
        },
        [] => "a command is missing".into(),
        [cmd, ..] if cmd == "check" || cmd == "help" => format!("{cmd:?} has no arguments"),
        [cmd, ..] => format!("unknown command {cmd:?}"),
    };
    print_error(&format!("error: {error}\nTry 'tivisor help'.\n"));
    ExitCode::from(EXIT_USAGE)
}

fn check() -> ExitCode {
    match Host::open() {
        Ok(host) => {
            print(&host.report().to_string());
            ExitCode::SUCCESS
        }
        Err(e) => {
            if let HostError::Missing(report) = &e {
                print(&report.to_string());
            }
            print_error(&format!("error: {e}\n"));
            ExitCode::FAILURE
        }
    }
}
