//! What `main` does: arguments, output and exit codes.

use std::panic::{self, AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::process::ExitCode;

use tivisor_common::generation::Generation;

use crate::arguments::{Command, USAGE, parse};
use crate::keep::keep;
use crate::log::Log;
use crate::process;
use crate::serve::End;

/// The arguments are wrong.
const WRONG_ARGUMENTS: u8 = 2;

/// The message after a panic, which has written its place already.
pub(crate) const DEFECT: &str = "this is a defect of TiVisor";

pub(crate) fn exit_code(end: &End) -> u8 {
    match end {
        End::Finished => 0,
        End::NotActivated(_) => 1,
        End::Lost(_) => 3,
    }
}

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
            let run = |log: &mut Log| process::run(&store, connection, start, log);
            end_of(&store, run, &mut log)
        }
        Ok(Command::Keep {
            store,
            connection,
            control,
            start,
        }) => {
            let run = |log: &mut Log| keep(&store, connection, control, start, log);
            end_of(&store, run, &mut log)
        }
        Err(text) => {
            log.write(format_args!("{text}. See tivisor-variables --help"));
            ExitCode::from(WRONG_ARGUMENTS)
        }
    }
}

fn end_of(store: &Path, run: impl FnOnce(&mut Log) -> End, log: &mut Log) -> ExitCode {
    let end = catch_unwind(AssertUnwindSafe(|| run(log)));
    // After a panic nobody knows how far it has come.
    let end = end.unwrap_or(End::Lost(DEFECT.into()));
    match &end {
        // Without a text, a child has written it.
        End::NotActivated(text) | End::Lost(text) if !text.is_empty() => {
            // The most frequent reason is a wrong path, or a file system that is not mounted.
            log.write(format_args!("the store {store:?}: {text}"));
        }
        _ => {}
    }
    ExitCode::from(exit_code(&end))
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
