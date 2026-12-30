//! Command line of TiVisor.

#![deny(unsafe_op_in_unsafe_fn)]
#![warn(clippy::undocumented_unsafe_blocks)]
#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

use std::ffi::OsStr;
use std::io::{self, ErrorKind, Write};
use std::process::ExitCode;

use tivisor::host::{Host, HostError};

mod client;
mod console;
mod disk_file;
mod help;
#[cfg(test)]
#[path = "../tests/common/lists.rs"]
mod lists;
mod nic;
mod output;
mod ownership_command;
mod panics;
mod preparation;
mod run;
mod save_command;
mod saved_command;
mod saved_files;
mod signals;
#[cfg(test)]
mod test_process;

/// The line of the command `version`.
const VERSION: &str = concat!("tivisor ", env!("CARGO_PKG_VERSION"), "\n");

/// Exit code for a wrong command line. A failed command exits with 1.
const EXIT_USAGE: u8 = 2;

/// Prints the result of a command. Unlike the macros, this does not panic if the stream is
/// closed. That the reader has seen enough is no failure.
fn print(text: &str) -> ExitCode {
    end_of_output(write(text), "")
}

/// Prints a part of the result.
fn write(text: &str) -> io::Result<()> {
    let mut output = io::stdout();
    output.write_all(text.as_bytes())?;
    output.flush()
}

/// The exit code after the last part of the result, or after an error. `before` is what the user has
/// to know then.
fn end_of_output(result: io::Result<()>, before: &str) -> ExitCode {
    match result {
        Err(e) if e.kind() != ErrorKind::BrokenPipe => {
            print_error(&format!("error: {before}cannot write the output: {e}"));
            ExitCode::FAILURE
        }
        _ => ExitCode::SUCCESS,
    }
}

/// Adds the name of the program to each line. On a terminal, the output of a guest appears
/// between the messages. That can happen after every [`output::PIECE`], so longer lines are
/// divided.
fn message(text: &str) -> String {
    const NAME: &str = "tivisor: ";
    const LONGEST: usize = output::PIECE - NAME.len() - 1;
    let mut message = String::new();
    for mut line in text.lines() {
        loop {
            let (part, rest) = line.split_at(line.floor_char_boundary(LONGEST));
            message.extend([NAME, part, "\n"]);
            line = rest;
            if line.is_empty() {
                break;
            }
        }
    }
    message
}

fn print_error(text: &str) {
    let _ = io::stderr().write_all(message(text).as_bytes());
}

/// A command for a running VM has the same user as the VMM, but not its restrictions, for example those
/// of its service. So a VMM that an attacker controls must not get to the files of the host through this
/// process. `run` and `restore` do the same later, together with their other restrictions.
fn hide_from_the_vmm() {
    if let Err(error) = tivisor::isolation::protect_memory() {
        print_error(&format!(
            "warning: {error}. Until this command ends, other processes of the same user can use its \
             files and its memory"
        ));
    }
}

/// The commands that have a VM themselves.
fn vm_command(name: &OsStr) -> Option<run::Command> {
    match name.to_str() {
        Some("run") => Some(run::Command::Run),
        Some("restore") => Some(run::Command::Restore),
        _ => None,
    }
}

fn main() -> ExitCode {
    signals::ignore_file_size_signal();
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let is_version = |arg: &_| arg == "version" || arg == "--version" || arg == "-V";
    if let Some(topic) = help::Topic::wanted(&args) {
        return match topic {
            Ok(topic) => print(&topic.text()),
            Err(e) => {
                print_error(&format!("error: {e}\ntry 'tivisor help'"));
                ExitCode::from(EXIT_USAGE)
            }
        };
    }
    let error = match args.as_slice() {
        [cmd] if cmd == "check" => return check(),
        [cmd] if is_version(cmd) => return print(VERSION),
        [cmd, rest @ ..] if let Some(command) = vm_command(cmd) => {
            match run::Arguments::parse(command, rest) {
                Ok(arguments) => return run::run(&arguments),
                Err(e) => e,
            }
        }
        [cmd, rest @ ..] if client::Arguments::is_command(cmd) => {
            hide_from_the_vmm();
            match client::Arguments::parse(cmd, rest) {
                Ok(arguments) => return arguments.run(),
                Err(e) => e,
            }
        }
        [cmd, rest @ ..] if cmd == ownership_command::NAME => {
            match ownership_command::parse(rest) {
                Ok(command) => {
                    let result = match &command {
                        ownership_command::Command::Create {
                            directory,
                            variables,
                        } => ownership_command::create(directory, variables.clone())
                            .map(|()| ExitCode::SUCCESS),
                        ownership_command::Command::SetVariables {
                            directory,
                            revision,
                            to,
                            discards_saved,
                        } => ownership_command::set_variables(
                            directory,
                            *revision,
                            to.clone(),
                            *discards_saved,
                        )
                        .map(|revision| print(&format!("Revision:       {revision}\n"))),
                        ownership_command::Command::Show(directory) => {
                            hide_from_the_vmm();
                            ownership_command::show(directory).map(|text| print(&text))
                        }
                    };
                    return result.unwrap_or_else(|e| {
                        print_error(&format!("error: {e}"));
                        ExitCode::FAILURE
                    });
                }
                Err(e) => e,
            }
        }
        [cmd, rest @ ..] if cmd == saved_command::NAME => match saved_command::parse(rest) {
            Ok(directory) => {
                hide_from_the_vmm();
                return match saved_command::show(&directory) {
                    Ok(text) => print(&text),
                    Err(e) => {
                        print_error(&format!("error: {e}"));
                        ExitCode::FAILURE
                    }
                };
            }
            Err(e) => e,
        },
        [] => "a command is missing".into(),
        [cmd, ..] if cmd == "check" || is_version(cmd) => {
            format!("{cmd:?} has no arguments")
        }
        [cmd, ..] => format!("unknown command {cmd:?}"),
    };
    print_error(&format!("error: {error}\n{}", help::Topic::advice(&args)));
    ExitCode::from(EXIT_USAGE)
}

fn check() -> ExitCode {
    match Host::open() {
        Ok(host) => match host.hidden_features() {
            Ok(hidden) => print(&format!("{}\n{hidden}", host.report())),
            Err(e) => {
                let _ = print(&host.report().to_string());
                print_error(&format!("error: {e}"));
                ExitCode::FAILURE
            }
        },
        Err(e) => {
            if let HostError::Missing(report) = &e {
                // This command fails in any case.
                let _ = print(&report.to_string());
            }
            print_error(&format!("error: {e}"));
            ExitCode::FAILURE
        }
    }
}
