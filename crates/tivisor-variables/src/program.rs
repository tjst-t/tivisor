//! What `main` does: arguments, output and exit codes.

use std::panic::{self, AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::process::ExitCode;

use tivisor_common::generation::Generation;

use crate::arguments::{Command, USAGE, parse};
use crate::log::Log;
use crate::process;
use crate::serve::End;

/// The arguments are wrong.
const WRONG_ARGUMENTS: u8 = 2;

/// Runs `tivisor-variables` with the arguments of this process, which must have only one thread.
pub fn main() -> ExitCode {
    // The usual message can wait for whoever reads it, can have data of the guest, and may need files
    // that this process cannot open.
    panic::set_hook(Box::new(|info| {
        let place = info.location().map(ToString::to_string);
        Log::default().write(format_args!("panic at {}", place.unwrap_or_default()));
    }));
    let mut log = Log::default();
    match parse(std::env::args_os().skip(1)) {
        Ok(Command::Help) => code(show(USAGE)),
        Ok(Command::Version) => code(show(concat!(
            "tivisor-variables ",
            env!("CARGO_PKG_VERSION"),
            "\n"
        ))),
        Ok(Command::Create { store }) => match create(&store) {
            Ok(generation) => {
                if show(&format!("{generation}\n")) {
                    ExitCode::SUCCESS
                } else {
                    log.write(
                        "the UEFI variables were created, but the output cannot be written. Nobody \
                         knows their name now, so start again with another empty directory",
                    );
                    ExitCode::FAILURE
                }
            }
            Err(text) => {
                log.write(format_args!("the store {store:?}: {text}"));
                ExitCode::FAILURE
            }
        },
        Ok(Command::Serve {
            store,
            connection,
            start,
        }) => {
            let run = AssertUnwindSafe(|| process::run(&store, connection, start, &mut log));
            // After a panic nobody knows how far it has come.
            let end = catch_unwind(run).unwrap_or(End::Lost("this is a defect of TiVisor".into()));
            let code = match &end {
                End::Finished => 0,
                End::NotActivated(_) => 1,
                End::Lost(_) => 3,
            };
            match end {
                End::Finished => {}
                // The most frequent reason is a wrong path, or a file system that is not mounted.
                End::NotActivated(text) | End::Lost(text) => {
                    log.write(format_args!("the store {store:?}: {text}"));
                }
            }
            ExitCode::from(code)
        }
        Err(text) => {
            log.write(format_args!("{text}. See tivisor-variables --help"));
            ExitCode::from(WRONG_ARGUMENTS)
        }
    }
}

fn create(store: &Path) -> Result<Generation, String> {
    // Afterwards it would be too late: nobody can use a store without the name of its generation.
    process::check_output().map_err(|e| {
        format!("the standard output cannot show the name of the UEFI variables: {e}. Nothing was created")
    })?;
    process::create(store)
}

fn code(succeeded: bool) -> ExitCode {
    if succeeded {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn show(text: &str) -> bool {
    use std::io::Write;
    std::io::stdout().write_all(text.as_bytes()).is_ok()
}
