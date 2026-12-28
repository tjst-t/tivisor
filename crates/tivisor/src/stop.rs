//! Stops a vCPU from another thread, without losing a request (S-V4, D-3).
//!
//! The sender records the request, sets `immediate_exit`, and then sends one signal.
//! The vCPU clears `immediate_exit` before it looks for a request. Whatever the timing,
//! the vCPU finds the request before it enters `KVM_RUN`, or `KVM_RUN` finds
//! `immediate_exit`, or the signal interrupts `KVM_RUN`.
//!
//! The signal carries no information. A second one is dropped while the first is still
//! pending, but that loses nothing: the thread receives the first one after the second
//! sender has recorded its request, so it finds that request too.

use std::fmt;
use std::io;
use std::mem::{MaybeUninit, offset_of};
use std::os::fd::RawFd;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Once, PoisonError, mpsc};
use std::time::Duration;

use kvm_bindings::kvm_run;

use crate::seccomp::{self, Allowed};
use crate::vm::VmKeepAlive;

/// How long to wait for a vCPU before sending a request again. One request is enough
/// unless the host refuses to send the signal, which should not happen.
pub(crate) const REPEAT: Duration = Duration::from_secs(1);

/// The field `immediate_exit` of a vCPU.
///
/// This is a mapping of its own. `VcpuFd` creates exclusive references to the whole
/// structure in its mapping, so no other thread may access anything there.
#[derive(Debug)]
struct ImmediateExit(NonNull<AtomicU8>);

// SAFETY: the mapping belongs to the process, and it is only accessed as an atomic.
unsafe impl Send for ImmediateExit {}
// SAFETY: as above.
unsafe impl Sync for ImmediateExit {}

impl ImmediateExit {
    const OFFSET: usize = offset_of!(kvm_run, immediate_exit);
    /// The field is in the first page.
    const MAPPED: usize = 4096;

    /// `vcpu` must be the descriptor of a vCPU.
    fn new(vcpu: RawFd) -> io::Result<Self> {
        const { assert!(Self::OFFSET < Self::MAPPED) };
        // SAFETY: the kernel chooses an address that nothing else uses.
        let start = unsafe {
            libc::mmap(
                ptr::null_mut(),
                Self::MAPPED,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                vcpu,
                0,
            )
        };
        if start == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the offset is inside the mapping.
        let field = unsafe { start.cast::<u8>().add(Self::OFFSET) };
        Ok(Self(
            NonNull::new(field.cast()).expect("a mapping is not at 0"),
        ))
    }

    fn get(&self) -> &AtomicU8 {
        // SAFETY: the mapping lives as long as `self`. Threads of this process access it
        // only as an atomic, and KVM reads the byte once.
        unsafe { self.0.as_ref() }
    }
}

impl Drop for ImmediateExit {
    fn drop(&mut self) {
        // SAFETY: this is the mapping from `new`, and no reference to it is left.
        unsafe {
            let start = self.0.as_ptr().cast::<u8>().sub(Self::OFFSET);
            libc::munmap(start.cast(), Self::MAPPED);
        }
    }
}

#[derive(Debug)]
struct Shared {
    requested: AtomicBool,
    immediate_exit: ImmediateExit,
    /// The thread that runs the vCPU at the moment. The lock is held while a signal is
    /// sent, so the thread still exists then.
    thread: Mutex<Option<libc::pthread_t>>,
    /// How many signals the host refused to send.
    failed: AtomicU64,
    /// The last error of these, or 0.
    error: AtomicI32,
    // The mapping keeps the VM alive in KVM, so its RAM has to stay too.
    _vm: VmKeepAlive,
}

impl Shared {
    fn thread(&self) -> MutexGuard<'_, Option<libc::pthread_t>> {
        self.thread.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Asks one vCPU to stop.
///
/// A handle keeps the VM alive, so drop it when the VM ends.
#[derive(Debug, Clone)]
pub struct StopHandle(Arc<Shared>);

impl StopHandle {
    pub(crate) fn new(vcpu: RawFd, vm: VmKeepAlive) -> io::Result<Self> {
        Ok(Self(Arc::new(Shared {
            requested: AtomicBool::new(false),
            immediate_exit: ImmediateExit::new(vcpu)?,
            thread: Mutex::new(None),
            failed: AtomicU64::new(0),
            error: AtomicI32::new(0),
            _vm: vm,
        })))
    }

    /// Makes [`Vcpu::run`](crate::vcpu::Vcpu::run) return soon with
    /// [`Stop::Requested`](crate::vcpu::Stop::Requested).
    ///
    /// The request stays until [`Self::withdraw`]. If the vCPU is not running, its next
    /// run ends before it executes any instruction.
    ///
    /// Calling this once is enough, unless the host refuses to send the signal
    /// ([`Self::failed_signals`]). Whoever waits for the vCPU should therefore call this
    /// again after some time.
    pub fn request(&self) {
        self.0.requested.store(true, Ordering::Release);
        self.0.immediate_exit.get().store(1, Ordering::Release);
        let error = match *self.0.thread() {
            // SAFETY: the thread is alive, because it has to take the lock before it
            // ends.
            Some(thread) => unsafe { libc::pthread_kill(thread, SIGNAL) },
            None => 0,
        };
        if error != 0 {
            self.0.failed.fetch_add(1, Ordering::Relaxed);
            self.0.error.store(error, Ordering::Relaxed);
        }
    }

    /// How many signals to this vCPU the host refused to send.
    pub fn failed_signals(&self) -> u64 {
        self.0.failed.load(Ordering::Relaxed)
    }

    /// Why the host refused to send the last of these signals.
    pub fn signal_error(&self) -> Option<io::Error> {
        let error = self.0.error.load(Ordering::Relaxed);
        (error != 0).then(|| io::Error::from_raw_os_error(error))
    }

    /// As if the host had refused to send a signal.
    #[cfg(test)]
    pub(crate) fn set_signal_error_for_test(&self, error: libc::c_int) {
        self.0.error.store(error, Ordering::Relaxed);
    }

    /// Lets the vCPU run again.
    pub fn withdraw(&self) {
        self.0.requested.store(false, Ordering::Release);
    }

    /// Declares that the calling thread runs the vCPU until the result is dropped.
    pub(crate) fn enter(&self) -> Running<'_> {
        accept_signal();
        // SAFETY: this call has no preconditions.
        *self.0.thread() = Some(unsafe { libc::pthread_self() });
        Running(&self.0)
    }
}

/// The calling thread runs the vCPU.
pub(crate) struct Running<'a>(&'a Shared);

impl Running<'_> {
    /// Prepares the next `KVM_RUN`, and tells whether to stop instead.
    pub(crate) fn stop_requested(&self) -> bool {
        // Clear the flag first. The other order could erase a request that arrives after
        // the check. An exchange is needed instead of a store: it cannot be delayed until
        // after the check, and if it erases the flag of a request, the check sees that
        // request.
        self.0.immediate_exit.get().swap(0, Ordering::AcqRel);
        self.0.requested.load(Ordering::Acquire)
    }

    /// Makes the next `KVM_RUN` complete pending accesses without running guest code.
    pub(crate) fn exit_immediately(&self) {
        self.0.immediate_exit.get().store(1, Ordering::Release);
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        *self.0.thread() = None;
    }
}

/// Why [`check_signal`] has failed.
#[derive(Debug)]
pub enum SignalCheckError {
    /// The thread for the check could not be created or restricted, or has ended too early. This
    /// says nothing about the signal.
    Thread(io::Error),
    /// The host refuses the signal. A VM could then not be paused, and not end in time.
    Signal(io::Error),
}

impl fmt::Display for SignalCheckError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Thread(e) => write!(f, "cannot start a thread: {e}"),
            Self::Signal(e) => write!(f, "cannot send signals to the vCPUs: {e}"),
        }
    }
}

impl std::error::Error for SignalCheckError {}

/// The system calls of the thread `signal check`.
fn allowed() -> Allowed {
    Allowed::common()
}

/// Sends the signal to a new thread, in the same way as to a vCPU.
///
/// The host can decide this for each process, so call it after the process has restricted itself.
pub fn check_signal() -> Result<(), SignalCheckError> {
    let (tell, thread) = mpsc::channel();
    let (done, wait) = mpsc::channel::<()>();
    let receiver = seccomp::spawn("signal check", allowed(), move || {
        accept_signal();
        // SAFETY: this call has no preconditions.
        let _ = tell.send(unsafe { libc::pthread_self() });
        // Until the signal is sent.
        let _ = wait.recv();
    });
    let receiver = receiver.map_err(SignalCheckError::Thread)?;
    let result = match thread.recv() {
        // SAFETY: the thread is alive, because it waits.
        Ok(thread) => match unsafe { libc::pthread_kill(thread, SIGNAL) } {
            0 => Ok(()),
            error => Err(SignalCheckError::Signal(io::Error::from_raw_os_error(
                error,
            ))),
        },
        // It has panicked, with a message of its own.
        Err(_) => Err(SignalCheckError::Thread(io::Error::other(
            "the thread has ended too early",
        ))),
    };
    drop(done);
    let _ = receiver.join();
    result
}

/// The signal that interrupts `KVM_RUN`. The process must not use it for anything else.
///
/// It is not a real-time signal, because the host refuses to send those when all processes
/// of the user together have too many pending signals (`RLIMIT_SIGPENDING`).
const SIGNAL: libc::c_int = libc::SIGUSR1;

/// Gives the signal a handler and lets the calling thread receive it.
fn accept_signal() {
    static INSTALLED: Once = Once::new();

    /// Interrupting `KVM_RUN` is all that the signal has to do.
    extern "C" fn ignore(_: libc::c_int) {}

    INSTALLED.call_once(|| {
        // SAFETY: an all-zero `sigaction` is valid, and the handler does nothing.
        let result = unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = ignore as extern "C" fn(libc::c_int) as usize;
            // System calls of devices continue. This has no effect on KVM_RUN.
            action.sa_flags = libc::SA_RESTART;
            libc::sigaction(SIGNAL, &action, ptr::null_mut())
        };
        assert_eq!(result, 0, "the signal exists");
    });
    // The thread may have inherited a mask that blocks the signal.
    let mut signals = MaybeUninit::uninit();
    // SAFETY: `sigemptyset` initializes the set before it is used.
    unsafe {
        libc::sigemptyset(signals.as_mut_ptr());
        libc::sigaddset(signals.as_mut_ptr(), SIGNAL);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, signals.as_ptr(), ptr::null_mut());
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU32;
    use std::thread;

    use super::*;
    use crate::address_map::AddressMap;
    use crate::host::Host;
    use crate::topology::Topology;
    use crate::vm::VmBuilder;

    #[test]
    fn the_list_is_known() {
        crate::lists::check("signal check", &allowed(), &[]);
    }

    /// Lets the host refuse some system calls of this thread with an error.
    fn refuse(calls: &[libc::c_long], error: libc::c_int) {
        let instruction = |code: u32, jt, jf, k| libc::sock_filter {
            code: code as u16,
            jt,
            jf,
            k,
        };
        let equal = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
        let ret = libc::BPF_RET | libc::BPF_K;
        // The number of the call is at the start of `seccomp_data`.
        let load = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
        let mut program = vec![instruction(load, 0, 0, 0)];
        for &call in calls {
            program.push(instruction(equal, 0, 1, call as u32));
            program.push(instruction(
                ret,
                0,
                0,
                libc::SECCOMP_RET_ERRNO | error as u32,
            ));
        }
        program.push(instruction(ret, 0, 0, libc::SECCOMP_RET_ALLOW));
        let program = libc::sock_fprog {
            len: program.len() as u16,
            filter: program.as_ptr().cast_mut(),
        };
        // SAFETY: `program` is valid, and the kernel copies it. It only applies to this thread and its
        // children.
        unsafe {
            let one: libc::c_ulong = 1;
            let zero: libc::c_ulong = 0;
            let result = libc::prctl(libc::PR_SET_NO_NEW_PRIVS, one, zero, zero, zero);
            assert_eq!(result, 0);
            let mode = libc::c_ulong::from(libc::SECCOMP_MODE_FILTER);
            let result = libc::prctl(libc::PR_SET_SECCOMP, mode, &raw const program);
            assert_eq!(result, 0, "{}", io::Error::last_os_error());
        }
    }

    /// Whoever reads the error looks for the reason in another place.
    #[test]
    fn a_thread_that_cannot_be_created_is_no_signal_that_is_refused() {
        let check = |calls: &'static [libc::c_long], error| {
            let thread = thread::spawn(move || {
                refuse(calls, error);
                check_signal()
            });
            thread.join().unwrap()
        };
        let result = check(&[libc::SYS_clone, libc::SYS_clone3], libc::EAGAIN);
        assert!(
            matches!(&result, Err(SignalCheckError::Thread(e)) if e.raw_os_error() == Some(libc::EAGAIN)),
            "{result:?}"
        );
        let result = check(&[libc::SYS_tgkill], libc::EPERM);
        assert!(
            matches!(&result, Err(SignalCheckError::Signal(e)) if e.raw_os_error() == Some(libc::EPERM)),
            "{result:?}"
        );
        let result = check(&[], 0);
        assert!(result.is_ok(), "{result:?}");
    }

    /// If the vCPU does not see a request that arrives while it prepares `KVM_RUN`,
    /// `KVM_RUN` has to find `immediate_exit`. The signal may have come too early.
    #[test]
    fn a_request_is_seen_now_or_in_kvm_run() {
        const ROUNDS: u32 = 1_000_000;
        let host = Host::open().unwrap();
        let map = AddressMap::direct_boot(2 << 20, host.guest_address_bits().unwrap()).unwrap();
        let vm = VmBuilder::new(&host, &map, Topology::one_package(1));
        let vcpu = vm.unwrap().build().create_vcpus().unwrap().remove(0);
        let stop = vcpu.stop_handle();
        // Both sides begin each round as close together as possible.
        let [requester, runner] = [const { AtomicU32::new(0) }; 2];
        let meet = |mine: &AtomicU32, other: &AtomicU32, round| {
            mine.store(round, Ordering::SeqCst);
            let mut spins = 0u32;
            while other.load(Ordering::SeqCst) < round {
                std::hint::spin_loop();
                spins += 1;
                // The other thread may need this CPU.
                if spins.is_multiple_of(10_000) {
                    thread::yield_now();
                }
            }
        };
        let (mut seen, mut lost) = (0, 0);
        thread::scope(|scope| {
            scope.spawn(|| {
                for round in 1..=ROUNDS {
                    meet(&requester, &runner, 2 * round - 1);
                    stop.request();
                    meet(&requester, &runner, 2 * round);
                }
            });
            let running = Running(&stop.0);
            for round in 1..=ROUNDS {
                stop.withdraw();
                meet(&runner, &requester, 2 * round - 1);
                // The requests arrive at different times.
                for _ in 0..round % 64 {
                    std::hint::spin_loop();
                }
                let now = running.stop_requested();
                meet(&runner, &requester, 2 * round);
                let later = stop.0.immediate_exit.get().load(Ordering::SeqCst) == 1;
                seen += u32::from(now);
                lost += u32::from(!now && !later);
            }
        });
        assert_eq!(lost, 0);
        assert!(seen > 0, "the threads did not run at the same time");
    }
}
