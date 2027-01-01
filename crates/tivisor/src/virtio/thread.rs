//! The thread that processes the queues of one device (D-35).

use std::fmt;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, Ordering},
};
#[cfg(test)]
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

use crate::device_files::DeviceFile;
use crate::seccomp::{self, Allowed, Argument};
use crate::vm::VmKeepAlive;

/// The system calls of the thread. The device is created on another thread. `vm` is missing only in
/// tests.
///
/// The numbers belong to these files as long as the thread exists, see [`Shared`].
fn allowed(epoll: RawFd, vm: Option<RawFd>) -> Allowed {
    let mut allowed = Allowed::common().always();
    allowed.add_for_file(libc::SYS_epoll_wait, epoll);
    add_messages(&mut allowed, vm);
    allowed
}

/// The same for a device with a tap.
fn allowed_for_nic(epoll: RawFd, tap: RawFd, vm: Option<RawFd>) -> Allowed {
    let mut allowed = allowed(epoll, vm);
    allowed.add_for_file(libc::SYS_readv, tap);
    allowed.add_for_file(libc::SYS_writev, tap);
    allowed
}

/// Allows the interrupts of the device, and no other operation of the VM.
fn add_messages(allowed: &mut Allowed, vm: Option<RawFd>) {
    /// `KVM_SIGNAL_MSI` in `linux/kvm.h`.
    const SEND_MESSAGE: libc::Ioctl =
        libc::_IOW::<kvm_bindings::kvm_msi>(kvm_bindings::KVMIO, 0xa5);
    if let Some(vm) = vm {
        let (vm, operation) = (vm as u32, SEND_MESSAGE as u32);
        let arguments = [Argument::Is(0, vm), Argument::Is(1, operation)];
        allowed.add(libc::SYS_ioctl, arguments);
    }
}

/// Asks the device thread to look at a device. Any number of signals can become one.
#[derive(Debug, Clone)]
pub(crate) struct Signal(Arc<OwnedFd>);

impl Signal {
    pub(crate) fn new() -> io::Result<Self> {
        // SAFETY: the call has no memory operand.
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` was just created and has no other owner.
        Ok(Self(Arc::new(unsafe { OwnedFd::from_raw_fd(fd) })))
    }

    /// Sends the signal. This does not block, and any thread can call it with any lock.
    pub(crate) fn send(&self) {
        let one = 1u64.to_ne_bytes();
        // This fails only if the counter is full, which needs almost 2^64 signals.
        // SAFETY: the buffer is valid for the given length.
        let _ = unsafe { libc::write(self.0.as_raw_fd(), one.as_ptr().cast(), one.len()) };
    }

    /// Signals from before this call are forgotten.
    pub(crate) fn clear(&self) {
        let mut count = [0; 8];
        // This fails only if there was no signal.
        // SAFETY: the buffer is valid for the given length.
        let _ = unsafe { libc::read(self.0.as_raw_fd(), count.as_mut_ptr().cast(), count.len()) };
    }

    /// For the kernel, which can send the signal by itself.
    pub(crate) fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

/// What the thread does for its device.
pub(super) trait Work: Send + Sync {
    /// Processes its queues for a limited time. Returns whether there is more to do.
    fn run(&self) -> bool;
}

/// Wakes the thread after each signal, and for its tap.
struct Events(OwnedFd);

impl Events {
    fn new(signal: &Signal, tap: Option<BorrowedFd<'_>>) -> io::Result<Self> {
        // SAFETY: the call has no memory operand.
        let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` was just created and has no other owner.
        let events = Self(unsafe { OwnedFd::from_raw_fd(fd) });
        // With `EPOLLET`, each signal is an event of its own, so nobody has to read it.
        events.watch(signal.as_fd(), libc::EPOLLIN | libc::EPOLLET)?;
        if let Some(tap) = tap {
            // Without it, frames that have to wait in the tap would keep the thread busy.
            let kinds = libc::EPOLLIN | libc::EPOLLOUT | libc::EPOLLET;
            events.watch(tap, kinds)?;
        }
        Ok(events)
    }

    fn watch(&self, file: BorrowedFd<'_>, kinds: libc::c_int) -> io::Result<()> {
        let mut event = libc::epoll_event {
            events: kinds as u32,
            u64: 0,
        };
        let (epoll, file) = (self.0.as_raw_fd(), file.as_raw_fd());
        // SAFETY: both descriptors are open, and the kernel only reads `event`.
        if unsafe { libc::epoll_ctl(epoll, libc::EPOLL_CTL_ADD, file, &mut event) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Waits for something that has happened since the last call. This can also return earlier,
    /// after a signal of the process.
    fn wait(&self) {
        // The device looks at everything each time, so it does not matter what has happened.
        let mut events = [libc::epoll_event { events: 0, u64: 0 }; 2];
        let count = events.len() as libc::c_int;
        // SAFETY: the buffer is valid for the given number of events.
        unsafe { libc::epoll_wait(self.0.as_raw_fd(), events.as_mut_ptr(), count, -1) };
    }
}

/// What the thread uses.
///
/// Its list of system calls has the numbers of these files. So nobody may close one of them before
/// the thread has ended, because another file could get its number. [`DeviceThread`] keeps this
/// until then.
struct Shared {
    /// Before the device, because fields are dropped in this order. Whoever waits for the end of
    /// the VM looks for the RAM, which the device keeps, and may then use the tap again (D-37).
    tap: Option<Arc<DeviceFile>>,
    device: Arc<dyn Work>,
    events: Events,
    signal: Signal,
    vm: Option<VmKeepAlive>,
    /// The thread has to end.
    closing: AtomicBool,
    /// Until then, the thread leaves the device to another one ([`DeviceThread::without_tap`]).
    has_started: AtomicBool,
    /// See [`DeviceThread::block_for_test`].
    #[cfg(test)]
    turn: Mutex<bool>,
    /// The host has no thread for [`DeviceThread::without_tap`].
    #[cfg(test)]
    is_last: AtomicBool,
}

impl Shared {
    fn run(&self) {
        let mut has_more = false;
        while !self.closing.load(Ordering::Acquire) {
            if !has_more {
                // Signals during the work count for the next time.
                self.events.wait();
            }
            if !self.has_started.load(Ordering::Acquire) {
                // Another signal comes with the start.
                continue;
            }
            #[cfg(test)]
            let _turn = loop {
                let is_blocked = self.turn();
                if !*is_blocked {
                    break is_blocked;
                }
                drop(is_blocked);
                std::thread::sleep(std::time::Duration::from_millis(1));
            };
            has_more = self.device.run();
        }
    }

    #[cfg(test)]
    fn turn(&self) -> MutexGuard<'_, bool> {
        self.turn.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Processes the queues of one device, on a thread of its own. Another device cannot delay it.
///
/// The thread ends when this is dropped. This does not wait for the I/O that the kernel still works
/// on (D-37).
///
/// The guest can keep this thread busy all the time. It should therefore have the same limit
/// for CPU time as the vCPUs (D-35).
pub(super) struct DeviceThread {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl fmt::Debug for DeviceThread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceThread").finish_non_exhaustive()
    }
}

impl DeviceThread {
    /// Runs the device each time the signal is sent, and when its tap gets frames or room for them.
    /// The device has to use the tap each time until there is nothing or no room left, or until it
    /// knows that a signal comes later.
    ///
    /// The thread may only send interrupts of `vm`, and use no file except these.
    pub(super) fn start(
        device: Arc<dyn Work>,
        signal: Signal,
        tap: Option<Arc<DeviceFile>>,
        vm: Option<VmKeepAlive>,
    ) -> io::Result<Self> {
        Self::create(device, signal, tap, vm, true)
    }

    /// Another thread for the same device, which may not use the tap. It does nothing until
    /// [`Starter::send`]. Call that only when this one has ended, because only one of them may work.
    pub(super) fn without_tap(&self) -> io::Result<Self> {
        #[cfg(test)]
        if self.shared.is_last.load(Ordering::SeqCst) {
            return Err(io::Error::from_raw_os_error(libc::EAGAIN));
        }
        let Shared {
            device, signal, vm, ..
        } = &*self.shared;
        Self::create(Arc::clone(device), signal.clone(), None, vm.clone(), false)
    }

    pub(super) fn starter(&self) -> Starter {
        Starter(Arc::downgrade(&self.shared))
    }

    /// Lets the thread end, without waiting for that as the drop does.
    pub(super) fn ask_to_end(&self) {
        self.shared.closing.store(true, Ordering::Release);
        self.shared.signal.send();
    }

    fn create(
        device: Arc<dyn Work>,
        signal: Signal,
        tap: Option<Arc<DeviceFile>>,
        vm: Option<VmKeepAlive>,
        has_started: bool,
    ) -> io::Result<Self> {
        let shared = Arc::new(Shared {
            events: Events::new(&signal, tap.as_ref().map(|tap| tap.as_fd()))?,
            tap,
            device,
            signal,
            vm,
            closing: AtomicBool::new(false),
            has_started: AtomicBool::new(has_started),
            #[cfg(test)]
            turn: Mutex::default(),
            #[cfg(test)]
            is_last: AtomicBool::new(false),
        });
        let for_thread = Arc::clone(&shared);
        let run = move || for_thread.run();
        let epoll = shared.events.0.as_raw_fd();
        let vm = shared.vm.as_ref().map(|vm| vm.fd().as_raw_fd());
        let thread = match &shared.tap {
            None => seccomp::spawn("virtio", allowed(epoll, vm), run)?,
            Some(tap) => {
                let tap = tap.as_raw_fd();
                seccomp::spawn("virtio-nic", allowed_for_nic(epoll, tap, vm), run)?
            }
        };
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    #[cfg(test)]
    pub(super) fn refuse_next_for_test(&self, refuses: bool) {
        self.shared.is_last.store(refuses, Ordering::SeqCst);
    }

    /// While the result exists, the thread does nothing for its device.
    #[cfg(test)]
    pub(super) fn block_for_test(&self) -> impl Drop + use<> {
        struct Blocked(Arc<Shared>);
        impl Drop for Blocked {
            fn drop(&mut self) {
                *self.0.turn() = false;
            }
        }
        *self.shared.turn() = true;
        Blocked(Arc::clone(&self.shared))
    }
}

/// Starts the thread that comes after another one ([`DeviceThread::without_tap`]). This does not keep the
/// device, whose VM can end before that.
pub(super) struct Starter(Weak<Shared>);

impl Starter {
    pub(super) fn send(&self) {
        if let Some(shared) = self.0.upgrade() {
            shared.has_started.store(true, Ordering::Release);
            // The signals until now were lost.
            shared.signal.send();
        }
    }
}

impl Drop for DeviceThread {
    fn drop(&mut self) {
        self.ask_to_end();
        if let Some(thread) = self.thread.take() {
            // The turn of a device has a limit, so this does not take long.
            // A panic was already reported by the panic hook.
            let _ = thread.join();
        }
        // Only now may the files be closed, see `Shared`.
    }
}

#[cfg(test)]
mod tests;
