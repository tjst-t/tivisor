//! I/O that the kernel works on. It can take longer than the VM exists (S-Q4, D-37).

use std::any::Any;
use std::collections::BTreeMap;
use std::fmt;
use std::mem;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use super::Signal;
use crate::device_files::DeviceFile;
use crate::pci::IoCompletion;
use crate::virtqueue::{Completion, Request, Unprocessed, Written};

/// Keeps the VM alive.
pub(super) type KeepVm = Arc<dyn Any + Send + Sync>;

/// What became of a request after its I/O.
#[derive(Debug)]
pub(super) enum EndedIo {
    /// The guest gets the request back.
    Finished(Completion),
    /// The queue gets it back, and takes it again.
    PutBack(Unprocessed),
}

#[derive(Default)]
struct State {
    /// When each I/O began, or continued ([`Steps::continues`]).
    in_flight: BTreeMap<u64, Instant>,
    /// When each [`HostWork`] began.
    host_work: BTreeMap<u64, Instant>,
    next_id: u64,
    /// Requests whose I/O has ended, for the device thread.
    ended: Vec<EndedIo>,
    /// To complete when nothing is in flight.
    waiting: Vec<IoCompletion>,
    /// To complete when there is no [`HostWork`] either, after the end of the VM.
    end_waits: Vec<IoCompletion>,
    /// The device begins nothing any more ([`IoTracker::end`]).
    has_ended: bool,
    /// Somebody waits until the device has stopped.
    stopping: bool,
    /// `None` after the end of the VM. Then the device does nothing any more, and whoever
    /// ends the last I/O also ends the waits.
    vm: Option<KeepVm>,
}

impl State {
    /// Whether somebody waits for the end of the I/O, or nobody needs its result.
    fn wants_end(&self) -> bool {
        self.stopping || self.is_waited_for() || self.vm.is_none()
    }

    /// Whether somebody waits for the end of the I/O who does not need the requests.
    fn is_waited_for(&self) -> bool {
        self.has_ended || !self.waiting.is_empty()
    }

    fn has_work(&self) -> bool {
        !self.in_flight.is_empty() || !self.host_work.is_empty()
    }

    /// What nobody has to wait for any more. Complete it without the lock.
    fn take_end_waits(&mut self) -> Vec<IoCompletion> {
        if self.has_work() {
            return Vec::new();
        }
        mem::take(&mut self.end_waits)
    }
}

/// Requests that have failed, and that the backend keeps until the operator does something.
#[derive(Debug)]
pub(super) struct FailedIo {
    /// When the first of them failed.
    pub(super) since: Instant,
    /// The last error.
    pub(super) error: String,
}

struct Shared {
    state: Mutex<State>,
    /// See [`IoTracker::failed_io`].
    failed: Mutex<Option<FailedIo>>,
    signal: Signal,
    /// See [`IoTracker::before_next_look_for_test`].
    #[cfg(test)]
    before_look: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// See [`IoTracker::before_work_ends_for_test`].
    #[cfg(test)]
    before_work_ends: Mutex<Option<Box<dyn FnOnce() + Send>>>,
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
            .field("in_flight", &self.lock().in_flight.len())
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
            failed: Mutex::default(),
            signal,
            #[cfg(test)]
            before_look: Mutex::default(),
            #[cfg(test)]
            before_work_ends: Mutex::default(),
        }))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        let state = self.0.state.lock();
        state.unwrap_or_else(PoisonError::into_inner)
    }

    /// Call this before the kernel gets the request, in [`super::Backend::process`] or
    /// [`super::Backend::stop`]. `file` is what the I/O uses, such as the disk.
    pub(crate) fn begin(&self, request: Request, file: &Arc<DeviceFile>) -> IoInFlight {
        let mut state = self.lock();
        let id = state.next_id;
        state.next_id += 1;
        state.in_flight.insert(id, Instant::now());
        let parts = Parts {
            request,
            file: Arc::clone(file),
            _vm: state.vm.clone(),
        };
        drop(state);
        IoInFlight {
            tracker: self.clone(),
            id,
            parts: Some(parts),
        }
    }

    /// Call this before a change on the host that belongs to no request. A stop waits for its
    /// end, up to the limit of whoever stops the device. A reset does not, because the change
    /// does not use the RAM.
    pub(super) fn begin_host_work(&self) -> HostWork {
        let mut state = self.lock();
        let id = state.next_id;
        state.next_id += 1;
        state.host_work.insert(id, Instant::now());
        drop(state);
        HostWork {
            tracker: self.clone(),
            id,
        }
    }

    /// Whether the kernel still works on a request.
    pub(super) fn has_io(&self) -> bool {
        !self.lock().in_flight.is_empty()
    }

    /// On how many requests the kernel still works.
    #[cfg(test)]
    pub(super) fn io_count_for_test(&self) -> usize {
        self.lock().in_flight.len()
    }

    /// Whether the device still changes something on the host, for a request or for itself.
    pub(super) fn has_work(&self) -> bool {
        #[cfg(test)]
        {
            let act = self.0.before_look.lock().unwrap().take();
            act.into_iter().for_each(|act| act());
        }
        self.lock().has_work()
    }

    /// When the oldest I/O or other work began that has not ended. A request that takes several
    /// steps counts from the last time when it could have gone back to its queue.
    pub(super) fn oldest_io(&self) -> Option<Instant> {
        let state = self.lock();
        let times = state.in_flight.values().chain(state.host_work.values());
        times.min().copied()
    }

    /// Since when the backend keeps requests that have failed, until the operator does something
    /// (S-J5). The backend changes this and reports each change with the lock, so that the reports
    /// have the same order.
    pub(super) fn failed_io(&self) -> MutexGuard<'_, Option<FailedIo>> {
        let failed = self.0.failed.lock();
        failed.unwrap_or_else(PoisonError::into_inner)
    }

    /// The requests whose I/O has ended since the last call.
    pub(super) fn take_ended(&self) -> Vec<EndedIo> {
        mem::take(&mut self.lock().ended)
    }

    /// Adds something to complete when there is no I/O. The device does that with
    /// [`Self::complete_waits`].
    pub(super) fn wait(&self, io: IoCompletion) {
        self.lock().waiting.push(io);
    }

    pub(super) fn is_waited_for(&self) -> bool {
        self.lock().is_waited_for()
    }

    /// The VM ends, and the device must begin nothing any more. Completes `work` as soon as
    /// there is no I/O and no other work, without the help of the device.
    pub(super) fn end(&self, work: IoCompletion) {
        let mut state = self.lock();
        state.has_ended = true;
        state.end_waits.push(work);
        let done = state.take_end_waits();
        drop(state);
        done.into_iter().for_each(IoCompletion::complete);
    }

    /// Whether [`Self::end`] was called.
    pub(super) fn has_ended(&self) -> bool {
        self.lock().has_ended
    }

    /// Notes whether somebody waits until the device has stopped.
    pub(super) fn set_stopping(&self, stopping: bool) {
        self.lock().stopping = stopping;
    }

    /// Calls `act` once, right before a stop of the device looks whether it has work.
    #[cfg(test)]
    pub(super) fn before_next_look_for_test(&self, act: impl FnOnce() + Send + 'static) {
        *self.0.before_look.lock().unwrap() = Some(Box::new(act));
    }

    /// Calls `act` once, right before a [`HostWork`] ends, on the thread that ends it.
    #[cfg(test)]
    pub(super) fn before_work_ends_for_test(&self, act: impl FnOnce() + Send + 'static) {
        *self.0.before_work_ends.lock().unwrap() = Some(Box::new(act));
    }

    /// Whether the I/O should end soon ([`Steps::continues`]).
    #[cfg(test)]
    pub(crate) fn wants_end(&self) -> bool {
        self.lock().wants_end()
    }

    /// Keeps the VM. `None` after its end.
    pub(super) fn keep_vm(&self) -> Option<KeepVm> {
        self.lock().vm.clone()
    }

    /// While this exists, no I/O can end.
    #[cfg(test)]
    pub(super) fn block_for_test(&self) -> impl Drop + '_ {
        self.lock()
    }

    pub(super) fn complete_waits(&self) {
        let waiting = mem::take(&mut self.lock().waiting);
        waiting.into_iter().for_each(IoCompletion::complete);
    }

    /// The VM has ended, and the device begins no more I/O.
    pub(super) fn close(&self) {
        let mut state = self.lock();
        let vm = state.vm.take();
        let has_io = !state.in_flight.is_empty();
        drop(state);
        drop(vm);
        if !has_io {
            self.complete_waits();
        }
    }
}

/// A change on the host without a request ([`IoTracker::begin_host_work`]). It ends when this is
/// dropped, and the device looks for the result then.
#[must_use = "the work ends with the drop"]
pub(super) struct HostWork {
    tracker: IoTracker,
    id: u64,
}

impl Drop for HostWork {
    fn drop(&mut self) {
        #[cfg(test)]
        {
            let act = self.tracker.0.before_work_ends.lock().unwrap().take();
            act.into_iter().for_each(|act| act());
        }
        let mut state = self.tracker.lock();
        state.host_work.remove(&self.id);
        let done = state.take_end_waits();
        drop(state);
        done.into_iter().for_each(IoCompletion::complete);
        self.tracker.0.signal.send();
    }
}

struct Parts {
    request: Request,
    file: Arc<DeviceFile>,
    _vm: Option<KeepVm>,
}

/// One request that the kernel works on. It keeps the RAM, the VM and the file.
///
/// It must stay with whoever learns that the I/O has ended, and not with the backend, which
/// the end of the VM drops.
#[must_use = "a reset waits until `finish` or `put_back` is called"]
pub(crate) struct IoInFlight {
    tracker: IoTracker,
    id: u64,
    /// Always there, except at the end.
    parts: Option<Parts>,
}

impl IoInFlight {
    /// For whoever does the I/O in several steps.
    pub(crate) fn steps(&self) -> Steps {
        Steps {
            tracker: self.tracker.clone(),
            id: self.id,
        }
    }

    /// Whether a reset or something similar waits for the end of this. The request then goes back
    /// to its queue if the kernel does not have it.
    pub(crate) fn is_waited_for(&self) -> bool {
        self.tracker.is_waited_for()
    }

    pub(crate) fn request(&self) -> &Request {
        &self
            .parts
            .as_ref()
            .expect("only the end takes them")
            .request
    }

    /// The request and the file for the system call.
    ///
    /// Everything that the guest gets apart from the length has to be written here, on
    /// the thread that learns the result: data from a buffer of the VMM, and a status byte.
    /// Until [`Self::finish`] or [`Self::put_back`], the I/O counts as in flight, so nobody uses
    /// the RAM for something else.
    pub(crate) fn parts(&mut self) -> (&mut Request, &DeviceFile) {
        let parts = self.parts.as_mut().expect("only the end takes them");
        (&mut parts.request, &parts.file)
    }

    /// Ends the I/O. The kernel no longer uses the buffers or the file, and the VMM has written
    /// all of the result to them. The guest gets the request back as soon as the device may
    /// access the queue.
    ///
    /// The arguments are the same as for [`Request::finish`]. In particular, `used_len` covers
    /// only what was really written, also if the kernel read less than was asked for.
    pub(crate) fn finish(self, written: Written<'_>, used_len: u32) {
        self.end(|request| EndedIo::Finished(request.finish(written, used_len)));
    }

    /// Ends the I/O without a result for the guest, because it failed and the operator has to do
    /// something first (S-J5), or because of [`Steps::continues`]. As with [`Self::finish`], the
    /// kernel no longer uses the buffers or the file. If it is not known what the kernel has
    /// written, `written` has to say so.
    ///
    /// The request goes back to its queue. There it is part of the state of the device, so the
    /// device can stop, continue and be reset. The queue returns it again before all newer ones
    /// and checks it from the start. **After a failure, the backend must therefore take nothing
    /// until the operator lets the device continue.** It has to know that before this is called, because
    /// the device thread can process the queue at once. The new attempt repeats the whole
    /// request, also if a part of it was done before.
    pub(crate) fn put_back(self, written: Written<'_>) {
        self.end(|request| EndedIo::PutBack(request.give_up(written)));
    }

    /// `end` records the changed pages.
    fn end(mut self, end: impl FnOnce(Request) -> EndedIo) {
        let Some(parts) = self.parts.take() else {
            return;
        };
        // The order matters: whoever sees that nothing is in flight may use the RAM and the
        // file again, and must find the changed pages and the ended request. The variables are
        // dropped in reverse order.
        let _ended = Ended(&self.tracker, self.id);
        let Parts { request, file, _vm } = parts;
        // First, because whoever waits for the end of the VM looks only for the RAM and the VM
        // (D-37).
        drop(file);
        let ended = end(request);
        // After the end of the VM nobody takes it, but it keeps nothing.
        self.tracker.lock().ended.push(ended);
    }
}

/// The steps of one I/O, such as its system calls.
pub(crate) struct Steps {
    tracker: IoTracker,
    id: u64,
}

impl Steps {
    /// Whether the next step can begin. If not, somebody waits for the end of the I/O, or nobody
    /// needs its result. The request then has to go back to its queue
    /// ([`IoInFlight::put_back`]). After a reset and after the end of the VM, that means that it
    /// is dropped.
    ///
    /// If it can, the time of the I/O starts again ([`IoTracker::oldest_io`]). Otherwise a long
    /// request of the guest would look like I/O that does not end, and prevent that the VM is
    /// saved. Where the request cannot go back, this must not be called, because it would hide
    /// how long a stop has to wait.
    pub(crate) fn continues(&self) -> bool {
        let mut state = self.tracker.lock();
        if state.wants_end() {
            return false;
        }
        if let Some(time) = state.in_flight.get_mut(&self.id) {
            *time = Instant::now();
        }
        true
    }
}

/// Counts one I/O as ended when it is dropped, after everything that the I/O used.
struct Ended<'a>(&'a IoTracker, u64);

impl Drop for Ended<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.in_flight.remove(&self.1);
        let ends_waits = state.in_flight.is_empty() && state.vm.is_none();
        let done = state.take_end_waits();
        drop(state);
        done.into_iter().for_each(IoCompletion::complete);
        if ends_waits {
            self.0.complete_waits();
        }
        self.0.0.signal.send();
    }
}

impl Drop for IoInFlight {
    fn drop(&mut self) {
        // Without `finish` or `put_back`, nobody knows whether the kernel still uses the RAM and
        // the file. They stay forever, and the reset that waits for the I/O never ends.
        if let Some(parts) = self.parts.take() {
            mem::forget(parts);
        }
    }
}
