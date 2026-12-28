//! The thread that processes the queues of all devices (D-35).

use std::collections::BTreeSet;
use std::fmt;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

use super::Nic;
use crate::seccomp::{self, Allowed, Argument, SIGNAL_LEN};

/// The system calls of the thread. The devices are created on other threads. `taps` are the
/// descriptors of the network interfaces.
fn allowed(taps: impl IntoIterator<Item = RawFd>) -> Allowed {
    /// `KVM_SIGNAL_MSI` in `linux/kvm.h`.
    const SEND_MESSAGE: libc::Ioctl =
        libc::_IOW::<kvm_bindings::kvm_msi>(kvm_bindings::KVMIO, 0xa5);
    let mut allowed = Allowed::common().always();
    allowed.add(libc::SYS_epoll_wait, []);
    // Clears a signal.
    allowed.add(libc::SYS_read, [Argument::LongIs(2, SIGNAL_LEN)]);
    allowed.add(libc::SYS_ioctl, [Argument::Is(1, SEND_MESSAGE as u32)]);
    for tap in taps {
        allowed.add_for_file(libc::SYS_readv, tap);
        allowed.add_for_file(libc::SYS_writev, tap);
    }
    allowed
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
        // This fails only if the counter is full. Then the thread wakes up anyway.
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

/// What the thread does for a device.
pub(super) trait Work: Send + Sync {
    /// Processes its queues for a limited time. Returns whether there is more to do.
    fn run(&self) -> bool;
}

struct Shared {
    /// The files that the thread may read and write. They stay open as long as it exists, so
    /// that their numbers cannot become those of other files.
    ///
    /// Before the devices, because fields are dropped in this order. Whoever waits for the end of
    /// the VM looks for the RAM, which the devices keep, and may then use the files again (D-37).
    taps: Vec<Arc<OwnedFd>>,
    epoll: OwnedFd,
    /// A device is never removed, so its index identifies it.
    devices: Mutex<Vec<(Signal, Arc<dyn Work>)>>,
    /// The thread has to end.
    closing: AtomicBool,
    wake: Signal,
}

impl Shared {
    /// Identifies `wake` among the devices.
    const WAKE: u64 = u64::MAX;

    fn devices(&self) -> MutexGuard<'_, Vec<(Signal, Arc<dyn Work>)>> {
        self.devices.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs the device with this index each time one of the events occurs.
    fn watch(&self, file: BorrowedFd<'_>, events: libc::c_int, id: u64) -> io::Result<()> {
        let mut event = libc::epoll_event {
            events: events as u32,
            u64: id,
        };
        // SAFETY: both descriptors are open, and the kernel only reads `event`.
        let result = unsafe {
            libc::epoll_ctl(
                self.epoll.as_raw_fd(),
                libc::EPOLL_CTL_ADD,
                file.as_raw_fd(),
                &mut event,
            )
        };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Adds the devices with a signal to `ready`. Waits for one if there is nothing else to
    /// do.
    fn wait(&self, ready: &mut BTreeSet<usize>) {
        // The kernel reports the others in the next call.
        let mut events = [libc::epoll_event { events: 0, u64: 0 }; 32];
        let timeout = if ready.is_empty() { -1 } else { 0 };
        // SAFETY: the buffer is valid for the given number of events.
        let count = unsafe {
            libc::epoll_wait(
                self.epoll.as_raw_fd(),
                events.as_mut_ptr(),
                events.len() as libc::c_int,
                timeout,
            )
        };
        // The only error is an interruption by a signal of the process.
        for event in events.iter().take(count.max(0) as usize) {
            match event.u64 {
                Self::WAKE => self.wake.clear(),
                index => {
                    ready.insert(index as usize);
                }
            }
        }
    }

    fn run(&self) {
        let mut ready = BTreeSet::new();
        while !self.closing.load(Ordering::Acquire) {
            self.wait(&mut ready);
            for index in std::mem::take(&mut ready) {
                let device = self.devices().get(index).cloned();
                let Some((signal, device)) = device else {
                    continue;
                };
                // Before the work, so that a signal during the work counts.
                signal.clear();
                if device.run() {
                    ready.insert(index);
                }
            }
        }
    }
}

/// Processes the queues of all virtio devices of a VM, on a thread of its own.
///
/// The devices keep it. When the last one is dropped, the thread ends. This does not wait
/// for the I/O that the kernel still works on (D-37).
///
/// The guest can keep this thread busy all the time. It should therefore have the same limit
/// for CPU time as the vCPUs (D-35).
pub struct DeviceThread {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl fmt::Debug for DeviceThread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceThread").finish_non_exhaustive()
    }
}

impl DeviceThread {
    /// Starts a thread without devices. They cannot be network interfaces.
    pub fn new() -> io::Result<Arc<Self>> {
        Self::with_nics([])
    }

    /// Starts a thread without devices. Of all network interfaces, only these can be added
    /// later, because the thread may not read or write any other file.
    ///
    /// Fails if they do not have the same [`OffloadLimit`](super::OffloadLimit).
    pub fn with_nics<'a>(nics: impl IntoIterator<Item = &'a Nic>) -> io::Result<Arc<Self>> {
        let nics: Vec<_> = nics.into_iter().collect();
        if nics.windows(2).any(|pair| !pair[0].shares_limit(pair[1])) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the network interfaces of a VM must have the same limit for offloads",
            ));
        }
        // SAFETY: the call has no memory operand.
        let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let shared = Arc::new(Shared {
            // SAFETY: `fd` was just created and has no other owner.
            epoll: unsafe { OwnedFd::from_raw_fd(fd) },
            devices: Mutex::default(),
            closing: AtomicBool::new(false),
            wake: Signal::new()?,
            taps: nics.into_iter().map(|nic| Arc::clone(nic.file())).collect(),
        });
        shared.watch(shared.wake.as_fd(), libc::EPOLLIN, Shared::WAKE)?;
        let allowed = allowed(shared.taps.iter().map(|tap| tap.as_raw_fd()));
        let for_thread = Arc::clone(&shared);
        let thread = seccomp::spawn("virtio", allowed, move || for_thread.run())?;
        Ok(Arc::new(Self {
            shared,
            thread: Some(thread),
        }))
    }

    /// Creates a device with its signal, and runs it each time the signal is sent.
    pub(super) fn add<T: Work + 'static>(
        &self,
        create: impl FnOnce(Signal) -> io::Result<T>,
    ) -> io::Result<Arc<T>> {
        let signal = Signal::new()?;
        let device = Arc::new(create(signal.clone())?);
        let mut devices = self.shared.devices();
        let index = devices.len() as u64;
        self.shared.watch(signal.as_fd(), libc::EPOLLIN, index)?;
        devices.push((signal, Arc::<T>::clone(&device)));
        Ok(device)
    }

    /// Also runs a device when its tap gets frames or room for them. The device has to use the
    /// tap each time until there is nothing or no room left, or until it knows that a signal
    /// comes later.
    ///
    /// Fails if the thread was not created for this tap, or if another device has it.
    pub(super) fn watch_tap<T: Work + 'static>(
        &self,
        device: &Arc<T>,
        tap: &Arc<OwnedFd>,
    ) -> io::Result<()> {
        let devices = self.shared.devices();
        let is_device =
            |known: &Arc<dyn Work>| std::ptr::addr_eq(&raw const **known, &raw const **device);
        let index = devices.iter().position(|(_, known)| is_device(known));
        let is_known = self.shared.taps.iter().any(|known| Arc::ptr_eq(known, tap));
        let (Some(index), true) = (index, is_known) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the thread for the devices was created without this network interface",
            ));
        };
        // Without `EPOLLET`, a tap whose frames have to wait would keep the thread busy.
        let events = libc::EPOLLIN | libc::EPOLLOUT | libc::EPOLLET;
        self.shared.watch(tap.as_fd(), events, index as u64)
    }
}

impl Drop for DeviceThread {
    fn drop(&mut self) {
        self.shared.closing.store(true, Ordering::Release);
        self.shared.wake.send();
        if let Some(thread) = self.thread.take() {
            // The turn of a device has a limit, so this does not take long.
            // A panic was already reported by the panic hook.
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::Evaluate;
    use crate::lists;

    #[test]
    fn the_list_is_known() {
        lists::check("virtio", &allowed([7]), &[(7, "TAP")]);
    }

    #[test]
    fn the_thread_reads_only_signals() {
        for (len, expected) in [(0, false), (7, false), (8, true), (9, false), (512, false)] {
            assert_eq!(allowed([]).permits(libc::SYS_read, [7, 0, len]), expected);
        }
    }

    #[test]
    fn frames_go_only_to_the_taps() {
        for call in [libc::SYS_readv, libc::SYS_writev] {
            for (file, expected) in [(6, false), (7, true), (8, false), (9, true)] {
                assert_eq!(allowed([7, 9]).permits(call, [file, 0, 3]), expected);
            }
            assert!(!allowed([]).permits(call, [7, 0, 3]));
        }
        for call in [libc::SYS_pwritev, libc::SYS_preadv, libc::SYS_sendmsg] {
            assert!(!allowed([7]).permits(call, [7, 0, 3]));
        }
    }

    #[test]
    fn the_process_has_all_calls_of_the_thread() {
        crate::isolation::tests::check_list_of_nics(&allowed([7, 9]), false);
    }

    /// With the same descriptor, the other operations of a VM would be possible.
    #[test]
    fn the_only_operation_of_the_vm_is_a_message() {
        for (operation, expected) in [
            (0x4020_aea5, true),  // KVM_SIGNAL_MSI
            (0x4020_aea4, false), // the next lower number
            (0x4020_ae46, false), // KVM_SET_USER_MEMORY_REGION
            (0xae41, false),      // KVM_CREATE_VCPU
            (0, false),
        ] {
            let is_allowed = allowed([]).permits(libc::SYS_ioctl, [7, operation, 0]);
            assert_eq!(is_allowed, expected, "{operation:#x}");
        }
    }
}
