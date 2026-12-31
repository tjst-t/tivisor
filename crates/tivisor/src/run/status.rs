//! What the management API tells about this process.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tivisor::api::{Console, Events, Jobs, Operator, Status, Vm};
use tivisor::blockers::IO_LIMIT;
use tivisor::device_names::DeviceNames;
use tivisor::machine::{
    ChangedSinceSave, MachineHandle, OperationError, PauseReasons, PowerButtonError, VmState,
};
use tivisor::save::{Progress, SaveError, SaveFiles, Saved, SavedMoment};

use super::end::{Interruption, lock};
use super::{Arguments, RNG_SLOT, without_advice};
use crate::output::Output;

/// The names of the devices that the VM has at the start.
pub(super) fn device_names(arguments: &Arguments) -> DeviceNames {
    let (disks, nics) = (arguments.disks.len(), arguments.nics.len());
    let (disks, nics) = arguments.boot.assign_slots(disks, nics);
    let names = DeviceNames::default();
    names.add(RNG_SLOT.into(), "rng/rng0");
    for (kind, slots) in [("disks/disk", disks), ("nics/nic", nics)] {
        for (i, slot) in slots.into_iter().enumerate() {
            names.add(slot.into(), format!("{kind}{i}"));
        }
    }
    names
}

fn shared(interruption: &Mutex<Interruption>) -> (Events, Jobs, DeviceNames) {
    let interruption = lock(interruption);
    (
        interruption.events.clone(),
        interruption.jobs.clone(),
        interruption.names.clone(),
    )
}

/// The parts of the status that do not change, and where the others are.
pub(super) struct Source {
    instance: String,
    requires_instance: bool,
    names: DeviceNames,
    events: Events,
    jobs: Jobs,
    console: Console,
    interruption: Arc<Mutex<Interruption>>,
    messages: Output,
    /// Called between the number of the last event and the state.
    #[cfg(test)]
    between: Option<Box<dyn Fn() + Send + Sync>>,
}

impl Source {
    pub(super) fn new(
        arguments: &Arguments,
        instance: String,
        console: Console,
        interruption: Arc<Mutex<Interruption>>,
        messages: Output,
    ) -> Self {
        let (events, jobs, names) = shared(&interruption);
        Self {
            instance,
            requires_instance: arguments.api.as_ref().is_some_and(|api| api.is_reused()),
            names,
            events,
            jobs,
            console,
            interruption,
            messages,
            #[cfg(test)]
            between: None,
        }
    }
}

impl Source {
    /// The VM, for what can take long. A signal cancels that
    /// ([`MachineHandle::cancel_operations`]).
    fn machine(&self) -> Result<MachineHandle, OperationError> {
        let machine = lock(&self.interruption).machine.clone();
        machine.ok_or(OperationError::NotAllowed(VmState::NotStarted))
    }
}

#[cfg(test)]
impl Source {
    pub(super) fn for_test(interruption: Arc<Mutex<Interruption>>, messages: Output) -> Self {
        let (events, jobs, names) = shared(&interruption);
        Self {
            instance: String::new(),
            requires_instance: false,
            names,
            events,
            jobs,
            console: Console::new(tivisor::serial::SerialInput::new()),
            interruption,
            messages,
            between: None,
        }
    }
}

impl Operator for Source {
    fn instance(&self) -> &str {
        &self.instance
    }

    fn requires_instance(&self) -> bool {
        self.requires_instance
    }

    fn events(&self) -> &Events {
        &self.events
    }

    fn names(&self) -> DeviceNames {
        self.names.clone()
    }

    fn console(&self) -> &Console {
        &self.console
    }

    fn status(&self) -> Status {
        // First, so that every event up to this number is part of the rest.
        let sequence = self.events.last();
        #[cfg(test)]
        if let Some(between) = &self.between {
            between();
        }
        let (machine, status) = {
            let shared = lock(&self.interruption);
            let status = Status {
                sequence,
                vm: Vm::Creating,
                is_shutting_down: shared.is_waiting(),
                is_over: shared.is_over(),
                error: shared.error(),
                ram: shared.ram,
                names: self.names.all(),
                blockers: Vec::new(),
                job: self.jobs.running(),
                isolation: shared.isolation.clone(),
            };
            (shared.machine.clone(), status)
        };
        // Without the lock, because a signal must not have to wait if this frees the devices.
        match machine {
            Some(machine) => {
                let mut vm = machine.status();
                if machine.has_powered_off() {
                    // Something of the VM is left, which is only a warning.
                    vm.error = None;
                }
                // The advice is only among the messages of the process.
                vm.error = vm.error.map(|error| without_advice(&error).into());
                Status {
                    vm: Vm::Created(vm),
                    blockers: machine.blockers(IO_LIMIT),
                    ..status
                }
            }
            None => status,
        }
    }

    fn pause(&self, timeout: Duration) -> Result<(), OperationError> {
        self.machine()?.pause(timeout)
    }

    fn resume(&self, reasons: PauseReasons, timeout: Duration) -> Result<(), OperationError> {
        self.machine()?.resume_from(reasons, timeout)
    }

    fn jobs(&self) -> &Jobs {
        &self.jobs
    }

    fn save(
        &self,
        files: &SaveFiles<'_>,
        timeout: Duration,
        canceled: &dyn Fn() -> bool,
        progress: &Progress,
    ) -> Result<Saved, SaveError> {
        #[cfg(test)]
        let canceled = &|| super::defects::end::during_save(progress, canceled);
        let saved = self
            .machine()
            .map_err(SaveError::from)
            .and_then(|machine| machine.save_with_progress(files, timeout, canceled, progress));
        match &saved {
            Ok(_) => {}
            // Somebody wanted that, or the message about the end tells it.
            Err(
                SaveError::Canceled
                | SaveError::Reset
                | SaveError::Operation(OperationError::Ended | OperationError::Canceled),
            ) => {}
            Err(e) => self
                .messages
                .message(&format!("warning: the VM was not saved: {e}")),
        }
        saved
    }

    fn is_unchanged_since(&self, moment: SavedMoment) -> bool {
        self.machine()
            .is_ok_and(|machine| machine.is_unchanged_since(moment))
    }

    fn press_power_button(&self) -> Result<(), PowerButtonError> {
        let shared = lock(&self.interruption);
        let machine = shared.machine_in_use().ok_or(PowerButtonError::NotRunning);
        machine?.ask_to_turn_off().map(drop)
    }

    fn reset(&self) -> Result<u64, OperationError> {
        // With the lock, so that no reset begins after a signal.
        let shared = lock(&self.interruption);
        shared
            .machine_in_use()
            .ok_or(OperationError::Ended)?
            .reset()
    }

    fn terminate(&self, unchanged_since: Option<SavedMoment>) -> Result<(), ChangedSinceSave> {
        let result = lock(&self.interruption).terminate(unchanged_since, &self.messages);
        #[cfg(test)]
        super::defects::before_reply();
        result
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;

    use tivisor::control::Event;
    use tivisor::isolation::Files;

    use super::*;
    use crate::output::{Format, Line};

    /// Whoever wants the events after the number of this status gets that one too. If the number
    /// was the new one, but the state the old one, nobody would tell about the change.
    #[test]
    fn an_event_during_the_answer_is_not_counted_yet() {
        let interruption = Arc::<Mutex<Interruption>>::default();
        let events = lock(&interruption).events.clone();
        let shared = Arc::clone(&interruption);
        let null = File::create("/dev/null").unwrap();
        let messages = Output::new(null, Format::Raw, Line::default(), None).unwrap();
        let mut source = Source::for_test(interruption, messages);
        source.between = Some(Box::new(move || {
            lock(&shared).isolation.files = Files::Off;
            events.add(0, &Event::Paused, &[]);
        }));
        for expected in 0..3 {
            let status = source.status();
            assert_eq!(status.sequence, expected);
            assert_eq!(status.isolation.files, Files::Off);
        }
    }
}
