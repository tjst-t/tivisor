//! What the management API tells about this process.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tivisor::api::{Operator, Status, Vm};
use tivisor::control::Event;

use super::end::{Interruption, lock};
use super::{Arguments, RNG_SLOT};
use crate::output::Output;

/// The number of the last event.
#[derive(Clone, Default)]
pub(super) struct Sequence(Arc<AtomicU64>);

impl Sequence {
    /// Counts each event before `handle` gets it.
    ///
    /// The VM is changed before its event comes, so whoever reads the number first and then the
    /// state sees everything that has happened up to that number.
    pub(super) fn count(
        self,
        mut handle: impl FnMut(u64, Event) + Send,
    ) -> impl FnMut(u64, Event) + Send {
        move |boot, event| {
            self.0.fetch_add(1, Ordering::Release);
            handle(boot, event);
        }
    }
}

/// The parts of the status that do not change, and where the others are.
pub(super) struct Source {
    instance: String,
    ram: u64,
    names: Vec<(u8, String)>,
    sequence: Sequence,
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
        interruption: Arc<Mutex<Interruption>>,
        messages: Output,
    ) -> Self {
        let (disks, nics) = (arguments.disks.len(), arguments.nics.len());
        let (disks, nics) = arguments.boot.assign_slots(disks, nics);
        let mut names = vec![(RNG_SLOT, "rng/rng0".into())];
        for (kind, slots) in [("disks/disk", disks), ("nics/nic", nics)] {
            let slots = slots.into_iter().enumerate();
            names.extend(slots.map(|(i, slot)| (slot, format!("{kind}{i}"))));
        }
        let sequence = lock(&interruption).sequence.clone();
        Self {
            instance,
            ram: arguments.memory,
            names,
            sequence,
            interruption,
            messages,
            #[cfg(test)]
            between: None,
        }
    }
}

#[cfg(test)]
impl Source {
    pub(super) fn for_test(interruption: Arc<Mutex<Interruption>>, messages: Output) -> Self {
        let sequence = lock(&interruption).sequence.clone();
        Self {
            instance: String::new(),
            ram: 0,
            names: Vec::new(),
            sequence,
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

    fn status(&self) -> Status {
        let sequence = self.sequence.0.load(Ordering::Acquire);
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
                ram: self.ram,
                names: self.names.clone(),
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
                Status {
                    vm: Vm::Created(vm),
                    ..status
                }
            }
            None => status,
        }
    }

    fn terminate(&self) {
        lock(&self.interruption).terminate(&self.messages);
        #[cfg(test)]
        super::defects::before_reply();
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;

    use super::super::end::Outcome;
    use super::*;
    use crate::output::{Format, Line};

    /// Whoever wants the events after the number of this status gets that one too. If the number
    /// was the new one, but the state the old one, nobody would tell about the change.
    #[test]
    fn an_event_during_the_answer_is_not_counted_yet() {
        let interruption = Arc::<Mutex<Interruption>>::default();
        let sequence = lock(&interruption).sequence.clone();
        let count = Mutex::new(sequence.count(|_, _| {}));
        let shared = Arc::clone(&interruption);
        let null = File::create("/dev/null").unwrap();
        let messages = Output::new(null, Format::Raw, Line::default(), None).unwrap();
        let mut source = Source::for_test(interruption, messages);
        source.between = Some(Box::new(move || {
            lock(&shared).decide(Outcome::not_created("new"));
            (count.lock().unwrap())(0, Event::Paused);
        }));
        for expected in 0..3 {
            let status = source.status();
            assert_eq!(status.sequence, expected);
            assert_eq!((status.is_over, status.error), (true, Some("new".into())));
        }
    }
}
