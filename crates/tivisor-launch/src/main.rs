//! Starts the VMM of one VM as a user of its own (`docs/spec/05-isolation/03-launcher.md`).
//!
//! It begins as root, opens what the user of the VMM cannot open, gives up all privileges, and becomes
//! `tivisor` with `execve`. So no process of TiVisor is root while the VM runs. It reads nothing that
//! the guest or the user of the VMM can change.
//!
//! - [`arguments`]: what the user wants, and the arguments of `tivisor`
//! - [`limits`]: whether the control group has limits
//! - [`users`]: who the VMM is, and who operates the VM
//! - [`paths`]: files of root, without a way for others to replace them
//! - [`socket`]: the socket of the API
//! - [`devices`]: taps and block devices
//! - [`saved`]: the files of a saved VM
//! - [`processes`]: whether a process of an earlier VMM is left
//! - [`variables`]: the process with the UEFI variables
//! - [`child`]: what a child as the user of the VMM can find out
//! - [`privileges`]: what is left after `execve`

#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs, clippy::undocumented_unsafe_blocks)]
#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
compile_error!("TiVisor supports only x86-64 Linux hosts");

mod arguments;
mod child;
mod devices;
mod limits;
mod paths;
mod privileges;
mod processes;
mod saved;
mod socket;
#[cfg(test)]
mod tests;
mod users;
mod variables;

use std::convert::Infallible;
use std::ffi::{CString, OsStr, OsString};
use std::fmt::Display;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::panic::UnwindSafe;
use std::process::ExitCode;

use arguments::{Arguments, Command};
use saved::Saved;
use socket::Socket;
use users::{Program, Users};
use variables::{Connections, Service};

/// The VMM reads these variables of the environment, and nothing else.
const ENVIRONMENT: [&str; 2] = ["GLIBC_TUNABLES", "MALLOC_ARENA_MAX"];

/// What went wrong before the VMM has started, as a message for the user.
enum Failure {
    /// The arguments are wrong. Exit code 2.
    Arguments(String),
    /// Something else. Exit code 1.
    Other(String),
    /// A process that was started here may still exist, so nobody may believe that everything is as
    /// before. Exit code 3.
    Left(String),
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

/// Nobody has to read the messages, so a failure to write them changes nothing.
fn tell(kind: &str, message: impl Display) {
    let text = format!("tivisor-launch: {kind}{message}\n");
    let _ = io::stderr().write_all(text.as_bytes());
}

fn warn(message: impl Display) {
    tell("warning: ", message);
}

/// For the system calls that return -1 after an error.
fn check(result: impl Into<i64>) -> io::Result<i64> {
    match result.into() {
        -1 => Err(io::Error::last_os_error()),
        result => Ok(result),
    }
}

/// The exit code and the message, unless the arguments only asked for a text.
fn failure_of(run: impl FnOnce() -> Result<(), Failure> + UnwindSafe) -> Option<(u8, String)> {
    Some(match std::panic::catch_unwind(run) {
        Ok(Ok(())) => return None,
        Ok(Err(Failure::Arguments(message))) => (2, message),
        Ok(Err(Failure::Other(message))) => (1, message),
        Ok(Err(Failure::Left(message))) => (3, message),
        // The guest has not run, but after a defect nothing else is certain. So this is not exit code 1.
        Err(_) => (
            3,
            "this is a defect of tivisor-launch. The socket of the API and a process of \
             tivisor-variables may be left"
                .into(),
        ),
    })
}

fn main() -> ExitCode {
    let Some((code, message)) = failure_of(|| run(std::env::args_os().skip(1))) else {
        return ExitCode::SUCCESS;
    };
    tell("error: ", message);
    match code {
        2 => tell("", "see tivisor-launch --help"),
        3 => tell(
            "",
            "the VM has not started. Before anybody starts it again, read \"If the exit code is 3\" in \
             docs/launcher.md",
        ),
        _ => {}
    }
    ExitCode::from(code)
}

/// Returns only without a VMM.
fn run(arguments: impl Iterator<Item = OsString>) -> Result<(), Failure> {
    let arguments = match arguments::parse(arguments).map_err(Failure::Arguments)? {
        Command::Show(text) => {
            let shown = io::stdout().write_all(text.as_bytes());
            return shown.map_err(|e| Failure::Other(format!("cannot write: {e}")));
        }
        Command::Start(arguments) => arguments,
    };
    let users =
        users::find(&arguments.users, arguments.share_network).map_err(Failure::Arguments)?;
    match start(&arguments, &users)? {}
}

/// The order is that of 3.1 in the specification. Three rules must stay true:
///
/// - Every child is started before a device is opened. Otherwise it could keep the device.
/// - Root opens nothing in a place that the users of the VM can change.
/// - Nothing here takes a lock as evidence that a VM has ended.
fn start(arguments: &Arguments, users: &Users) -> Result<Infallible, Failure> {
    privileges::prepare_process()?;
    limits::check(&arguments.limits)?;
    let old_handler = child::handle_ends(libc::SIG_DFL)?;
    // Whoever could replace it would get everything that the VMM gets.
    let program = &arguments.program[0];
    paths::check_program(program.as_ref()).map_err(|e| {
        format!(
            "cannot use {program:?} as the program of the VMM: {e}. See \"Install the programs\" in \
             docs/launcher.md"
        )
    })?;
    // This also finds mistakes while everything can still be undone.
    processes::check(Program::Vmm, &users.vmm, program)?;
    // The arguments were checked, so there is a user for them.
    let service = arguments.variables.as_ref().zip(users.variables.as_ref());
    let service = service
        .map(|(variables, identity)| Service::check(arguments, variables, identity))
        .transpose()?;

    let socket = arguments.api.as_deref();
    let socket = socket
        .map(|path| Socket::create(path, users.operator))
        .transpose()?;
    let (child, connections) = match service {
        Some(service) => {
            let (child, connections) = service.start(old_handler);
            (child, connections.map(Some))
        }
        None => (None, Ok(None)),
    };
    // All that is open ends here after a failure, so the child ends too.
    let problem = match connections {
        Ok(connections) => become_vmm(arguments, users, socket, connections, old_handler),
        Err(problem) => {
            drop(socket);
            problem
        }
    };
    Err(match child {
        Some(child) => child.end(problem),
        None => Failure::Other(problem),
    })
}

/// The rest of the start. Returns only without a VMM, and why.
fn become_vmm(
    arguments: &Arguments,
    users: &Users,
    socket: Option<Socket>,
    connections: Option<Connections>,
    old_handler: libc::sighandler_t,
) -> String {
    let become_it = || -> Result<Infallible, String> {
        // The arguments were checked, so there is an operator.
        let saved = arguments.saved.as_deref().zip(users.operator);
        let saved = saved
            .map(|(directory, operator)| Saved::open(directory, operator))
            .transpose()?;
        let devices = arguments.devices.iter();
        let devices: Vec<_> = devices
            .map(|device| device.open(&users.vmm))
            .collect::<Result<_, _>>()?;
        match arguments.share_network {
            false => privileges::leave_network(Program::Vmm)?,
            true => warn("the VMM can use the network of the host (--share-network)"),
        }

        privileges::become_user(Program::Vmm, &users.vmm)?;
        let mut program = arguments.fill(&devices.iter().map(|d| d.value).collect::<Vec<_>>())?;
        if let Some(saved) = &saved {
            program.extend(saved.arguments().map(OsString::from));
        }
        if let Some(Connections { variables, control }) = &connections {
            program.push("--variables-with".into());
            let (variables, control) = (variables.as_raw_fd(), control.as_raw_fd());
            program.push(format!("renew-fd={control},fd={variables}").into());
        }
        if let Some(socket) = &socket {
            program.push("--api-fd".into());
            program.push(socket.listener.as_raw_fd().to_string().into());
            if let Some(operator) = users.operator {
                program.push("--api-user".into());
                program.push(operator.uid.to_string().into());
            }
        }
        let given = devices.iter().map(|device| &device.file);
        let given = given.chain(socket.as_ref().map(|socket| &socket.listener));
        let connections = connections.iter();
        let given = given.chain(connections.flat_map(|both| [&both.variables, &both.control]));
        let saved = saved.iter().flat_map(|saved| [&saved.ram, &saved.state]);
        for file in given.chain(saved) {
            privileges::keep_open(file)?;
        }
        child::handle_ends(old_handler)?;
        Err(execute(&program, &ENVIRONMENT))
    };
    let Err(problem) = become_it();
    problem
}

/// Becomes the program, or returns why that is not possible. It gets these variables of the environment, as
/// far as they exist, and no others.
fn execute(program: &[OsString], environment: &[&str]) -> String {
    let string = |text: &OsStr| CString::new(text.as_bytes());
    let arguments: Result<Vec<_>, _> = program.iter().map(|text| string(text)).collect();
    let variables = environment.iter().filter_map(|name| {
        let value = std::env::var_os(name)?;
        let mut text = OsString::from(name);
        text.push("=");
        text.push(value);
        Some(CString::new(text.into_vec()))
    });
    let variables: Result<Vec<_>, _> = variables.collect();
    let (Ok(arguments), Ok(variables)) = (arguments, variables) else {
        return "an argument has a zero byte".into();
    };
    let pointers = |strings: &[CString]| {
        let pointers = strings.iter().map(|string| string.as_ptr());
        pointers.chain([std::ptr::null()]).collect::<Vec<_>>()
    };
    let (argument_pointers, variable_pointers) = (pointers(&arguments), pointers(&variables));
    // SAFETY: both lists end with a null pointer, and their strings live until after the call.
    unsafe {
        libc::execve(
            argument_pointers[0],
            argument_pointers.as_ptr(),
            variable_pointers.as_ptr(),
        )
    };
    let error = io::Error::last_os_error();
    format!("cannot start {:?}: {error}", program[0])
}
