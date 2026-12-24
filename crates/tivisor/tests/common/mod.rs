//! Helpers for several test files.

/// Defines a function that returns assembled code. It begins in 64-bit mode.
macro_rules! machine_code {
    ($name:ident, $($line:literal),+ $(,)?) => {
        std::arch::global_asm!(
            ".pushsection .rodata",
            concat!("tivisor_test_", stringify!($name), "_start:"),
            $($line,)+
            ".code64",
            concat!("tivisor_test_", stringify!($name), "_end:"),
            ".popsection",
        );
        fn $name() -> &'static [u8] {
            unsafe extern "C" {
                #[link_name = concat!("tivisor_test_", stringify!($name), "_start")]
                static START: u8;
                #[link_name = concat!("tivisor_test_", stringify!($name), "_end")]
                static END: u8;
            }
            let (start, end) = (&raw const START, &raw const END);
            // SAFETY: both symbols are in the read-only block above, start first.
            unsafe { std::slice::from_raw_parts(start, end.offset_from(start) as usize) }
        }
    };
}

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

pub static SIGNALS: AtomicU32 = AtomicU32::new(0);

extern "C" fn count_signal(_: libc::c_int) {
    SIGNALS.fetch_add(1, Ordering::SeqCst);
}

/// Sends the signal to a thread that is known to be running.
pub struct Kicker(libc::pthread_t);

impl Kicker {
    /// Installs the handler and targets the calling thread.
    pub fn for_this_thread() -> Self {
        // SAFETY: an all-zero `sigaction` is valid, and the handler only uses an
        // atomic, which is allowed in a signal handler.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = count_signal as extern "C" fn(libc::c_int) as usize;
            assert_eq!(
                libc::sigaction(libc::SIGUSR1, &action, std::ptr::null_mut()),
                0
            );
            Self(libc::pthread_self())
        }
    }

    pub fn kick(&self) {
        // SAFETY: callers send only from scoped threads, which the target joins.
        assert_eq!(unsafe { libc::pthread_kill(self.0, libc::SIGUSR1) }, 0);
    }

    /// Requests a stop and repeats the signal until the target has returned.
    pub fn stop(&self, stop: &AtomicBool, returned: &AtomicBool) {
        stop.store(true, Ordering::Release);
        while !returned.load(Ordering::SeqCst) {
            self.kick();
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
