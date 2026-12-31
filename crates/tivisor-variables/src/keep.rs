//! The parent of `serve`, which can start it again after a failure (05-isolation/03-launcher.md, 6).
//!
//! It has one thread, and it reads neither the files of the store nor the requests about variables. So a
//! new child, which begins with a copy of its memory, cannot have anything of an earlier one, and it is as
//! after the start of the program. The only thing that comes from the VMM is a packet with fixed content.
//!
//! **Two processes never use the store at the same time.** There is a new child only after the kernel has
//! said that the last one has ended. A signal, the lock or a closed connection do not show that.

use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::time::{Duration, Instant};
use std::{io, mem};

use tivisor_common::process::close_descriptors_except;
use tivisor_common::seccomp::{Allowed, Argument};
use tivisor_common::variables::restart::{self, Answer, Restart, RestartServer};
use tivisor_common::variables::{Fault, Server};

use crate::arguments::Start;
use crate::log::Log;
use crate::process::{self, Restrictions, allowed_to_serve, check, take, watch_children};
use crate::program::{DEFECT, exit_code};
use crate::rate::Rate;
use crate::serve::{End, Store, serve};
use crate::store::Directory;

/// After the host could not wait. It is tried again.
const PAUSE: Duration = Duration::from_millis(100);

/// How long it waits, and how often it starts `serve` again. Only tests use other ones.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    /// Until `serve` has ended after it was killed.
    pub(crate) killed: Duration,
    /// Until `serve` ends by itself after the VMM has ended.
    pub(crate) alone: Duration,
    /// How often it starts again without waiting, and how long it waits after that.
    pub(crate) rate: Rate,
    /// How often it starts again at all. After each failure, somebody who tries to take `serve` over
    /// finds the same places in its memory.
    pub(crate) total: u32,
}

impl Limits {
    pub(crate) fn usual() -> Self {
        Self {
            killed: Duration::from_secs(10),
            alone: Duration::from_secs(30),
            rate: Rate::new(8, Duration::from_secs(10)),
            total: 100,
        }
    }
}

/// What a child does with its connection. Only tests use something else than [`serve`].
pub(crate) type Body = fn(&mut Server, Store, Rate, &mut Log) -> End;

/// How a child has ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ended {
    Code(i32),
    Signal(i32),
}

/// What `serve` has to be told, besides its connection.
#[derive(Debug, Clone, Copy)]
struct Beginning {
    start: Start,
    rate: Rate,
}

/// Starts `serve` with the first connection, and again whenever the VMM asks for it.
pub(crate) fn keep(
    path: &Path,
    connection: RawFd,
    control: RawFd,
    start: Start,
    log: &mut Log,
) -> End {
    keep_with(
        path,
        [connection, control],
        start,
        Limits::usual(),
        serve,
        log,
    )
}

pub(crate) fn keep_with(
    path: &Path,
    given: [RawFd; 2],
    start: Start,
    limits: Limits,
    body: Body,
    log: &mut Log,
) -> End {
    match Keeper::new(path, given, start, limits, body, log) {
        Ok((mut keeper, connection)) => keeper.run(connection, start, log),
        Err(text) => End::NotActivated(text),
    }
}

/// The list has to be the larger one, because a child keeps it besides its own.
pub(crate) fn allowed_to_keep(
    directory: &Directory,
    control: &RestartServer,
    children: &OwnedFd,
) -> Allowed {
    let mut allowed = allowed_to_serve(directory);
    // `wait` always has two entries. Without a connection to the VMM, one of them is empty.
    allowed.add(libc::SYS_poll, [Argument::LongIs(1, 2)]);
    allowed.add_for_file(libc::SYS_read, children.as_raw_fd());
    if let Some(control) = control.descriptor() {
        restart::add_server_calls(&mut allowed, control);
    }

    // Another process, but no thread and no namespace.
    const NO_PROCESS: libc::c_int = libc::CLONE_VM
        | libc::CLONE_FS
        | libc::CLONE_FILES
        | libc::CLONE_SIGHAND
        | libc::CLONE_PTRACE
        | libc::CLONE_VFORK
        | libc::CLONE_PARENT
        | libc::CLONE_THREAD
        | libc::CLONE_UNTRACED
        | libc::CLONE_NEWNS
        | libc::CLONE_NEWCGROUP
        | libc::CLONE_NEWUTS
        | libc::CLONE_NEWIPC
        | libc::CLONE_NEWUSER
        | libc::CLONE_NEWPID
        | libc::CLONE_NEWNET;
    allowed.add(
        libc::SYS_clone,
        [Argument::LongWithout(0, NO_PROCESS as u32)],
    );
    allowed.add(libc::SYS_waitid, [Argument::Is(0, libc::P_PID)]);
    allowed.add(libc::SYS_kill, [Argument::Is(1, libc::SIGKILL as u32)]);
    // `libc::abort` in a child, whose number the common part does not know.
    allowed.add(libc::SYS_tgkill, [Argument::Is(2, libc::SIGABRT as u32)]);
    allowed.add(
        libc::SYS_socketpair,
        [Argument::Is(0, libc::AF_UNIX as u32)],
    );

    // What a child does until it has its own list.
    for call in [
        libc::SYS_close_range,
        libc::SYS_getsockopt,
        libc::SYS_setsockopt,
        libc::SYS_getpeername,
        libc::SYS_capset,
        libc::SYS_landlock_create_ruleset,
        libc::SYS_landlock_add_rule,
        libc::SYS_landlock_restrict_self,
        libc::SYS_seccomp,
    ] {
        allowed.add(call, []);
    }
    allowed.add(
        libc::SYS_prctl,
        [Argument::Is(0, libc::PR_SET_NO_NEW_PRIVS as u32)],
    );
    allowed
}

/// Why there are no more requests.
enum Stop {
    /// `serve` has finished.
    Finished,
    Fault(Fault),
}

impl From<Fault> for Stop {
    fn from(fault: Fault) -> Self {
        Self::Fault(fault)
    }
}

struct Keeper<'a> {
    /// For messages.
    path: &'a Path,
    /// Shared with every child, and with it the lock. Only a child takes it out.
    directory: Option<Directory>,
    control: RestartServer,
    /// Readable after a child has ended.
    children: OwnedFd,
    /// The child that was not seen to end yet.
    child: Option<libc::pid_t>,
    last: Option<Ended>,
    limits: Limits,
    was_restarted: bool,
    /// How many restarts can follow.
    left: u32,
    body: Body,
}

impl<'a> Keeper<'a> {
    /// Everything that needs more than the restrictions allow.
    fn new(
        path: &'a Path,
        given: [RawFd; 2],
        start: Start,
        limits: Limits,
        body: Body,
        log: &mut Log,
    ) -> Result<(Self, OwnedFd), String> {
        let [connection, control] = given;
        let given = [take(connection)?, take(control)?];
        process::prepare(&given)?;
        let [connection, control] = given;
        let children =
            watch_children().map_err(|e| format!("cannot wait for other processes: {e}"))?;
        let mut directory = process::open_directory(path, start)?;
        directory.share_lock();
        let control = RestartServer::new(control)
            .map_err(|e| format!("cannot use the connection for restarts: {e}"))?;
        process::warn_about(&connection, log);
        let calls = allowed_to_keep(&directory, &control, &children);
        Restrictions::new(&directory, calls)?.apply()?;
        let keeper = Self {
            path,
            directory: Some(directory),
            control,
            children,
            child: None,
            last: None,
            limits,
            was_restarted: false,
            left: limits.total,
            body,
        };
        Ok((keeper, connection))
    }

    fn run(&mut self, connection: OwnedFd, start: Start, log: &mut Log) -> End {
        let beginning = Beginning {
            start,
            rate: Rate::default(),
        };
        if let Err(e) = self.start(connection, beginning) {
            return End::NotActivated(format!("cannot create a process: {e}"));
        }
        loop {
            match self.step(log) {
                Ok(()) => {}
                Err(Stop::Finished) => return End::Finished,
                Err(Stop::Fault(fault)) => {
                    // The usual end.
                    if fault != Fault::Closed {
                        log.write(format_args!(
                            "the connection for restarts has ended: {fault}"
                        ));
                    }
                    return self.end();
                }
            }
        }
    }

    fn step(&mut self, log: &mut Log) -> Result<(), Stop> {
        if self.child_has_ended() {
            self.check_last(log)?;
        }
        match self.control.is_asked()? {
            true => self.restart(log),
            false => {
                self.wait(Some(libc::POLLIN), None);
                Ok(())
            }
        }
    }

    /// After a child has ended.
    fn check_last(&self, log: &mut Log) -> Result<(), Stop> {
        match self.last {
            // The VMM has the last answer already, and needs no other child.
            Some(Ended::Code(0)) => Err(Stop::Finished),
            // Before an exit code, it has written the reason itself.
            Some(Ended::Signal(signal)) => {
                log.write(format_args!(
                    "the process with the UEFI variables has ended because of the signal {signal}"
                ));
                Ok(())
            }
            Some(Ended::Code(_)) | None => Ok(()),
        }
    }

    fn restart(&mut self, log: &mut Log) -> Result<(), Stop> {
        if self.left == 0 {
            return self.answer(Restart::NoneLeft);
        }
        // Also if it fails.
        self.left -= 1;
        if self.child.is_some() {
            if !self.kill() {
                log.write("it is not known whether the process with the UEFI variables has ended");
                return self.answer(Restart::NotEnded);
            }
            // It may have ended by itself just before.
            if self.last != Some(Ended::Signal(libc::SIGKILL)) {
                self.check_last(log)?;
            }
        }

        let wait = self.limits.rate.add(Instant::now());
        let end = Instant::now() + wait;
        while Instant::now() < end {
            // Only the end of the connection. Another request would be an error, and `answer` finds it.
            if self.wait(Some(0), Some(end)) {
                return Err(Fault::Closed.into());
            }
        }

        let started = restart::connection().and_then(|(own, other)| {
            let beginning = Beginning {
                // Saved variables can replace all others only at the first start.
                start: Start::Usual,
                rate: Rate::default().used_up(Instant::now()),
            };
            self.was_restarted = true;
            self.start(own, beginning).map(|()| other)
        });
        match started {
            Ok(connection) => {
                log.write(format_args!(
                    "the process with the UEFI variables was started again. {} restarts are left",
                    self.left
                ));
                self.answer(Restart::Started(connection))
            }
            Err(e) => {
                log.write(format_args!("cannot create a process: {e}"));
                self.answer(Restart::NotStarted)
            }
        }
    }

    fn answer(&mut self, result: Restart) -> Result<(), Stop> {
        let left = self.left;
        Ok(self.control.answer(Answer { result, left })?)
    }

    /// Creates the child. It never returns here.
    fn start(&mut self, connection: OwnedFd, beginning: Beginning) -> io::Result<()> {
        debug_assert!(self.child.is_none());
        #[expect(
            clippy::disallowed_methods,
            reason = "this is the parent of `serve`, and has only one thread"
        )]
        // SAFETY: there is no other thread, so the child can do whatever this process can do.
        let child = check(unsafe { libc::fork() })?;
        if child == 0 {
            self.become_child(connection, beginning)
        }
        self.child = Some(child);
        Ok(())
    }

    /// The child has copies of everything here. It never drops them, because it ends without that.
    fn become_child(&mut self, connection: OwnedFd, beginning: Beginning) -> ! {
        let mut log = Log::for_store(self.path);
        let (body, directory) = (self.body, self.directory.take());
        // Both stay here, also after a failure: the VMM may ask for another process as soon as it notices
        // the end of the connection. That ends this one, so the reason has to be written before.
        let mut connection = Some(connection);
        let mut server = None;
        let run = || -> Result<End, String> {
            let directory = directory.expect("the parent keeps it");
            // There was no `exec`. If the child kept another end of a connection, nobody would notice
            // the end of the process that has it.
            let number = connection.as_ref().expect("nobody has it yet").as_raw_fd();
            close_descriptors_except(&[directory.descriptor(), number])
                .map_err(|e| format!("cannot close the files of the parent: {e}"))?;
            // The list of the parent has to allow all of this.
            let (restrictions, store) = process::restricted_store(directory, beginning.start)?;
            let socket = connection.take().expect("nobody has it yet");
            let server = server.insert(process::server(socket, beginning.start)?);
            restrictions.apply()?;
            Ok(body(server, store, beginning.rate, &mut log))
        };
        let end = match catch_unwind(AssertUnwindSafe(run)) {
            Ok(end) => end.unwrap_or_else(End::NotActivated),
            Err(_) => End::Lost(DEFECT.into()),
        };
        if let End::NotActivated(text) | End::Lost(text) = &end {
            log.reason(text);
        }
        // SAFETY: the call has no memory operand.
        unsafe { libc::_exit(exit_code(&end).into()) }
    }

    /// Whether the child has ended since the last time. This is the only proof of that.
    fn child_has_ended(&mut self) -> bool {
        let Some(child) = self.child else {
            return false;
        };
        // SAFETY: all fields can be zero.
        let mut info: libc::siginfo_t = unsafe { mem::zeroed() };
        let flags = libc::WEXITED | libc::WNOHANG;
        // SAFETY: the kernel only writes to the structure.
        let result =
            check(unsafe { libc::waitid(libc::P_PID, child as libc::id_t, &raw mut info, flags) });
        // After an error, nothing is known. Without a child that has ended, the number stays 0.
        // SAFETY: the kernel has filled these fields, or they are still 0.
        if result.is_err() || unsafe { info.si_pid() } != child {
            return false;
        }
        // SAFETY: as above.
        let status = unsafe { info.si_status() };
        self.child = None;
        self.last = Some(match info.si_code {
            libc::CLD_EXITED => Ended::Code(status),
            _ => Ended::Signal(status),
        });
        true
    }

    /// Returns whether the child has ended.
    fn kill(&mut self) -> bool {
        let Some(child) = self.child else {
            return true;
        };
        // An error does not matter, because only the end counts.
        // SAFETY: the call has no memory operand. Nobody has waited for the child yet, so its number
        // cannot belong to another process.
        unsafe { libc::kill(child, libc::SIGKILL) };
        self.wait_for_child(self.limits.killed)
    }

    fn wait_for_child(&mut self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        loop {
            if self.child.is_none() || self.child_has_ended() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            self.wait(None, Some(deadline));
        }
    }

    /// The VMM has ended, or does something that nobody can understand.
    fn end(&mut self) -> End {
        self.control.close();
        // The child notices the end of the VMM too, and may still write something.
        let has_ended = self.wait_for_child(self.limits.alone);
        if !has_ended && !self.kill() {
            let id = self.child.unwrap_or_default();
            return End::Lost(format!(
                "it is not known whether the process {id} has ended. It may still use the UEFI variables"
            ));
        }
        match self.last {
            Some(Ended::Code(0)) => End::Finished,
            _ if !has_ended => {
                End::Lost("the process did not end by itself, and was killed".into())
            }
            Some(Ended::Signal(signal)) => End::Lost(format!(
                "the process has ended because of the signal {signal}"
            )),
            // The child has written the reason.
            Some(Ended::Code(1)) if !self.was_restarted => End::NotActivated(String::new()),
            _ => End::Lost(String::new()),
        }
    }

    /// Waits until a child has ended. With `events`, also until one of them happens at the connection to
    /// the VMM, or until its end, and returns whether that is so. It can return earlier.
    fn wait(&self, events: Option<libc::c_short>, deadline: Option<Instant>) -> bool {
        let entry = |fd, events| libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        // The kernel ignores negative numbers.
        let control = self.control.descriptor().filter(|_| events.is_some());
        let mut entries = [
            entry(self.children.as_raw_fd(), libc::POLLIN),
            entry(control.unwrap_or(-1), events.unwrap_or(0)),
        ];
        let timeout = deadline.map_or(-1, |deadline| {
            let left = deadline.saturating_duration_since(Instant::now());
            libc::c_int::try_from(left.as_millis() + 1).unwrap_or(libc::c_int::MAX)
        });
        // SAFETY: the entries are valid for the call.
        let result = check(unsafe { libc::poll(entries.as_mut_ptr(), 2, timeout) });
        if result.is_err() {
            // Whoever calls this tries again, but not as often as possible.
            std::thread::sleep(PAUSE);
            return false;
        }
        if entries[0].revents != 0 {
            self.forget_signal();
        }
        entries[1].revents != 0
    }

    /// Otherwise [`Self::wait`] would return at once from now on. The child is looked at after this, so
    /// no end is missed.
    fn forget_signal(&self) {
        let mut info = mem::MaybeUninit::<libc::signalfd_siginfo>::uninit();
        // SAFETY: the kernel writes at most this number of bytes, and nobody reads them.
        unsafe {
            libc::read(
                self.children.as_raw_fd(),
                info.as_mut_ptr().cast(),
                size_of_val(&info),
            )
        };
    }
}
