//! Starts `tivisor-variables`, which keeps the UEFI variables of the VM as another user (3 and 9.3).
//!
//! The child of this process is `tivisor-variables keep`. It stays one when this process becomes the VMM, and
//! has a child itself, which uses the variables and can be replaced after a failure. Both end by themselves
//! when the two connections to the VMM are closed, so nothing here sends a signal.

use std::convert::Infallible;
use std::ffi::OsString;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use tivisor_common::variables::restart;

use crate::arguments::{Arguments, Variables};
use crate::child::{handle_ends, is_left, wait};
use crate::paths::{Directory, check_program};
use crate::privileges::{self, VARIABLES_MEMORY};
use crate::processes;
use crate::users::{Identity, Program, with_effective};
use crate::{Failure, check, execute, tell};

/// Until the child has become the program. The file system of the program can be slow.
const START_LIMIT: Duration = Duration::from_secs(10);
/// After the connections are closed. `keep` waits up to 30 seconds for its child, which may have to wait for a
/// slow disk, and 10 more after it has killed it. So it nearly always says itself whether that has ended.
const END_LIMIT: Duration = Duration::from_secs(45);

/// What is necessary to start it.
pub(crate) struct Service<'a> {
    arguments: &'a Variables,
    identity: &'a Identity,
    file: PathBuf,
    share_network: bool,
}

/// `tivisor-variables keep`, which has to end before this process can say that nothing is left.
#[derive(Clone, Copy)]
pub(crate) struct Child(libc::pid_t);

/// What the VMM gets, or the other ends of it.
pub(crate) struct Connections {
    /// For the variables.
    pub(crate) variables: OwnedFd,
    /// For another process after a failure. The VMM keeps it open until its end, because `keep` takes the end
    /// of it for the end of the VMM.
    pub(crate) control: OwnedFd,
}

impl<'a> Service<'a> {
    /// Refuses what could not work, or what the VMM could have changed. Nothing is started or created here,
    /// except for tests that have ended.
    pub(crate) fn check(
        arguments: &'a Arguments,
        variables: &'a Variables,
        identity: &'a Identity,
    ) -> Result<Self, Failure> {
        // As the path is written, also if `tivisor` is a link.
        let file = PathBuf::from(&arguments.program[0]).with_file_name("tivisor-variables");
        // A VMM that could replace it could become the other user at the next start.
        check_program(&file).map_err(|e| {
            format!(
                "cannot use {file:?}, which has to be next to the program of the VMM: {e}. See \"UEFI \
                 variables\" in docs/launcher.md"
            )
        })?;
        processes::check(Program::Variables, identity, file.as_os_str())?;

        let store = &variables.store;
        let look = |user: u32| {
            Directory::of_user(store, user, "the user of tivisor-variables")
                // `tivisor-variables` would refuse it too, but only after the socket exists.
                .and_then(|directory| directory.check_private())
                .map_err(|e| {
                    format!(
                        "cannot use the UEFI variables in {store:?}: {e}. See \"UEFI variables\" in \
                         docs/launcher.md, and \"If the owner or the permissions of the store are \
                         wrong\" in docs/uefi-variables.md"
                    )
                })
        };
        match identity {
            // SAFETY: the call has no operands.
            Identity::Same => look(unsafe { libc::getuid() }),
            Identity::Separate { user, .. } => with_effective(*user, || look(user.uid)),
        }?;
        Ok(Self {
            arguments: variables,
            identity,
            file,
            share_network: arguments.share_network,
        })
    }

    /// Starts the process, and waits until it has become the program. So nothing that is opened later can
    /// stay open in it. `old_handler` is what SIGCHLD did before this process.
    ///
    /// Returns the child whenever there is one, and the connections for the VMM. The error is a message for
    /// the user.
    pub(crate) fn start(
        &self,
        old_handler: libc::sighandler_t,
    ) -> (Option<Child>, Result<Connections, String>) {
        let failed = |e: io::Error| format!("cannot start tivisor-variables: {e}");
        let files = connections().and_then(|ends| Ok((ends, pipe()?)));
        let ((own, other), [result, sender]) = match files {
            Ok(files) => files,
            Err(e) => return (None, Err(failed(e))),
        };
        #[expect(clippy::disallowed_methods, reason = "it ends with the VMM")]
        // SAFETY: this process has one thread, so the child can do everything.
        let child = match check(unsafe { libc::fork() }) {
            Ok(0) => {
                // `execve` closes them too. Until then, only the parent has the ends for the VMM.
                drop((own, result));
                let become_it = AssertUnwindSafe(|| self.become_it(&other, old_handler));
                // The usual message for a panic is already there.
                if let Ok(Err(e)) = catch_unwind(become_it) {
                    tell("error: ", e);
                }
                let _ = std::fs::File::from(sender).write_all(&[1]);
                // SAFETY: the call has no memory operand. Nothing of the parent is dropped here.
                unsafe { libc::_exit(1) }
            }
            Ok(child) => Child(child as libc::pid_t),
            Err(e) => return (None, Err(failed(e))),
        };
        drop((other, sender));
        (Some(child), has_started(&result).map(|()| own))
    }

    /// What the child does. It returns only without the program.
    fn become_it(
        &self,
        connections: &Connections,
        old_handler: libc::sighandler_t,
    ) -> Result<Infallible, String> {
        handle_ends(old_handler)?;
        if !self.share_network {
            privileges::leave_network(Program::Variables)?;
        }
        // It keeps no other directory in use, and all paths are absolute.
        // SAFETY: the path ends with a zero.
        check(unsafe { libc::chdir(c"/".as_ptr()) })
            .map_err(|e| format!("cannot change the directory: {e}"))?;
        privileges::limit_memory(VARIABLES_MEMORY)?;
        privileges::become_user(Program::Variables, self.identity)?;
        let Connections { variables, control } = connections;
        let mut program: Vec<OsString> = vec![self.file.clone().into(), "keep".into()];
        program.push(self.arguments.store.clone().into());
        program.extend(self.arguments.flags.iter().map(OsString::from));
        for (option, connection) in [("--fd", variables), ("--control-fd", control)] {
            privileges::keep_open(connection)?;
            program.push(option.into());
            program.push(connection.as_raw_fd().to_string().into());
        }
        Err(execute(&program, &[]))
    }
}

/// The ends for the VMM, and those for `keep`.
fn connections() -> io::Result<(Connections, Connections)> {
    let (variables, other_variables) = restart::connection()?;
    let [control, other_control] = control_connection()?;
    let own = Connections { variables, control };
    let other = Connections {
        variables: other_variables,
        control: other_control,
    };
    Ok((own, other))
}

/// Two ends for whole messages. Not [`restart::connection`]: its ends refuse descriptors where the kernel can
/// do that, but this one exists to send the VMM a new connection for the variables.
fn control_connection() -> io::Result<[OwnedFd; 2]> {
    let kind = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC;
    let mut ends = [-1; 2];
    // SAFETY: the kernel writes two numbers.
    check(unsafe { libc::socketpair(libc::AF_UNIX, kind, 0, ends.as_mut_ptr()) })?;
    // SAFETY: both were just created and have no other owner.
    Ok(ends.map(|end| unsafe { OwnedFd::from_raw_fd(end) }))
}

/// The end for reading, and that for writing.
fn pipe() -> io::Result<[OwnedFd; 2]> {
    let mut ends = [-1; 2];
    // SAFETY: the kernel writes two numbers.
    check(unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC) })?;
    // SAFETY: both were just created and have no other owner.
    Ok(ends.map(|end| unsafe { OwnedFd::from_raw_fd(end) }))
}

/// Waits until the child has become the program, which closes the pipe, or has said that it cannot. It
/// also closes the pipe if somebody has killed it. Then the VMM finds nobody at the connection, and ends.
fn has_started(result: &OwnedFd) -> Result<(), String> {
    let end = Instant::now() + START_LIMIT;
    let mut event = libc::pollfd {
        fd: result.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let failed =
        |e: io::Error| format!("cannot find out whether tivisor-variables has started: {e}");
    loop {
        // One more, so that this never waits for less than the limit.
        let left = end.saturating_duration_since(Instant::now()).as_millis() + 1;
        // SAFETY: the structure is valid for the call.
        match check(unsafe { libc::poll(&raw mut event, 1, left as libc::c_int) }) {
            Ok(0) => {
                return Err(format!(
                    "tivisor-variables did not start within {} seconds",
                    START_LIMIT.as_secs()
                ));
            }
            Ok(_) => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(failed(e)),
        }
    }
    let mut byte = 0_u8;
    // SAFETY: the kernel writes at most one byte.
    let len = check(unsafe { libc::read(result.as_raw_fd(), (&raw mut byte).cast(), 1) } as i64);
    match len.map_err(failed)? {
        0 => Ok(()),
        _ => Err("tivisor-variables was not started".into()),
    }
}

impl Child {
    /// Waits for the end, after the connections and everything else were closed. Returns what this process can
    /// say about its own failure then.
    ///
    /// The child of `keep` is not one of this process, so only the exit code of `keep` tells whether that has
    /// ended too (9.3).
    pub(crate) fn end(self, problem: String) -> Failure {
        // It may have been set back for the VMM. An error only means that the next step may find no child.
        let _ = handle_ends(libc::SIG_DFL);
        let why = match wait(self.0, END_LIMIT) {
            Ok(Some(status)) if libc::WIFEXITED(status) => match libc::WEXITSTATUS(status) {
                // After these, `keep` has seen the end of its child, or never had one.
                0..=2 => return Failure::Other(problem),
                code => format!("tivisor-variables has ended with the exit code {code}"),
            },
            Ok(Some(status)) => format!(
                "tivisor-variables was ended by the signal {}",
                libc::WTERMSIG(status)
            ),
            Ok(None) => {
                let limit = END_LIMIT.as_secs();
                let why = format!("tivisor-variables did not end within {limit} seconds");
                return Failure::Left(format!("{problem}. {}", is_left(self.0, &why)));
            }
            // Also if the kernel has forgotten it, because whoever has started this process ignores SIGCHLD.
            Err(e) => format!("it is not known how tivisor-variables has ended: {e}"),
        };
        Failure::Left(format!(
            "{problem}. A process with the UEFI variables may still exist: {why}"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn option(connection: &OwnedFd, option: libc::c_int) -> io::Result<libc::c_int> {
        let mut value: libc::c_int = -1;
        let mut len = size_of_val(&value) as libc::socklen_t;
        // SAFETY: the kernel writes at most `len` bytes to `value`.
        let result = unsafe {
            libc::getsockopt(
                connection.as_raw_fd(),
                libc::SOL_SOCKET,
                option,
                (&raw mut value).cast(),
                &raw mut len,
            )
        };
        check(result).map(|_| value)
    }

    /// `keep` has to be able to send a new connection to the VMM, and the connection for the variables must
    /// not pass any.
    #[test]
    fn only_the_control_connection_passes_descriptors() {
        const SO_PASSRIGHTS: libc::c_int = 83;
        let (own, other) = connections().unwrap();
        for ends in [&own, &other] {
            for connection in [&ends.variables, &ends.control] {
                let kind = option(connection, libc::SO_TYPE).unwrap();
                assert_eq!(kind, libc::SOCK_SEQPACKET);
            }
            match option(&ends.control, SO_PASSRIGHTS) {
                Ok(passes) => {
                    assert_eq!(passes, 1);
                    assert_eq!(option(&ends.variables, SO_PASSRIGHTS).unwrap(), 0);
                }
                Err(_) => println!("NOT TESTED: this kernel has no SO_PASSRIGHTS"),
            }
        }
    }

    /// Nobody knows then whether `keep` has seen the end of its child.
    #[test]
    fn an_unknown_end_is_not_the_end_of_everything() {
        // No process can have this number.
        let Failure::Left(message) = Child(libc::pid_t::MAX).end("the problem".into()) else {
            panic!("it was taken for an end");
        };
        assert!(
            message.contains("it is not known how tivisor-variables has ended"),
            "{message}"
        );
    }
}
