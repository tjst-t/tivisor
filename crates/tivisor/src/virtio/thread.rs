//! The thread that processes the queues of all devices (D-35).

use std::collections::BTreeSet;
use std::fmt;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long the thread waits at the end of the VM for I/O that the kernel still works on
/// (D-37).
const IO_TIMEOUT: Duration = Duration::from_secs(30);

/// Asks the device thread to look at a device. Any number of signals can become one.
#[derive(Debug, Clone)]
pub(crate) struct Signal(Arc<OwnedFd>);

impl Signal {
    fn new() -> io::Result<Self> {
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
    fn clear(&self) {
        let mut count = [0; 8];
        // This fails only if there was no signal.
        // SAFETY: the buffer is valid for the given length.
        let _ = unsafe { libc::read(self.0.as_raw_fd(), count.as_mut_ptr().cast(), count.len()) };
    }

    /// For the kernel, which can send the signal by itself.
    pub(super) fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

/// What the thread does for a device.
pub(super) trait Work: Send + Sync {
    /// Processes its queues for a limited time. Returns whether there is more to do.
    fn run(&self) -> bool;

    /// Whether the kernel still works on requests.
    fn has_io(&self) -> bool;
}

struct Shared {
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

    fn watch(&self, signal: &Signal, id: u64) -> io::Result<()> {
        let mut event = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: id,
        };
        // SAFETY: both descriptors are open, and the kernel only reads `event`.
        let result = unsafe {
            libc::epoll_ctl(
                self.epoll.as_raw_fd(),
                libc::EPOLL_CTL_ADD,
                signal.0.as_raw_fd(),
                &mut event,
            )
        };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Waits for signals and adds the devices to `ready`.
    fn wait(&self, timeout: Option<Duration>, ready: &mut BTreeSet<usize>) {
        // The kernel reports the others in the next call.
        let mut events = [libc::epoll_event { events: 0, u64: 0 }; 32];
        // Rounded up, so that a short rest does not become a busy loop.
        let timeout = timeout.map_or(-1, |t| t.as_micros().div_ceil(1000) as libc::c_int);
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
        let mut end = None;
        loop {
            let mut timeout = (!ready.is_empty()).then_some(Duration::ZERO);
            if self.closing.load(Ordering::Acquire) {
                let now = Instant::now();
                let end = *end.get_or_insert(now + IO_TIMEOUT);
                let has_io = self.devices().iter().any(|(_, device)| device.has_io());
                if !has_io {
                    // The signal for the end of the I/O may not have arrived yet, but the
                    // next VM waits until the devices report it.
                    for (_, device) in self.devices().iter() {
                        device.run();
                    }
                    return;
                }
                if now >= end {
                    return;
                }
                timeout = timeout.or(Some(end - now));
            }
            self.wait(timeout, &mut ready);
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
/// The devices keep it. When the last one is dropped, the thread ends. If the kernel still
/// works on a request then, dropping it waits for up to 30 seconds. After that time the
/// request keeps the RAM, so that the VM cannot be reset (S-Q4, D-37).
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
    /// Starts a thread without devices.
    pub fn new() -> io::Result<Arc<Self>> {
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
        });
        shared.watch(&shared.wake, Shared::WAKE)?;
        let for_thread = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("virtio".into())
            .spawn(move || for_thread.run())?;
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
        self.shared.watch(&signal, devices.len() as u64)?;
        devices.push((signal, Arc::<T>::clone(&device)));
        Ok(device)
    }
}

impl Drop for DeviceThread {
    fn drop(&mut self) {
        self.shared.closing.store(true, Ordering::Release);
        self.shared.wake.send();
        if let Some(thread) = self.thread.take() {
            // A panic was already reported by the panic hook.
            let _ = thread.join();
        }
    }
}
