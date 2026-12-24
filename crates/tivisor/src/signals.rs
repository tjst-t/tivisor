//! The signals that ask the process to end.

use std::mem::MaybeUninit;
use std::ptr;

/// SIGINT and SIGTERM, without those that the parent process told this one to ignore. A
/// shell does that with SIGINT for commands in the background.
pub struct EndSignals(libc::sigset_t);

impl EndSignals {
    /// Blocks the signals, so that only [`Self::wait`] receives them.
    ///
    /// Threads inherit this. It must be called before the process starts any.
    pub fn block() -> Self {
        let mut set = MaybeUninit::uninit();
        // SAFETY: `sigemptyset` initializes the set before it is used, and the signals are
        // valid. An all-zero `sigaction` is valid, and `sigaction` only fills it here.
        let set = unsafe {
            libc::sigemptyset(set.as_mut_ptr());
            for signal in [libc::SIGINT, libc::SIGTERM] {
                let mut action: libc::sigaction = std::mem::zeroed();
                libc::sigaction(signal, ptr::null(), &mut action);
                if action.sa_sigaction != libc::SIG_IGN {
                    libc::sigaddset(set.as_mut_ptr(), signal);
                }
            }
            libc::pthread_sigmask(libc::SIG_BLOCK, set.as_ptr(), ptr::null_mut());
            set.assume_init()
        };
        Self(set)
    }

    /// Waits for the next of the signals.
    pub fn wait(&self) -> libc::c_int {
        let mut signal = 0;
        // SAFETY: both pointers are valid. An error is only possible for invalid signals.
        while unsafe { libc::sigwait(&self.0, &mut signal) } != 0 {}
        signal
    }
}

/// The name of a signal that [`EndSignals::wait`] returns.
pub fn name(signal: libc::c_int) -> &'static str {
    match signal {
        libc::SIGINT => "SIGINT",
        _ => "SIGTERM",
    }
}
