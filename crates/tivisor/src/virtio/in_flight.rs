//! I/O that the kernel works on. It can take longer than the VM exists (S-Q4, D-37).

use std::any::Any;
use std::fmt;
use std::mem;
use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::Signal;
use crate::pci::IoCompletion;
use crate::virtqueue::Request;

/// Keeps the VM alive.
pub(super) type KeepVm = Arc<dyn Any + Send + Sync>;

#[derive(Default)]
struct State {
    in_flight: usize,
    /// To complete when nothing is in flight.
    waiting: Vec<IoCompletion>,
    /// `None` after the end of the VM. Then the device does nothing any more, and whoever
    /// ends the last I/O also ends the waits.
    vm: Option<KeepVm>,
}

struct Shared {
    state: Mutex<State>,
    signal: Signal,
}

/// Knows the I/O of a device, and who waits for its end.
///
/// The device has one, and its backend gets a copy. Neither has to exist until the I/O ends:
/// each [`IoInFlight`] keeps what is needed for that.
#[derive(Clone)]
pub(crate) struct IoTracker(Arc<Shared>);

impl fmt::Debug for IoTracker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IoTracker")
            .field("in_flight", &self.lock().in_flight)
            .finish_non_exhaustive()
    }
}

impl IoTracker {
    /// `signal` is sent when I/O ends, so that the device looks at the results.
    pub(super) fn new(signal: Signal, vm: KeepVm) -> Self {
        let state = State {
            vm: Some(vm),
            ..State::default()
        };
        Self(Arc::new(Shared {
            state: Mutex::new(state),
            signal,
        }))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        let state = self.0.state.lock();
        state.unwrap_or_else(PoisonError::into_inner)
    }

    /// Call this before the kernel gets the request, in [`super::Backend::process`]. `file`
    /// is what the I/O uses, such as the disk.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "used by the first device with slow I/O")
    )]
    pub(crate) fn begin(&self, request: Request, file: &Arc<OwnedFd>) -> IoInFlight {
        let mut state = self.lock();
        state.in_flight += 1;
        let parts = Parts {
            request,
            file: Arc::clone(file),
            _vm: state.vm.clone(),
        };
        drop(state);
        IoInFlight {
            tracker: self.clone(),
            parts: Some(parts),
        }
    }

    /// Whether the kernel still works on something.
    pub(super) fn has_io(&self) -> bool {
        self.lock().in_flight != 0
    }

    /// Adds something to complete when there is no I/O. The device does that with
    /// [`Self::complete_waits`].
    pub(super) fn wait(&self, io: IoCompletion) {
        self.lock().waiting.push(io);
    }

    pub(super) fn is_waited_for(&self) -> bool {
        !self.lock().waiting.is_empty()
    }

    pub(super) fn complete_waits(&self) {
        let waiting = mem::take(&mut self.lock().waiting);
        waiting.into_iter().for_each(IoCompletion::complete);
    }

    /// The VM has ended, and the device begins no more I/O.
    pub(super) fn close(&self) {
        let mut state = self.lock();
        let vm = state.vm.take();
        let has_io = state.in_flight != 0;
        drop(state);
        drop(vm);
        if !has_io {
            self.complete_waits();
        }
    }
}

struct Parts {
    request: Request,
    file: Arc<OwnedFd>,
    _vm: Option<KeepVm>,
}

/// One request that the kernel works on. It keeps the RAM, the VM and the file.
///
/// It must stay with whoever learns that the I/O has ended, and not with the backend, which
/// the end of the VM drops.
#[must_use = "a reset waits until `finish` is called"]
pub(crate) struct IoInFlight {
    tracker: IoTracker,
    /// Always there, except while `finish` runs.
    parts: Option<Parts>,
}

impl IoInFlight {
    /// The request and the file for the system call.
    #[expect(dead_code, reason = "used by the first device with slow I/O")]
    pub(crate) fn parts(&mut self) -> (&mut Request, &OwnedFd) {
        let parts = self.parts.as_mut().expect("only `finish` takes them");
        (&mut parts.request, &parts.file)
    }

    /// Ends the I/O. The kernel no longer uses the buffers or the file.
    ///
    /// `give` puts the request where [`super::Backend::process`] finds it. It must not wait. If
    /// it panics, the I/O has ended anyway, but the guest gets the request back only by a reset.
    /// After the end of the VM nobody looks there, so that place must not exist longer than
    /// the backend and the threads for its I/O.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "used by the first device with slow I/O")
    )]
    pub(crate) fn finish(mut self, give: impl FnOnce(Request)) {
        let Some(parts) = self.parts.take() else {
            return;
        };
        // The order matters, and stays the same after a panic in `give`, which drops the
        // request. The variables are dropped in reverse order.
        let _ended = Ended(&self.tracker);
        let Parts {
            request,
            file: _file,
            _vm,
        } = parts;
        // First, because a reset can follow at once, and drops all finished requests.
        give(request);
    }
}

/// Counts one I/O as ended when it is dropped, after everything that the I/O used.
struct Ended<'a>(&'a IoTracker);

impl Drop for Ended<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.in_flight -= 1;
        let ends_waits = state.in_flight == 0 && state.vm.is_none();
        drop(state);
        if ends_waits {
            self.0.complete_waits();
        }
        self.0.0.signal.send();
    }
}

impl Drop for IoInFlight {
    fn drop(&mut self) {
        // Without `finish`, nobody knows whether the kernel still uses the RAM and the file.
        // They stay forever, and the reset that waits for the I/O never ends.
        if let Some(parts) = self.parts.take() {
            mem::forget(parts);
        }
    }
}
