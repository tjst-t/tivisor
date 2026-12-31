//! Saves the VM of a [`Machine`](super::Machine). [`crate::save`] has the steps. This decides when
//! they are possible, who can cancel them, and whether they have succeeded.

use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{Action, Hold, MachineHandle, Operation, OperationError, Phase, Shared};
use crate::blockers::{Blocker, Code, Facts, IO_LIMIT, Operation as Blocked};
use crate::limit::Limit;
use crate::save::{
    PausedVm, Progress, SaveError, SaveFiles, Saved, SavedMoment, Source, Stopped, Success,
    WrittenVm,
};
use crate::saved::{RamFileError, SavedStateError};
use crate::vcpu_threads::{Paused, ThreadsHandle};

#[cfg(test)]
use super::tests::hook::{Point, reach};

impl MachineHandle {
    /// Saves the VM to two files, and leaves it paused. When this returns without an error, the
    /// data are on the disk, and the VM has done nothing since then: its devices are stopped too,
    /// until [`Self::resume`]. So the data can continue elsewhere if this VM is ended. Everything
    /// that the guest has written to its disks survives a power failure of the host too.
    ///
    /// A running VM is paused first ([`Self::pause`]), with [`Event::Paused`]. A paused one can be
    /// saved more than once. The two files must not be the same one, which is found before the VM
    /// is paused.
    ///
    /// `timeout` is for the time until all vCPUs and devices have stopped and the disks are flushed
    /// (`fdatasync`). **It should be much
    /// longer than one second.** While a guest resets itself again and again, the limit for resets
    /// (D-28) delays the next VM by up to about a second each time, and this has to wait until that
    /// one is created. With a shorter time, such a guest could prevent most saves.
    ///
    /// The rest has no limit, except that the control thread has to answer in 30 seconds. But
    /// `canceled` can end it: it is called again and again during the whole save, and once it has
    /// returned true, it always has to. No lock is held then.
    ///
    /// If this fails for any reason, the VM is as before. One that has run continues, with
    /// [`Event::Resumed`] if it was already paused. After a reset, that is the next VM, so
    /// [`Event::Resumed`] can come after its [`Event::Started`]. The files can contain a part of
    /// the data.
    ///
    /// Meanwhile, [`Self::end`] and [`Self::reset`] work as usual and cancel the save, and so does
    /// [`Self::cancel_operations`]. The error tells it ([`SaveError::Reset`]). They can come too
    /// late for that, and then this succeeds: they do not change the data any more. A reset by the
    /// guest while this waits for the vCPUs cancels nothing, or a guest could prevent every save.
    /// The next VM is then saved before its first instruction. The power button cannot be pressed.
    ///
    /// The next VM after a reset starts only when this has let the last one go. That can take
    /// longer if the disk does not answer ([`Event::SaveNotFinished`]).
    ///
    /// [`Event::Paused`]: crate::control::Event::Paused
    /// [`Event::Resumed`]: crate::control::Event::Resumed
    /// [`Event::SaveNotFinished`]: crate::control::Event::SaveNotFinished
    /// [`Event::Started`]: crate::control::Event::Started
    pub fn save(
        &self,
        files: &SaveFiles<'_>,
        timeout: Duration,
        canceled: &dyn Fn() -> bool,
    ) -> Result<Saved, SaveError> {
        self.save_with_progress(files, timeout, canceled, &Progress::default())
    }

    /// Does the same, and another thread can see how far it is.
    pub fn save_with_progress(
        &self,
        files: &SaveFiles<'_>,
        timeout: Duration,
        canceled: &dyn Fn() -> bool,
        progress: &Progress,
    ) -> Result<Saved, SaveError> {
        let limit = Limit::new(timeout);
        let operation = Operation::begin(&self.0, Action::Save).map_err(|e| self.0.explain(e))?;
        // Also for a save that fails before it knows more.
        progress.read_names();
        operation.check_reasons()?;
        files.check()?;
        let is_canceled = || canceled() || operation.is_interrupted();
        let result = operation.save(files, &limit.unless(&is_canceled), progress);
        result.map_err(|e| operation.cause(e, canceled))
    }
}

impl Shared {
    /// Tells the reasons instead of the error of an operation, where they say more.
    fn explain(&self, error: OperationError) -> SaveError {
        let reasons = reasons(&self.facts());
        let says_more = match error {
            // The other operation can have ended just now.
            OperationError::Busy | OperationError::NotAllowed(_) => !reasons.is_empty(),
            OperationError::Ended => reasons
                .iter()
                .any(|b| matches!(b.code, Code::VmFailed | Code::UefiVarsFault)),
            _ => false,
        };
        if says_more {
            SaveError::Blocked(reasons)
        } else {
            error.into()
        }
    }
}

/// Everything that prevents a save.
fn reasons(facts: &Facts) -> Vec<Blocker> {
    let mut reasons = facts.blockers(IO_LIMIT, Instant::now());
    reasons.retain(|b| b.code.operations().contains(&Blocked::Save));
    reasons
}

/// A VM that a save uses.
struct Held {
    vcpus: ThreadsHandle,
    source: Arc<Source>,
    /// What an earlier save has stopped.
    stopped: Option<Arc<Stopped>>,
}

/// Withdraws the pause of a VM that was running before.
struct Withdrawal<'a> {
    shared: &'a Shared,
    is_wanted: bool,
}

impl Drop for Withdrawal<'_> {
    fn drop(&mut self) {
        if self.is_wanted {
            self.shared.lock().hold = Hold::No;
            #[cfg(test)]
            reach(Point::Withdrawn);
        }
    }
}

/// A save that has not succeeded yet. The order of the fields is the order in which they are
/// dropped: after a reset, the next VM can start as soon as the last one is let go, and must not
/// be paused then.
struct Attempt<'a> {
    withdrawal: Withdrawal<'a>,
    held: Held,
}

impl<'a> Operation<'a> {
    /// Whether the VM ends, or was reset by the operator, or this was canceled.
    fn is_interrupted(&self) -> bool {
        self.check(&self.shared.lock()).is_err()
    }

    /// Fails if something prevents a save now. Nobody else can begin an operation meanwhile, so
    /// this is not out of date like an earlier list.
    fn check_reasons(&self) -> Result<(), SaveError> {
        let mut facts = self.shared.facts();
        // This is the operation itself.
        facts.busy_since = None;
        let reasons = reasons(&facts);
        if reasons.is_empty() {
            Ok(())
        } else {
            Err(SaveError::Blocked(reasons))
        }
    }

    /// The proof that all vCPUs are paused, if they are. Only [`Self::resume`] and the drop of the
    /// operation let the vCPUs of a VM run again, and neither is possible while the proof is
    /// used. The VM can end meanwhile, but its vCPUs do not run then.
    fn paused<'b>(&'b self, vcpus: &'b ThreadsHandle) -> Option<Paused<'b>> {
        vcpus.paused()
    }

    /// Why the save has ended. If somebody else was the reason, the error of the step does not
    /// tell it. An error of the host does not count either then: a write that does not end can fail
    /// long after nobody needs the files any more.
    fn cause(&self, error: SaveError, canceled: &dyn Fn() -> bool) -> SaveError {
        if !matches!(
            error,
            SaveError::Canceled
                | SaveError::Operation(_)
                | SaveError::Devices(_)
                | SaveError::Blocked(_)
                | SaveError::Flush { .. }
                | SaveError::File(_)
                | SaveError::State(SavedStateError::Io(_))
                | SaveError::Ram(RamFileError::Io(_) | RamFileError::Length { .. })
        ) {
            return error;
        }
        let state = self.shared.lock();
        let (is_last, is_reset) = (self.is_last(&state), self.is_reset(&state));
        let is_canceled = state.cancels_operations;
        drop(state);
        match error {
            _ if is_last => self.shared.explain(OperationError::Ended),
            _ if is_reset => SaveError::Reset,
            _ if is_canceled || canceled() => SaveError::Canceled,
            // The VM has gone for another reason.
            SaveError::Canceled => self.shared.explain(OperationError::Ended),
            error => error,
        }
    }

    fn save(
        &self,
        files: &SaveFiles<'_>,
        limit: &Limit<'_>,
        progress: &Progress,
    ) -> Result<Saved, SaveError> {
        let begin = Instant::now();
        let mut withdrawal = Withdrawal {
            shared: self.shared,
            is_wanted: false,
        };
        if self.shared.lock().hold != Hold::Complete {
            withdrawal.is_wanted = true;
            self.pause(limit)?;
        }
        let mut attempt = Attempt {
            withdrawal,
            held: self.hold_vm(limit)?,
        };
        let pause = begin.elapsed();
        let Held {
            vcpus,
            source,
            stopped,
        } = &attempt.held;
        let vcpus = self.paused(vcpus).ok_or(SaveError::Canceled)?;
        // Again, because this can be another VM since then, with other devices. One of them can
        // still be replaced between the two. Then the error has the name of the new one, but the
        // reason and the result are the same.
        progress.read_names();
        self.check_reasons()?;
        // A device that comes or goes now would not stop, or never answer.
        self.wait_for_changes(limit)?;
        // The devices can be other ones since the first look, and these are the ones that are saved.
        progress.read_names();
        let vm = PausedVm::new(source, vcpus, *limit, stopped.clone());
        #[cfg(test)]
        reach(Point::VcpusPaused);
        let vm = vm.read_clocks()?;
        #[cfg(test)]
        reach(Point::ClocksRead);
        let vm = vm.stop_devices()?;
        #[cfg(test)]
        reach(Point::DevicesStopped);
        // Some I/O can have failed meanwhile. From now on, none can.
        self.check_reasons()?;
        let vm = vm.read_vcpus()?;
        #[cfg(test)]
        reach(Point::VcpusRead);
        let vm = vm.read_devices()?;
        #[cfg(test)]
        reach(Point::DevicesRead);
        let vm = vm.write(files, progress)?;
        #[cfg(test)]
        reach(Point::Written);
        let mut saved = self.accept(vm, progress)?;
        attempt.withdrawal.is_wanted = false;
        saved.times.pause = pause;
        #[cfg(test)]
        reach(Point::Saved);
        Ok(saved)
    }

    /// Takes the VM, which is paused. After a reset, this waits for the next one.
    fn hold_vm(&self, limit: &Limit<'_>) -> Result<Held, SaveError> {
        loop {
            let (mut guard, vcpus) = self.wait_for_vm(limit)?;
            let state = &mut *guard;
            if let Phase::Running {
                source, stopped, ..
            } = &state.phase
                && vcpus.is_paused()
            {
                if let Some(operating) = &mut state.operating {
                    operating.has_vm = true;
                }
                return Ok(Held {
                    source: Arc::clone(source),
                    stopped: stopped.0.as_ref().map(|(stopped, _)| Arc::clone(stopped)),
                    vcpus,
                });
            }
            // It ends just now. This can free the RAM, so not with the lock.
            drop(guard);
        }
    }

    /// Decides whether the save has succeeded. Nothing else does, so the end or a reset of the VM
    /// is either before this and cancels the save, or after it and changes nothing. Which VM was
    /// saved is decided here too: later, its number can be the one of the next VM.
    fn accept(&self, mut vm: WrittenVm<'_>, progress: &Progress) -> Result<Saved, SaveError> {
        let mut state = self.shared.lock();
        self.check(&state)?;
        let state = &mut *state;
        match &mut state.phase {
            Phase::Running {
                vcpus,
                source,
                stopped,
                ..
            } if std::ptr::eq(&raw const **source, vm.source) && vcpus.is_paused() => {
                // An earlier save can have stopped the VM, and it has done nothing since then.
                let earlier = stopped.0.as_ref().map(|(_, stop)| *stop);
                let stop = earlier.unwrap_or(state.stops + 1);
                vm.saved.moment = SavedMoment {
                    boot: state.statistics.count,
                    stop,
                };
                // Together with the VM. Otherwise its end could come between the two, and whoever
                // waits for the result would throw the only data away.
                if !progress.succeed(Success {
                    moment: vm.saved.moment,
                    id: vm.saved.id,
                    disks_not_flushed: vm.saved.disks_not_flushed.clone(),
                    disks_partly_recorded: vm.saved.disks_partly_recorded.clone(),
                }) {
                    return Err(SaveError::Canceled);
                }
                state.stops = state.stops.max(stop);
                stopped.0 = Some((vm.stopped, stop));
                // It stays paused from now on.
                if let Some(operating) = &mut state.operating {
                    operating.lets_guest_run = false;
                }
                Ok(vm.saved)
            }
            _ => Err(SaveError::Canceled),
        }
    }
}
