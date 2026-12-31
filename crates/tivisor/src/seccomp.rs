//! Threads that may only make a few system calls (D-35).
//!
//! This is for the library itself and for the command `tivisor`. It is not a part of the interface
//! for other programs and can change at any time.
//!
//! Each thread needs few of them. If the guest finds a bug that lets it take over a thread, this
//! keeps it from most of the kernel. It is not a border, because the thread shares the memory of
//! the whole process.
//!
//! TiVisor creates all of its threads with [`spawn`], [`start`] or `with_helpers`, so that none can
//! be without a list (D-41). Clippy refuses the functions of the standard library for that.
//!
//! The whole process also has a list, and other restrictions, see [`crate::isolation`].
//!
//! How a list becomes a filter for the kernel is in [`tivisor_common::seccomp`]. The file
//! `tests/common/lists.txt` shows the list of each thread.

use std::io;
use std::ops::{Deref, DerefMut};
use std::panic;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use tivisor_common::seccomp;
pub use tivisor_common::seccomp::{Argument, SIGNAL_LEN};

use crate::isolation;

/// The system calls that a thread of TiVisor may make.
///
/// The rules are those of [`seccomp::Allowed`]. This adds what only a VMM needs.
#[derive(Debug, Clone)]
pub struct Allowed {
    calls: seccomp::Allowed,
    /// See [`Self::always`].
    is_optional: bool,
}

impl Deref for Allowed {
    type Target = seccomp::Allowed;

    fn deref(&self) -> &seccomp::Allowed {
        &self.calls
    }
}

impl DerefMut for Allowed {
    fn deref_mut(&mut self) -> &mut seccomp::Allowed {
        &mut self.calls
    }
}

impl Allowed {
    /// What all threads need.
    pub fn common() -> Self {
        Self {
            calls: seccomp::Allowed::common(),
            is_optional: true,
        }
    }

    /// The thread also gets the list if the user turns the isolation off. This is for those that
    /// handle data of the guest or of a client, and had a list before the whole process did.
    pub fn always(mut self) -> Self {
        self.is_optional = false;
        self
    }

    /// Whether the thread has no list if the user turns the isolation off.
    pub(crate) fn is_optional(&self) -> bool {
        self.is_optional
    }

    /// Also allows what sends an interrupt of the IOAPIC. If the guest has changed the route since
    /// the last one, the thread that sends the next one has to tell KVM.
    pub(crate) fn add_interrupts(&mut self) {
        /// `KVM_SIGNAL_MSI` in `linux/kvm.h`.
        const SEND_MESSAGE: libc::Ioctl =
            libc::_IOW::<kvm_bindings::kvm_msi>(kvm_bindings::KVMIO, 0xa5);
        /// `KVM_SET_GSI_ROUTING`.
        const SET_ROUTES: libc::Ioctl =
            libc::_IOW::<kvm_bindings::kvm_irq_routing>(kvm_bindings::KVMIO, 0x6a);
        self.add_operation(SEND_MESSAGE);
        self.add_operation(SET_ROUTES);
    }

    /// Also allows what creates threads, which then restrict themselves further.
    pub(crate) fn add_threads(&mut self) {
        /// What the C library gives to `clone` for a thread. The first ones are necessary, the others
        /// depend on the version. Without these, there are no namespaces and no processes.
        const THREAD: u32 = (libc::CLONE_VM
            | libc::CLONE_FS
            | libc::CLONE_FILES
            | libc::CLONE_SIGHAND
            | libc::CLONE_THREAD
            | libc::CLONE_SYSVSEM
            | libc::CLONE_SETTLS
            | libc::CLONE_PARENT_SETTID
            | libc::CLONE_CHILD_CLEARTID
            | libc::CLONE_CHILD_SETTID
            | libc::CLONE_DETACHED) as u32;

        // The kernel refuses `CLONE_THREAD` without the other flags that a thread needs.
        self.add(
            libc::SYS_clone,
            [
                Argument::HasOneOf(0, libc::CLONE_THREAD as u32),
                Argument::LongWithout(0, !THREAD),
            ],
        );
        // Its flags are in the memory, where nothing can check them. The C library then uses `clone`.
        self.refuse(libc::SYS_clone3, libc::ENOSYS);
        let name = Argument::Is(0, libc::PR_SET_NAME as u32);
        self.add(libc::SYS_prctl, [name]);
        let no_new_privileges = Argument::Is(0, libc::PR_SET_NO_NEW_PRIVS as u32);
        self.add(libc::SYS_prctl, [no_new_privileges]);
        let filter = [
            Argument::Is(0, libc::SECCOMP_SET_MODE_FILTER),
            Argument::Is(1, 0),
        ];
        self.add(libc::SYS_seccomp, filter);
    }

    /// Also allows what stops a vCPU ([`crate::stop`]).
    pub(crate) fn add_stops(&mut self) {
        self.add_signal(libc::SIGUSR1);
    }

    /// Also allows what a [`MachineHandle`](crate::machine::MachineHandle) needs.
    pub fn add_machine_handle(&mut self) {
        self.add_stops();
        // The power button.
        self.add_interrupts();
    }

    /// Also allows what [`SerialInput::send`](crate::serial::SerialInput::send) needs.
    pub fn add_serial_input(&mut self) {
        self.add_interrupts();
    }
}

/// A thread that [`start`] has created. It may not be restricted yet.
#[derive(Debug)]
#[must_use = "nobody else notices if the thread cannot be restricted"]
pub struct Starting<T> {
    thread: JoinHandle<T>,
    result: mpsc::Receiver<io::Result<()>>,
}

impl<T> Starting<T> {
    /// Waits until the thread is restricted. Returns an error if the host does not support that.
    pub fn wait(self) -> io::Result<JoinHandle<T>> {
        match self.result.recv() {
            Ok(Ok(())) => Ok(self.thread),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(io::Error::other("a thread ended at its start")),
        }
    }
}

/// Creates a thread that calls `prepare`, and then can only make these system calls and calls
/// `run`. If it cannot be restricted, `run` is not called, and only [`Starting::wait`] tells it.
/// The other restrictions of the process are for the new thread too, see [`crate::isolation`].
///
/// `prepare` is for what the thread must not do later. It must not have anything to do with a
/// guest.
pub fn start<T: Send + 'static>(
    name: &str,
    allowed: Allowed,
    prepare: impl FnOnce() + Send + 'static,
    run: impl FnOnce() -> T + Send + 'static,
) -> io::Result<Starting<T>> {
    #[cfg(test)]
    tests::take_thread().map_err(|e| not_created(name, &e))?;
    let (sender, result) = mpsc::channel();
    let restrictions = isolation::for_new_thread(name, &allowed);
    #[expect(clippy::disallowed_methods, reason = "this is the replacement")]
    let thread = thread::Builder::new().name(name.into()).spawn(move || {
        prepare();
        let applied = restrictions.apply(&allowed);
        let is_applied = applied.is_ok();
        let _ = sender.send(applied);
        drop((sender, allowed, restrictions));
        if !is_applied {
            // There is no result. This ends the thread without a message.
            panic::resume_unwind(Box::new(()));
        }
        run()
    });
    let thread = thread.map_err(|e| not_created(name, &e))?;
    Ok(Starting { thread, result })
}

/// Describes why the host has refused a thread. It tells only `EAGAIN`, whatever is missing.
fn not_created(name: &str, error: &io::Error) -> io::Error {
    let mut text = format!("cannot create the thread `{name}`: {error}");
    if error.raw_os_error() == Some(libc::EAGAIN) {
        text += ". There are too many threads or there is too little memory. Look at the limits of the \
                 cgroup (`pids.max`, with systemd `TasksMax=`), of the user (`RLIMIT_NPROC`), of the \
                 host (`kernel.threads-max`, `kernel.pid_max`), and of the address space \
                 (`RLIMIT_AS`)";
    }
    io::Error::new(error.kind(), text)
}

/// Creates a thread that can only make these system calls. Returns an error if the host does not
/// support that.
pub fn spawn<T: Send + 'static>(
    name: &str,
    allowed: Allowed,
    run: impl FnOnce() -> T + Send + 'static,
) -> io::Result<JoinHandle<T>> {
    start(name, allowed, || {}, run)?.wait()
}

/// Runs `work` on this thread, and at the same time `help` on up to `count` new threads, which can
/// only make these system calls. Returns the results of both when all of them have ended.
///
/// There are fewer new threads, or none, if the process may not create so many, or if one cannot
/// be restricted. `work` therefore has to be able to do everything alone.
///
/// # Panics
///
/// If `help` panics, with the same content.
pub(crate) fn with_helpers<T, H: Send>(
    name: &str,
    allowed: &Allowed,
    count: usize,
    help: impl Fn() -> H + Sync,
    work: impl FnOnce() -> T,
) -> (T, Vec<H>) {
    let help = &help;
    #[expect(clippy::disallowed_methods, reason = "this is the replacement")]
    thread::scope(|scope| {
        let mut helpers = Vec::new();
        for _ in 0..count {
            #[cfg(test)]
            if tests::MOST_HELPERS.get() == helpers.len() {
                break;
            }
            let restrictions = isolation::for_new_thread(name, allowed);
            let thread = thread::Builder::new().name(name.into());
            let thread = thread.spawn_scoped(scope, move || {
                let applied = restrictions.apply(allowed);
                applied.ok().map(|()| help())
            });
            match thread {
                Ok(thread) => helpers.push(thread),
                Err(_) => break,
            }
        }
        #[cfg(test)]
        tests::HELPERS.set(helpers.len());
        let result = work();
        // The end of the scope would only wait for the functions, and not for the threads.
        let ended: Vec<_> = helpers.into_iter().map(|h| h.join()).collect();
        let helped = ended
            .into_iter()
            .filter_map(|ended| ended.unwrap_or_else(|payload| panic::resume_unwind(payload)));
        (result, helped.collect())
    })
}

#[cfg(test)]
pub(crate) mod tests;
