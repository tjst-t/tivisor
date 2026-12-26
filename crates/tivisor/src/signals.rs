//! The signals that ask the process to end.

use std::mem::MaybeUninit;
use std::ptr;
use std::time::Duration;

use tivisor::api::END_SIGNAL;
use tivisor::seccomp::Allowed;

/// SIGINT and SIGTERM, without those that the parent process told this one to ignore. A
/// shell does that with SIGINT for commands in the background. With the management API also
/// [`END_SIGNAL`], with which that wakes the thread that waits for them.
#[derive(Clone, Copy)]
pub struct EndSignals(libc::sigset_t);

impl EndSignals {
    /// Blocks the signals, so that only [`Self::wait`] receives them.
    ///
    /// Threads inherit this. It must be called before the process starts any.
    pub fn block(has_api: bool) -> Self {
        // `sigemptyset` may leave a part of the set as it is, so all of it is initialized
        // here.
        let mut set = MaybeUninit::zeroed();
        // SAFETY: the set is only bytes that are initialized, and `sigemptyset` makes it a
        // valid one before it is used. The signals are valid. An all-zero `sigaction` is
        // valid, and `sigaction` only fills it here.
        let set = unsafe {
            libc::sigemptyset(set.as_mut_ptr());
            for signal in [libc::SIGINT, libc::SIGTERM] {
                let mut action: libc::sigaction = std::mem::zeroed();
                libc::sigaction(signal, ptr::null(), &mut action);
                if action.sa_sigaction != libc::SIG_IGN {
                    libc::sigaddset(set.as_mut_ptr(), signal);
                }
            }
            if has_api {
                libc::sigaddset(set.as_mut_ptr(), END_SIGNAL);
            }
            libc::pthread_sigmask(libc::SIG_BLOCK, set.as_ptr(), ptr::null_mut());
            set.assume_init()
        };
        Self(set)
    }

    /// Allows a thread to call [`Self::wait`] and [`Self::wait_for`].
    pub fn allow_wait(allowed: &mut Allowed) {
        allowed.add(libc::SYS_rt_sigtimedwait, []);
    }

    /// Lets the signals end the process again, because nothing calls [`Self::wait`].
    pub fn unblock(&self) {
        // SAFETY: the first pointer is valid, and the second may be null.
        unsafe { libc::pthread_sigmask(libc::SIG_UNBLOCK, &self.0, ptr::null_mut()) };
    }

    /// Waits for the next of the signals.
    pub fn wait(&self) -> libc::c_int {
        let mut signal = 0;
        // SAFETY: both pointers are valid. An error is only possible for invalid signals.
        while unsafe { libc::sigwait(&self.0, &mut signal) } != 0 {}
        signal
    }

    /// The next of the signals, if there is one within this time. The result can also be `None`
    /// earlier.
    pub fn wait_for(&self, timeout: Duration) -> Option<libc::c_int> {
        let timeout = libc::timespec {
            tv_sec: timeout.as_secs() as libc::time_t,
            tv_nsec: timeout.subsec_nanos().into(),
        };
        // SAFETY: the set and the time are valid, and the information is not needed.
        let signal = unsafe { libc::sigtimedwait(&self.0, ptr::null_mut(), &timeout) };
        (signal > 0).then_some(signal)
    }
}

/// Makes a write beyond the limit for the size of files (`ulimit -f`) an ordinary error.
/// Otherwise the kernel ends the process with a signal, and with it the VM.
pub fn ignore_file_size_signal() {
    // SAFETY: the signal is valid and gets no handler. An error is not possible.
    unsafe { libc::signal(libc::SIGXFSZ, libc::SIG_IGN) };
}

/// The name of a signal that ends the VM.
pub fn name(signal: libc::c_int) -> &'static str {
    match signal {
        libc::SIGINT => "SIGINT",
        _ => "SIGTERM",
    }
}
