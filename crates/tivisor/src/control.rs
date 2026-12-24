//! The control thread, which is the only one that changes the VM (D-5).
//!
//! A vCPU sends the change that a device asked for and waits for the answer. It is
//! then outside `KVM_RUN`, holds no lock of a device and uses no version of the bus
//! table, so the control thread never has to wait for it.

use std::sync::mpsc;

use crate::bus::{BusEditor, BusError, ConfigChange};

/// How a request ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The change is complete.
    Done,
    /// The change was refused and had no effect.
    Failed(BusError),
    /// The VM is ending. The vCPU must not run any more.
    Terminated,
}

struct Request {
    change: ConfigChange,
    /// Dropped without an answer when the VM ends.
    reply: mpsc::Sender<Result<(), BusError>>,
}

/// Sends changes to the control thread.
#[derive(Debug, Clone)]
pub struct ControlHandle(mpsc::Sender<Request>);

impl ControlHandle {
    /// Requests a change and waits until it is done.
    ///
    /// Never call this from a [`Device`](crate::bus::Device), which must return the
    /// change instead.
    pub fn request(&self, change: ConfigChange) -> Outcome {
        let (reply, answer) = mpsc::channel();
        if self.0.send(Request { change, reply }).is_err() {
            return Outcome::Terminated;
        }
        match answer.recv() {
            Ok(Ok(())) => Outcome::Done,
            Ok(Err(e)) => Outcome::Failed(e),
            Err(mpsc::RecvError) => Outcome::Terminated,
        }
    }
}

/// Why [`Control::run`] returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlEnd {
    /// The guest asked for a reset.
    ResetRequested,
    /// The guest turned its power off (S-V6).
    PoweredOff,
    /// Every [`ControlHandle`] was dropped.
    Unused,
}

/// Handles the requests, one at a time.
pub struct Control {
    editor: BusEditor,
    requests: mpsc::Receiver<Request>,
}

impl Control {
    /// Takes over the bus after the initial devices were added.
    pub fn new(editor: BusEditor) -> (ControlHandle, Self) {
        let (sender, requests) = mpsc::channel();
        (ControlHandle(sender), Self { editor, requests })
    }

    /// Handles requests until the VM has to end.
    ///
    /// This consumes `self`, so that when it returns, waiting and later requests end
    /// with [`Outcome::Terminated`] instead of waiting forever.
    pub fn run(mut self) -> ControlEnd {
        while let Ok(Request { change, reply }) = self.requests.recv() {
            let result = match change {
                ConfigChange::MoveMmio { from, to } => self.editor.move_mmio(from, to),
                ConfigChange::Reset => return ControlEnd::ResetRequested,
                ConfigChange::PowerOff => return ControlEnd::PoweredOff,
            };
            // The requester waits for the answer, unless its thread panicked.
            let _ = reply.send(result);
        }
        ControlEnd::Unused
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    use super::*;
    use crate::address_map::AddressMap;
    use crate::bus::{Bus, Device, DeviceBus};

    /// Limit for everything that must finish.
    const TIMEOUT: Duration = Duration::from_secs(20);
    /// How long to watch something that must not finish.
    const WATCH: Duration = Duration::from_millis(200);

    const A: u64 = 0xc000_0000;
    const B: u64 = 0xc100_0000;
    const C: u64 = 0xc200_0000;

    fn bus() -> (DeviceBus, BusEditor) {
        DeviceBus::new(AddressMap::direct_boot(2 << 20).unwrap())
    }

    /// Runs `f` on another thread. The result arrives through the channel, so a
    /// deadlock fails the test instead of blocking it.
    fn spawn<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> mpsc::Receiver<T> {
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || sender.send(f()));
        receiver
    }

    /// Reads one byte. Ones mean that no device is there.
    fn read(bus: &DeviceBus, address: u64) -> u8 {
        let mut data = [0xff];
        assert_eq!(bus.mmio_read(address, &mut data), None);
        data[0]
    }

    /// A device whose reads do not return until the test allows it.
    struct Slow {
        entered: Mutex<mpsc::Sender<()>>,
        leave: Mutex<mpsc::Receiver<()>>,
    }

    impl Device for Slow {
        fn read(&self, _: u64, data: &mut [u8]) -> Option<ConfigChange> {
            self.entered.lock().unwrap().send(()).unwrap();
            self.leave.lock().unwrap().recv().unwrap();
            data.fill(1);
            None
        }
        fn write(&self, _: u64, _: &[u8]) -> Option<ConfigChange> {
            None
        }
    }

    /// Always reads as the same value.
    struct Constant(u8);

    impl Device for Constant {
        fn read(&self, _: u64, data: &mut [u8]) -> Option<ConfigChange> {
            data.fill(self.0);
            None
        }
        fn write(&self, _: u64, _: &[u8]) -> Option<ConfigChange> {
            None
        }
    }

    #[test]
    fn a_change_ends_only_after_the_old_table_is_unused() {
        let (bus, mut editor) = bus();
        let (entered_sender, entered) = mpsc::channel();
        let (leave, leave_receiver) = mpsc::channel();
        let slow = Slow {
            entered: Mutex::new(entered_sender),
            leave: Mutex::new(leave_receiver),
        };
        editor.add_mmio(A, 0x1000, Arc::new(slow)).unwrap();
        editor.add_mmio(B, 0x1000, Arc::new(Constant(2))).unwrap();
        let (handle, control) = Control::new(editor);
        spawn(move || control.run());

        let reader = bus.clone();
        let read_result = spawn(move || read(&reader, A));
        entered.recv_timeout(TIMEOUT).unwrap();

        // The access to A still uses the old table, so moving any device must wait.
        let change = ConfigChange::MoveMmio { from: B, to: C };
        let moved = spawn(move || handle.request(change));
        assert_eq!(
            moved.recv_timeout(WATCH),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        // New accesses already use the new table and are not blocked.
        let reader = bus.clone();
        let values = spawn(move || (read(&reader, B), read(&reader, C)));
        assert_eq!(values.recv_timeout(TIMEOUT), Ok((0xff, 2)));

        leave.send(()).unwrap();
        assert_eq!(read_result.recv_timeout(TIMEOUT), Ok(1));
        assert_eq!(moved.recv_timeout(TIMEOUT), Ok(Outcome::Done));
    }

    /// Each write asks for a move between two places, with the lock of the device
    /// held while the change is prepared.
    struct Mover {
        places: [u64; 2],
        current: Mutex<usize>,
    }

    impl Device for Mover {
        fn read(&self, _: u64, data: &mut [u8]) -> Option<ConfigChange> {
            data.fill(*self.current.lock().unwrap() as u8);
            None
        }
        fn write(&self, _: u64, _: &[u8]) -> Option<ConfigChange> {
            let mut current = self.current.lock().unwrap();
            let from = self.places[*current];
            *current ^= 1;
            let to = self.places[*current];
            Some(ConfigChange::MoveMmio { from, to })
        }
    }

    #[test]
    fn devices_can_change_the_configuration_from_many_threads() {
        const THREADS: u64 = 4;
        const MOVES: u32 = 500;
        let (bus, mut editor) = bus();
        let places = |i: u64| [A + i * 0x1000, B + i * 0x1000];
        for i in 0..THREADS {
            let mover = Mover {
                places: places(i),
                current: Mutex::new(0),
            };
            editor
                .add_mmio(places(i)[0], 0x1000, Arc::new(mover))
                .unwrap();
        }
        let (handle, control) = Control::new(editor);
        let ended = spawn(move || control.run());

        let finished: Vec<_> = (0..THREADS)
            .map(|i| {
                let (bus, handle) = (bus.clone(), handle.clone());
                spawn(move || {
                    for n in 0..MOVES {
                        let here = places(i)[n as usize % 2];
                        let there = places(i)[(n as usize + 1) % 2];
                        let change = bus.mmio_write(here, &[0]).expect("the device is here");
                        assert_eq!(handle.request(change), Outcome::Done);
                        assert_eq!(read(&bus, here), 0xff);
                        assert_ne!(read(&bus, there), 0xff);
                        // Use the devices, and their locks, of the other threads too.
                        for other in 0..THREADS {
                            read(&bus, places(other)[0]);
                        }
                    }
                })
            })
            .collect();
        for thread in finished {
            thread.recv_timeout(TIMEOUT).expect("no deadlock or panic");
        }
        drop(handle);
        assert_eq!(ended.recv_timeout(TIMEOUT), Ok(ControlEnd::Unused));
    }

    #[test]
    fn a_refused_change_is_reported() {
        let (bus, mut editor) = bus();
        editor.add_mmio(A, 0x1000, Arc::new(Constant(3))).unwrap();
        let (handle, control) = Control::new(editor);
        spawn(move || control.run());

        let change = ConfigChange::MoveMmio { from: A, to: 0 };
        let outcome = spawn(move || handle.request(change));
        let outcome = outcome.recv_timeout(TIMEOUT).unwrap();
        assert!(matches!(
            outcome,
            Outcome::Failed(BusError::NotForDevices(_))
        ));
        assert_eq!(read(&bus, A), 3);
    }

    #[test]
    fn a_reset_and_a_power_off_end_every_request() {
        for (change, end) in [
            (ConfigChange::Reset, ControlEnd::ResetRequested),
            (ConfigChange::PowerOff, ControlEnd::PoweredOff),
        ] {
            ends_every_request(change, end);
        }
    }

    fn ends_every_request(change: ConfigChange, end: ControlEnd) {
        const THREADS: u64 = 8;
        let (_bus, editor) = bus();
        let (handle, control) = Control::new(editor);
        let sent = Arc::new(AtomicU64::new(0));
        let outcomes: Vec<_> = (0..THREADS)
            .map(|_| {
                let (handle, sent) = (handle.clone(), Arc::clone(&sent));
                spawn(move || {
                    sent.fetch_add(1, Ordering::SeqCst);
                    handle.request(change)
                })
            })
            .collect();
        while sent.load(Ordering::SeqCst) < THREADS {
            thread::yield_now();
        }
        let ended = spawn(move || control.run());
        assert_eq!(ended.recv_timeout(TIMEOUT), Ok(end));
        for outcome in outcomes {
            assert_eq!(outcome.recv_timeout(TIMEOUT), Ok(Outcome::Terminated));
        }
        // Requests after the end do not wait either.
        let late = spawn(move || handle.request(change));
        assert_eq!(late.recv_timeout(TIMEOUT), Ok(Outcome::Terminated));
    }
}
