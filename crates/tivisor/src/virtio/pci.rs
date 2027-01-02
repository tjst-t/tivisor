//! Connects a [`Backend`] to PCI: BAR, capabilities, interrupts and notifications (S-Q2).

use std::fmt;
use std::io;
use std::os::fd::BorrowedFd;
#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Instant;

use super::detached::{Detached, Kind};
use super::in_flight::KeepVm;
use super::registers::{self, QueueRegistersState, Registers, Start, Work, common};
use super::rng::Rng;
use super::state::MOST_QUEUES;
use super::thread::{self, DeviceThread, Signal};
use super::{BATCH, Backend, Description, Disk, Fault, IoTracker, Nic, Queues, Turn, VirtioState};
use crate::bus::ConfigChange;
use crate::config_space::{Bar, BarKind, ConfigSpace, Decoding, ExpressKind, Identity};
use crate::device_state::InvalidState;
use crate::devices::Health;
use crate::hotplug::{LeftOpen, NotDetachable};
use crate::ioapic::Msi;
use crate::memory::GuestMemory;
use crate::msix::{Msix, MsixPlace};
use crate::on_panic;
use crate::pci::{
    DeviceNotRestored, DeviceNotSaved, DeviceState, FailureReporter, FlushCompletion, IoCompletion,
    PciFunction, RecordedContent, Saveable, SlowOperations, StopCompletion,
};
use crate::range_map::AddressRange;
use crate::saved::DeviceKind;
use crate::virtqueue::{Batch, Queue, QueueOptions, QueueState, Ring};
use crate::vm::{Vm, VmKeepAlive};

const VENDOR: u16 = 0x1af4;
/// The device ID is this plus the device type.
const FIRST_DEVICE_ID: u16 = 0x1040;
/// The driver for disks on Windows has an entry for exactly this subsystem and revision. The
/// other drivers were not checked (S-Q1).
const SUBSYSTEM: u16 = 0x1100;
const REVISION: u8 = 1;

// The only BAR (D-30). Each part has a page of its own.
pub(super) const BAR: u8 = 0;
const BAR_SIZE: u64 = 0x1_0000;
const BAR_KIND: BarKind = BarKind::Memory64 { prefetchable: true };
pub(super) const COMMON: u64 = 0x0000;
pub(super) const ISR: u64 = 0x1000;
pub(super) const CONFIG: u64 = 0x2000;
pub(super) const NOTIFY: u64 = 0x3000;
pub(super) const PENDING_BITS: u64 = 0x4000;
pub(super) const VECTOR_TABLE: u64 = 0x8000;

/// Distance between the places for notifications of two queues.
pub(super) const NOTIFY_MULTIPLIER: u64 = 4;

/// All virtio capabilities are vendor-specific.
const CAPABILITY_ID: u8 = 0x09;
// Offsets in a virtio capability.
const CAPABILITY_BAR: usize = 4;
const CAPABILITY_OFFSET: usize = 8;
const CAPABILITY_LEN: usize = 12;
/// What follows the fields that all virtio capabilities have.
const CAPABILITY_EXTRA: usize = 16;

/// The PCI status register has this bit in its lower byte.
const PCI_STATUS: usize = 0x06;
const PCI_INTERRUPT_STATUS: u8 = 1 << 3;

/// Starts or ends that KVM signals an event when the guest writes to an address.
pub(super) type SetIoeventfd =
    Box<dyn Fn(u64, BorrowedFd<'_>, bool) -> io::Result<()> + Send + Sync>;

/// What a device needs from the VM.
pub(super) struct Host {
    pub(super) memory: Arc<GuestMemory>,
    /// Returns whether a vCPU accepted the message.
    pub(super) send_message: Box<dyn Fn(Msi) -> bool + Send + Sync>,
    pub(super) set_ioeventfd: SetIoeventfd,
    pub(super) keep_vm: KeepVm,
    /// The VM that `send_message` uses. Missing only in tests without one.
    pub(super) vm: Option<VmKeepAlive>,
    /// Whether the device is behind a root port, where it must say that it uses PCI Express.
    pub(super) behind_port: bool,
}

impl Host {
    pub(super) fn of(vm: &Vm) -> Self {
        let interrupts = vm.interrupts().clone();
        let vm_fd = vm.keep_alive();
        let keep_vm = Arc::new(vm_fd.clone());
        Self {
            vm: Some(vm.keep_alive()),
            memory: vm.ram(),
            send_message: Box::new(move |msi| interrupts.send_message(msi)),
            set_ioeventfd: Box::new(move |address, event, add| {
                vm_fd.set_ioeventfd(address, event, add)
            }),
            keep_vm,
            behind_port: false,
        }
    }

    fn behind_port(vm: &Vm) -> Self {
        Self {
            behind_port: true,
            ..Self::of(vm)
        }
    }
}

/// Whether the device works.
#[derive(Debug)]
enum State {
    /// The driver has not started the device, or the device has failed.
    Stopped,
    /// The driver has started the device, but the device may not access RAM yet (S-E7).
    Starting(Start),
    Running,
}

/// Whether the VM is stopped to save it. This is independent of [`State`].
enum Pause {
    /// It is not.
    Off,
    /// The device takes no more requests, but I/O can still be in flight.
    Stopping(StopCompletion),
    /// The device does not access RAM and sends no interrupts.
    Stopped,
}

/// Whether the host takes the file of the device back, although the guest still uses it (4.2 in
/// `07-hotplug.md`). This has nothing to do with [`Pause`]: the device works only if neither stops it, and
/// the end of one never ends the other.
enum Detach {
    No,
    /// The device takes no more requests, but I/O can still be in flight.
    Stopping(IoCompletion),
    /// The device does not access RAM. It can still continue as before. Unlike [`Pause`], this keeps no
    /// interrupt: the guest runs, and can know at once that its last requests have ended.
    Stopped,
    /// The device has another backend, whose requests all fail. This stays until the device is gone.
    Done,
}

/// Everything that the device thread and the control thread share.
struct Engine {
    backend: Box<dyn Backend>,
    queues: Queues,
    state: State,
    /// Whether the device may access RAM.
    bus_master: bool,
    pause: Pause,
    detach: Detach,
    /// A reset waits for the end of I/O.
    resetting: bool,
    /// The backend panicked in its reset. The device does not work again in this VM.
    unusable: bool,
    /// The device configuration, if it was changed while the VM is stopped. The driver sees it
    /// when the device continues.
    new_config: Option<Box<[u8]>>,
    /// The state came from another VM, and the device has not continued yet.
    restored: bool,
}

impl Engine {
    /// Whether somebody stops the device, or has stopped it.
    fn is_held(&self) -> bool {
        !matches!(self.pause, Pause::Off)
            || matches!(self.detach, Detach::Stopping(_) | Detach::Stopped)
    }

    /// Whether somebody waits until the device has stopped.
    fn is_stopping(&self) -> bool {
        matches!(self.pause, Pause::Stopping(_)) || matches!(self.detach, Detach::Stopping(_))
    }

    fn set_bus_master(&mut self, enabled: bool) {
        self.bus_master = enabled;
        for queue in self.queues.running() {
            queue.allow_access(enabled);
        }
    }
}

/// A lock that the device thread cannot keep to itself.
///
/// The thread takes the lock again right after it has released it, for as long as the guest
/// has requests. With one [`Mutex`], the control thread could lose against it for seconds,
/// and all other devices and the end of the VM would wait too (D-28).
struct EngineLock {
    /// Whoever waits for `engine` holds this, so that nobody else can come first. The device
    /// thread stops here until the control thread has had its turn.
    next: Mutex<()>,
    engine: Mutex<Engine>,
}

impl EngineLock {
    fn new(engine: Engine) -> Self {
        Self {
            next: Mutex::new(()),
            engine: Mutex::new(engine),
        }
    }

    /// Waits for one turn of the device thread at most, except by rare accident.
    fn lock(&self) -> MutexGuard<'_, Engine> {
        let _next = lock(&self.next);
        lock(&self.engine)
    }
}

/// Calls the backend. A panic is a fault of this device only.
fn contain<T>(f: impl FnOnce() -> T) -> Result<T, Fault> {
    on_panic::contain(f).ok_or(Fault::Bug)
}

/// Prepares the backend for the features of the driver, and makes a queue of each ring.
fn start_backend(
    backend: &mut dyn Backend,
    start: Start,
    operations: &mut SlowOperations,
    mut queue: impl FnMut(usize, Ring, QueueOptions) -> Result<Queue, Fault>,
) -> Result<Queues, Fault> {
    let Start { features, rings } = start;
    let result = contain(|| {
        backend.start(features, operations).map_err(Fault::Host)?;
        let queues = rings.into_iter().enumerate().map(|(index, ring)| {
            let limits = backend.queue_limits(index);
            let options = QueueOptions {
                event_index: features & super::EVENT_INDEX != 0,
                max_request: limits.max_request,
                budget: limits.budget,
            };
            ring.map(|ring| queue(index, ring, options)).transpose()
        });
        queues.collect()
    });
    let list = result.flatten()?;
    Ok(Queues { list, first: 0 })
}

/// The device without its PCI function. The device thread keeps it.
struct Core {
    /// First, because fields are dropped in this order. Whoever waits for the end of the VM
    /// looks for the RAM and for KVM, which `memory` and `msix` keep. The backend must have
    /// closed its files by then.
    engine: EngineLock,
    memory: Arc<GuestMemory>,
    msix: Msix,
    registers: Mutex<Registers>,
    signal: Signal,
    io: IoTracker,
    failures: Failures,
    /// See [`VirtioPci::after_giving_up_for_test`].
    #[cfg(test)]
    after_giving_up: Mutex<Option<AfterGivingUp>>,
    /// See [`VirtioPci::panic_in_next_reset_for_test`].
    #[cfg(test)]
    panic_in_reset: AtomicBool,
}

#[cfg(test)]
type AfterGivingUp = Box<dyn FnOnce(&dyn Backend) + Send>;

/// Where the device reports its failures. They can come before the control thread is known,
/// because a restore can find one.
///
/// One lock protects both, so a failure is never recorded after the record was read.
#[derive(Default)]
pub(super) struct Failures(Mutex<Record>);

#[derive(Default)]
struct Record {
    /// Why the device does not work now. The reporter forgets this once the operator knows it.
    current: Option<String>,
    reporter: Reporter,
}

enum Reporter {
    /// The last failure until now.
    Missing(Option<String>),
    Known(FailureReporter),
}

impl Default for Reporter {
    fn default() -> Self {
        Self::Missing(None)
    }
}

impl Failures {
    /// Also reports what has happened before. If there is a reporter already, it stays.
    pub(super) fn connect(&self, reporter: FailureReporter) {
        let mut record = lock(&self.0);
        let Reporter::Missing(last) = &mut record.reporter else {
            return;
        };
        if let Some(error) = last.take() {
            reporter.report(error);
        }
        record.reporter = Reporter::Known(reporter);
    }

    pub(super) fn report(&self, error: &dyn fmt::Display) {
        let mut record = lock(&self.0);
        let error = error.to_string();
        // First, so that whoever learns about it finds it here too.
        record.current = Some(error.clone());
        match &mut record.reporter {
            Reporter::Known(reporter) => reporter.report(error),
            Reporter::Missing(last) => *last = Some(error),
        }
    }

    /// The guest has reset the device.
    fn recovered(&self) {
        let mut record = lock(&self.0);
        record.current = None;
        match &mut record.reporter {
            Reporter::Known(reporter) => reporter.recovered(),
            Reporter::Missing(last) => *last = None,
        }
    }

    /// The backend tries its failed requests again.
    fn disk_tries_again(&self) {
        if let Reporter::Known(reporter) = &lock(&self.0).reporter {
            reporter.disk_tries_again();
        }
    }

    /// Why the device does not work now.
    fn current(&self) -> Option<String> {
        lock(&self.0).current.clone()
    }

    /// Whether another thread could change something now.
    #[cfg(test)]
    pub(super) fn is_unlocked(&self) -> bool {
        self.0.try_lock().is_ok()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Core {
    fn registers(&self) -> MutexGuard<'_, Registers> {
        lock(&self.registers)
    }

    /// Completes everything that waits for the end of I/O, if there is none.
    fn finish_io(&self, engine: &mut Engine) {
        if !self.io.is_waited_for() || self.io.has_io() {
            return;
        }
        if std::mem::take(&mut engine.resetting) {
            #[cfg(test)]
            assert!(
                !self.panic_in_reset.swap(false, Ordering::SeqCst),
                "asked to panic"
            );
            let result = contain(|| engine.backend.reset());
            // Their queues are gone.
            drop(self.io.take_ended());
            // The queues are gone, so nothing requests another interrupt.
            self.msix.discard_pending();
            match result {
                Ok(()) => {
                    self.failures.recovered();
                    // Only now may the guest see the end of the reset (S-Q4).
                    self.registers().reset();
                }
                Err(_) => self.fail_reset(engine),
            }
        }
        self.io.complete_waits();
    }

    /// The device does not work again in this VM, and the guest never sees the end of the reset.
    fn fail_reset(&self, engine: &mut Engine) {
        engine.unusable = true;
        self.registers().refuse_reset();
        self.failures.report(&Fault::ResetFailed);
    }

    fn start_if_allowed(&self, engine: &mut Engine, operations: &mut SlowOperations) {
        if !engine.bus_master || engine.is_held() {
            return;
        }
        let start = match std::mem::replace(&mut engine.state, State::Stopped) {
            State::Starting(start) => start,
            other => {
                engine.state = other;
                return;
            }
        };
        let backend = &mut *engine.backend;
        let result = start_backend(backend, start, operations, |_, ring, options| {
            Ok(Queue::start(ring, options))
        });
        match result {
            Ok(queues) => {
                engine.queues = queues;
                engine.state = State::Running;
                // The guest can have added requests already.
                self.signal.send();
            }
            Err(fault) => self.fail(engine, &fault),
        }
    }

    /// The state, if the device is stopped and the control thread has nothing left to do.
    fn state(&self) -> Result<VirtioState, DeviceNotSaved> {
        let engine = &mut *self.engine.lock();
        if !matches!(engine.pause, Pause::Stopped) {
            return Err(DeviceNotSaved::NotStopped);
        }
        let registers = self.registers().state();
        let registers = registers.filter(|_| !engine.resetting);
        let mut registers = registers.ok_or(DeviceNotSaved::Changing)?;
        let config_changed = engine.new_config.is_some();
        if let Some(config) = &engine.new_config {
            registers.config = config.to_vec();
        }
        let running = matches!(engine.state, State::Running);
        let rings = if running {
            let states = engine.queues.list.iter().map(|queue| match queue {
                Some(queue) => queue.state().map(Some),
                None => Some(None),
            });
            let states = states.collect::<Option<_>>();
            // A stopped device has no requests.
            states.ok_or(DeviceNotSaved::Bug)?
        } else {
            vec![None; registers.queues.len()]
        };
        let backend = contain(|| engine.backend.state()).ok().flatten();
        Ok(VirtioState {
            registers,
            config_changed,
            running,
            rings,
            vectors: self.msix.vectors(),
            // `VirtioPci::new` has got an answer.
            backend: backend.ok_or(DeviceNotSaved::Bug)?,
        })
    }

    /// Continues with a state. The registers in `space` are restored already. The device is
    /// stopped afterwards, and the guest does not allow it to access RAM until
    /// `enable_bus_master` is called.
    ///
    /// The guest can write the indexes in RAM, so positions that are not possible stop only
    /// this device (S-Q9).
    fn set_state(
        &self,
        space: &Mutex<ConfigSpace>,
        state: &VirtioState,
    ) -> Result<(), DeviceNotRestored> {
        // Names all fields, so that none can be forgotten.
        let VirtioState {
            registers,
            config_changed,
            running,
            rings,
            vectors,
            backend,
        } = state;
        let engine = &mut *self.engine.lock();
        engine.pause = Pause::Stopped;
        let check = contain(|| engine.backend.check_state(registers, backend));
        check.map_err(|fault| DeviceNotRestored::Host(fault.to_string()))??;
        engine.restored = true;
        self.msix.config_restored(space);
        self.msix.restore_vectors(vectors)?;
        let start = self.registers().set_state(&self.memory, registers)?;
        let has_ring = |(ring, queue): (&Option<_>, &QueueRegistersState)| {
            ring.is_some() == (*running && queue.enabled)
        };
        InvalidState::check(
            registers::DEVICE,
            &[
                (start.is_some() || !running, "a device that must not run"),
                (
                    rings.len() == registers.queues.len()
                        && rings.iter().zip(&registers.queues).all(has_ring),
                    "the positions of the queues",
                ),
            ],
        )?;
        if *config_changed {
            // The registers have it already, which nobody can see until the device continues.
            engine.new_config = Some(registers.config.as_slice().into());
        }
        match start {
            Some(start) if *running => self.restore_queues(engine, start, rings)?,
            Some(start) => engine.state = State::Starting(start),
            None if registers.status & registers::NEEDS_RESET != 0 => {
                self.failures
                    .report(&"the device had failed before the VM was saved");
            }
            None => {}
        }
        let set = contain(|| engine.backend.set_state(registers, backend));
        set.map_err(|fault| DeviceNotRestored::Host(fault.to_string()))??;
        Ok(())
    }

    fn restore_queues(
        &self,
        engine: &mut Engine,
        start: Start,
        rings: &[Option<QueueState>],
    ) -> Result<(), DeviceNotRestored> {
        // The guest did not cause this, so there is no limit for these operations.
        let operations = &mut SlowOperations::default();
        let backend = &mut *engine.backend;
        let result = start_backend(backend, start, operations, |index, ring, options| {
            let state = rings.get(index).and_then(Option::as_ref);
            // The caller has checked that there is one.
            let state = state.ok_or(Fault::Bug)?;
            Ok(Queue::restore(ring, options, state)?)
        });
        match result {
            Ok(queues) => {
                engine.queues = queues;
                engine.state = State::Running;
                for queue in engine.queues.running() {
                    queue.stop();
                }
                engine.set_bus_master(false);
            }
            Err(fault @ Fault::Violation(_)) => self.fail(engine, &fault),
            // The VM can continue on another host.
            Err(fault) => return Err(DeviceNotRestored::Host(fault.to_string())),
        }
        Ok(())
    }

    fn connect(&self, failures: FailureReporter) {
        self.engine.lock().backend.connect(&failures);
        self.failures.connect(failures);
    }

    /// Stops the device until the guest resets it (S-Q5). The driver gets an interrupt if it
    /// has set DRIVER_OK.
    fn fail(&self, engine: &mut Engine, fault: &Fault) {
        engine.state = State::Stopped;
        engine.queues = Queues::default();
        let started = {
            let mut registers = self.registers();
            registers.set_needs_reset();
            registers.status() & registers::DRIVER_OK != 0
        };
        if started {
            self.config_interrupt();
        }
        self.failures.report(fault);
    }

    /// Tells the driver that the configuration or the status has changed. Called with the
    /// lock of the engine.
    fn config_interrupt(&self) {
        let vector = {
            let mut registers = self.registers();
            registers.add_to_isr(registers::CONFIG_INTERRUPT);
            registers.config_vector()
        };
        self.msix.request(vector);
    }

    /// Sends the interrupts for all requests that were returned. Called with the lock of
    /// the engine.
    fn queue_interrupts(&self, queues: &mut Queues) {
        for (index, queue) in queues.list.iter_mut().enumerate() {
            if queue.as_mut().is_some_and(Queue::needs_interrupt) {
                self.queue_interrupt(index);
            }
        }
    }

    /// Called with the lock of the engine.
    fn queue_interrupt(&self, index: usize) {
        let vector = self.registers().queue_vector(index);
        if !self.msix.request(vector) {
            self.registers().add_to_isr(registers::QUEUE_INTERRUPT);
        }
    }

    /// Changes the device configuration and tells the driver, if it has started the device.
    /// While the device is stopped, the change waits, because it would be missing in what was
    /// saved already.
    fn change_config(&self, change: impl FnOnce(&mut [u8])) {
        self.contained(&mut self.engine.lock(), |engine| {
            if !engine.is_held() {
                self.change_config_now(change);
            } else {
                let old = || self.registers().config().into();
                change(engine.new_config.get_or_insert_with(old));
            }
        });
    }

    /// Called with the lock of the engine.
    fn change_config_now(&self, change: impl FnOnce(&mut [u8])) {
        let started = {
            let mut registers = self.registers();
            registers.change_config(change);
            registers.status() & registers::DRIVER_OK != 0
        };
        if started {
            self.config_interrupt();
        }
    }

    /// Does what the driver asked for with the status register.
    fn apply_registers(
        &self,
        operations: &mut SlowOperations,
        wait_for_io: &mut dyn FnMut() -> IoCompletion,
    ) {
        // Usually there is nothing to do. Then this must not wait for the device thread.
        // Only the control thread takes work out, so none is lost.
        if !self.registers().has_work() {
            return;
        }
        let engine = &mut *self.engine.lock();
        // This is also called for changes of other devices while the reset waits. A second
        // write of 0 waits for the same reset.
        if engine.resetting {
            return;
        }
        let work = self.registers().work();
        match work {
            None => {}
            Some(Work::Start(start)) => {
                engine.state = State::Starting(start);
                self.contained(engine, |engine| self.start_if_allowed(engine, operations));
            }
            Some(Work::Reset) if engine.unusable => self.registers().refuse_reset(),
            Some(Work::Reset) => {
                engine.state = State::Stopped;
                engine.queues = Queues::default();
                engine.resetting = true;
                self.wait_for_end(engine, |io| io.wait(wait_for_io()));
            }
        }
    }

    fn enable_bus_master(&self, operations: &mut SlowOperations) {
        let engine = &mut *self.engine.lock();
        self.contained(engine, |engine| {
            engine.set_bus_master(true);
            self.allow_interrupts(engine);
            self.start_if_allowed(engine, operations);
        });
        // Notifications and the ends of I/O had no effect until now.
        self.signal.send();
    }

    fn disable_bus_master(&self, io: IoCompletion) {
        let engine = &mut *self.engine.lock();
        engine.set_bus_master(false);
        self.allow_interrupts(engine);
        self.wait_for_end(engine, |tracker| tracker.wait(io));
    }

    fn vm_ended(&self, work: IoCompletion) {
        let engine = &mut *self.engine.lock();
        engine.set_bus_master(false);
        self.allow_interrupts(engine);
        self.wait_for_end(engine, |tracker| tracker.end(work));
    }

    /// Lets somebody wait for the end of the I/O, and completes that if there is none.
    ///
    /// `begin` tells the tracker who waits. It is not contained, because a vCPU would wait forever
    /// if a panic dropped its [`IoCompletion`] before that.
    fn wait_for_end(&self, engine: &mut Engine, begin: impl FnOnce(&IoTracker)) {
        begin(&self.io);
        self.contained(engine, |engine| {
            self.give_up_waiting(engine);
            self.finish_io(engine);
        });
    }

    /// Call this after somebody has begun to wait for the end of the I/O ([`IoTracker::wait`],
    /// [`IoTracker::end`]), and not before. A thread of the backend can have a request that needs
    /// something else first, but does not wait for it yet. In this order, the thread either finds
    /// that somebody waits, and puts the request back itself, or it was early enough for this. In
    /// the other order, both could miss it, and whoever waits would also wait for the other thing.
    fn give_up_waiting(&self, engine: &mut Engine) {
        if let Err(fault) = contain(|| engine.backend.give_up_waiting()) {
            self.fail(engine, &fault);
        }
        #[cfg(test)]
        {
            let act = lock(&self.after_giving_up).take();
            act.into_iter().for_each(|act| act(&*engine.backend));
        }
    }

    /// Sends the pending interrupts, if that is allowed now.
    fn allow_interrupts(&self, engine: &Engine) {
        self.msix
            .set_bus_master(engine.bus_master && !matches!(engine.pause, Pause::Stopped));
    }

    /// Passes the requests whose I/O has ended to their queues, and from there to the guest if
    /// the device may access RAM. The interrupts are sent later.
    fn return_ended(&self, queues: &mut Queues) -> Result<(), Fault> {
        for ended in self.io.take_ended() {
            queues.end_io(ended)?;
        }
        for queue in queues.running() {
            queue.complete_ended()?;
        }
        Ok(())
    }

    fn stop(&self, stopped: StopCompletion) {
        let engine = &mut *self.engine.lock();
        let was_held = engine.is_held();
        engine.pause = Pause::Stopping(stopped);
        self.stop_also(engine, was_held);
    }

    /// Stops the device, unless somebody else does that already or has done it.
    fn stop_also(&self, engine: &mut Engine, was_held: bool) {
        self.io.set_stopping(true);
        self.contained(engine, |engine| match was_held {
            false => self.begin_stop(engine),
            // The device thread does the rest if there still is I/O.
            true => self.finish_stop(engine),
        });
    }

    /// Stops the device, so that the host can take its file back ([`Self::detach`]). `stopped` is
    /// complete when that is possible.
    fn begin_detach(&self, stopped: IoCompletion) {
        let engine = &mut *self.engine.lock();
        let was_held = engine.is_held();
        engine.detach = Detach::Stopping(stopped);
        self.stop_also(engine, was_held);
    }

    /// The device works as before, with what the guest has written to its registers in the meantime. This
    /// has no effect after [`Self::detach`].
    fn cancel_detach(&self, operations: &mut SlowOperations) {
        let engine = &mut *self.engine.lock();
        if matches!(engine.detach, Detach::Stopping(_) | Detach::Stopped) {
            engine.detach = Detach::No;
            self.go_on(engine, operations);
        }
    }

    /// Replaces the backend and lets the device continue: from now on, all of its requests fail. Returns the
    /// old backend, or `None` if the device has not stopped for this.
    ///
    /// Only the backend begins I/O, and only with the lock of the engine. There is none now, and the
    /// results are with the guest. So nothing of the old backend can come later, except signals to the
    /// device thread, which only make it look at the queues.
    fn detach(&self, kind: Kind, operations: &mut SlowOperations) -> Option<Box<dyn Backend>> {
        let engine = &mut *self.engine.lock();
        if !matches!(engine.detach, Detach::Stopped) || self.io.has_work() {
            return None;
        }
        let old = std::mem::replace(&mut engine.backend, Box::new(Detached::new(kind)));
        engine.detach = Detach::Done;
        // Without the file, nobody can try the failed requests again. They are lost with the old backend.
        *self.io.failed_io() = None;
        if kind == Kind::Nic {
            let config = || self.registers().config().into();
            Nic::disconnect(engine.new_config.get_or_insert_with(config));
        }
        self.go_on(engine, operations);
        Some(old)
    }

    /// Stops the backend and the queues. If I/O is in flight, the device thread does the rest.
    fn begin_stop(&self, engine: &mut Engine) {
        if matches!(engine.state, State::Running) {
            // As in `run`, nothing begins while a vCPU waits for the end of I/O.
            let may_begin = engine.bus_master && !self.io.is_waited_for();
            let Engine {
                backend, queues, ..
            } = engine;
            for queue in queues.running() {
                queue.stop();
            }
            let result = contain(|| backend.stop(queues, may_begin));
            self.queue_interrupts(queues);
            if let Err(fault) = result.flatten() {
                self.fail(engine, &fault);
            }
        }
        self.finish_io(engine);
        self.finish_stop(engine);
    }

    /// Completes a stop if no I/O is in flight and nothing else changes on the host. Before
    /// that, this completes everything that waits for the end of I/O (S-Q9).
    fn finish_stop(&self, engine: &mut Engine) {
        if !engine.is_stopping() || self.io.has_work() {
            return;
        }
        // The last I/O can have ended after the caller has done this. Without the lock of the
        // engine, no other can begin and nobody can begin to wait, so nobody waits after this.
        self.finish_io(engine);
        if matches!(engine.state, State::Running) {
            let queues = &mut engine.queues;
            let mut result = self.return_ended(queues);
            self.queue_interrupts(queues);
            // The backend has forgotten a request. The guest would wait for it forever.
            if result.is_ok() && queues.running().any(|queue| queue.stop() != 0) {
                result = Err(Fault::Bug);
            }
            if let Err(fault) = result {
                self.fail(engine, &fault);
            }
        }
        let pause = match &engine.pause {
            Pause::Stopping(_) => std::mem::replace(&mut engine.pause, Pause::Stopped),
            _ => Pause::Off,
        };
        let detach = match &engine.detach {
            Detach::Stopping(_) => std::mem::replace(&mut engine.detach, Detach::Stopped),
            _ => Detach::No,
        };
        self.allow_interrupts(engine);
        if let Pause::Stopping(stopped) = pause {
            stopped.complete();
        }
        if let Detach::Stopping(stopped) = detach {
            stopped.complete();
        }
    }

    fn flush(&self, done: FlushCompletion) {
        let engine = &mut *self.engine.lock();
        // Whoever ends the VM knows already what is left to wait for.
        if self.io.has_ended() {
            return done.vm_ended();
        }
        // After a panic, `done` is gone, so the save fails.
        let _ = contain(|| engine.backend.flush(done));
    }

    fn resume(&self, operations: &mut SlowOperations) {
        let engine = &mut *self.engine.lock();
        engine.pause = Pause::Off;
        self.go_on(engine, operations);
    }

    /// Continues after somebody has stopped the device, unless somebody else still does.
    fn go_on(&self, engine: &mut Engine, operations: &mut SlowOperations) {
        if engine.is_held() {
            return;
        }
        self.io.set_stopping(false);
        engine.queues.running().for_each(Queue::resume);
        // Also after a panic below, this belongs only to this start.
        let restored = std::mem::take(&mut engine.restored);
        // Each step is contained alone. The guest sees the new configuration also if the device
        // fails before, and it does not stay here, where it could replace a later one.
        self.contained(engine, |engine| {
            self.allow_interrupts(engine);
            if restored {
                // An interrupt can have been lost with the old VM. The driver looks at its queues
                // again, also if it wants no interrupts (S-L2). The list is empty if the device
                // does not run.
                for (index, _) in (0..).zip(&engine.queues.list).filter(|(_, q)| q.is_some()) {
                    self.queue_interrupt(index);
                }
            }
        });
        if let Some(config) = engine.new_config.take() {
            self.contained(engine, |_| {
                self.change_config_now(|old| old.copy_from_slice(&config));
            });
        }
        self.contained(engine, |engine| self.start_if_allowed(engine, operations));
        // Notifications and the ends of I/O had no effect until now.
        self.signal.send();
    }

    /// Ends all use of the queues, because the VM is gone. This does not wait for I/O.
    fn close(&self) {
        let mut engine = self.engine.lock();
        // Whoever waits for a stop gives up.
        engine.pause = Pause::Stopped;
        engine.state = State::Stopped;
        engine.queues = Queues::default();
        self.io.close();
    }
}

impl thread::Work for Core {
    fn run(&self) -> bool {
        let has_more = self.contained(&mut self.engine.lock(), |engine| self.turn(engine));
        has_more.unwrap_or(false)
    }
}

impl Core {
    /// Does something with the device. A panic is a failure of this device only, also outside of the
    /// backend, for example while an interrupt is sent. The caller has to go on: others wait for
    /// what the device thread does at the end of I/O, and the control thread and whoever stops the
    /// devices also work for the other devices.
    ///
    /// Everything that uses the engine of a running VM needs this, except [`Self::flush`] and
    /// [`Self::state`]: they contain only the backend, and a panic makes the save fail. The interrupt
    /// that a vCPU sends when the guest unmasks a vector does not use the engine, and is not contained.
    /// `None` after a panic.
    fn contained<T>(&self, engine: &mut Engine, f: impl FnOnce(&mut Engine) -> T) -> Option<T> {
        let was_resetting = engine.resetting;
        match contain(|| f(engine)) {
            Ok(result) => Some(result),
            Err(fault) => {
                self.fail_after_panic(engine, was_resetting, &fault);
                None
            }
        }
    }

    /// The device fails, and completes what others wait for as soon as there is no I/O.
    fn fail_after_panic(&self, engine: &mut Engine, was_resetting: bool, fault: &Fault) {
        // The same can panic again. Each step does what it can without the others.
        if was_resetting && !engine.resetting {
            // Nobody knows how much of the reset was done.
            let _ = contain(|| self.fail_reset(engine));
        } else if contain(|| self.fail(engine, fault)).is_err() {
            // The interrupt for the driver comes before the report.
            let _ = contain(|| self.failures.report(fault));
        }
        let _ = contain(|| self.finish_io(engine));
        let _ = contain(|| self.finish_stop(engine));
    }

    /// One turn of the device thread. Returns whether there is more to do.
    fn turn(&self, engine: &mut Engine) -> bool {
        self.finish_io(engine);
        self.finish_stop(engine);
        if engine.is_held() {
            return false;
        }
        // While a vCPU waits for the end of I/O, no other I/O begins, although the guest may
        // have allowed it again. Otherwise there could always be some, and it would wait
        // forever. The signal for the end of the I/O brings the thread back here.
        if self.io.is_waited_for() {
            return false;
        }
        if !engine.bus_master || !matches!(engine.state, State::Running) {
            return false;
        }
        let Engine {
            backend, queues, ..
        } = engine;
        queues.next_turn();
        let mut batch = Batch::new(BATCH);
        // The reset of the device gives the backend a new start, also after a panic.
        let result = self
            .return_ended(queues)
            .and_then(|()| contain(|| backend.process(queues, &mut batch)).flatten());
        self.queue_interrupts(queues);
        match result {
            Ok(turn) => turn == Turn::Again,
            Err(fault) => {
                self.fail(engine, &fault);
                false
            }
        }
    }
}

/// A virtio device as a PCI function.
pub struct VirtioPci {
    core: Arc<Core>,
    space: Mutex<ConfigSpace>,
    /// Offset of the capability for accesses through the configuration space.
    window: usize,
    config_len: u64,
    queue_count: u64,
    set_ioeventfd: SetIoeventfd,
    /// How many queues, from the first, KVM reports notifications for.
    ioeventfds: Mutex<u64>,
    /// Whether the backend can be saved.
    has_state: bool,
    /// The number of the kind of device in the virtio standard.
    device_type: u16,
    /// What has the file of the device, if it has one. It exists longer than the VM. `None` also after the
    /// host has taken the file back.
    source: Mutex<Option<Source>>,
    detached_since: OnceLock<Instant>,
    /// The last one, because its end waits for the threads.
    threads: Mutex<Threads>,
}

/// See [`VirtioPci::threads`].
struct Threads {
    current: DeviceThread,
    /// The one that will replace it, because that one uses the tap. It does nothing yet.
    next: Option<DeviceThread>,
}

/// See [`VirtioPci::source`].
pub(super) enum Source {
    Disk(Disk),
    Nic(Nic),
}

impl fmt::Debug for VirtioPci {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VirtioPci")
            .field("registers", &self.core.registers)
            .finish_non_exhaustive()
    }
}

impl VirtioPci {
    /// The BARs of every device, with the number. So the addresses for one are known before it exists.
    pub(crate) const ONLY_BAR: (u8, Bar) = (
        BAR,
        Bar {
            kind: BAR_KIND,
            size: BAR_SIZE,
        },
    );

    /// A device that gives the guest random numbers of the host.
    pub fn rng(vm: &Vm) -> io::Result<Arc<Self>> {
        Self::new(Host::of(vm), &Rng::description(), |signal, _| {
            Ok(Box::new(Rng::new(signal)?))
        })
    }

    /// A disk. Nobody else may use it at the same time, also not the last VM: see
    /// [`Machine::wait_until_unused`](crate::machine::Machine::wait_until_unused).
    ///
    /// Fails if the VM has it already, also if that device was removed but its file is not closed yet.
    pub fn disk(vm: &Vm, disk: &Disk) -> io::Result<Arc<Self>> {
        Self::disk_at(vm, disk, Host::of(vm))
    }

    /// The same as a function of a device behind a root port
    /// ([`PciRoot::add_behind_port`](crate::pci::PciRoot::add_behind_port)).
    pub fn disk_behind_port(vm: &Vm, disk: &Disk) -> io::Result<Arc<Self>> {
        Self::disk_at(vm, disk, Host::behind_port(vm))
    }

    fn disk_at(vm: &Vm, disk: &Disk, host: Host) -> io::Result<Arc<Self>> {
        vm.disks().add(disk)?;
        let device = disk.connect(|description, create| Self::new(host, description, create));
        if device.is_err() {
            // The caller can try again.
            vm.disks().remove(disk);
        }
        device
    }

    /// A network interface. As with a disk, only one VM may use it at a time.
    ///
    /// Fails if the VM has it already, or if it does not have the same
    /// [`OffloadLimit`](super::OffloadLimit) as the others.
    pub fn nic(vm: &Vm, nic: &Nic) -> io::Result<Arc<Self>> {
        Self::nic_at(vm, nic, Host::of(vm))
    }

    /// The same as a function of a device behind a root port, as [`Self::disk_behind_port`].
    pub fn nic_behind_port(vm: &Vm, nic: &Nic) -> io::Result<Arc<Self>> {
        Self::nic_at(vm, nic, Host::behind_port(vm))
    }

    fn nic_at(vm: &Vm, nic: &Nic, host: Host) -> io::Result<Arc<Self>> {
        vm.nics().add(nic)?;
        let device = nic.connect(|description, create| Self::new(host, description, create));
        if device.is_err() {
            // The caller can try again.
            vm.nics().remove(nic);
        }
        device
    }

    /// Called once, as soon as the device exists.
    pub(super) fn set_source(&self, source: Source) {
        let old = lock(&self.source).replace(source);
        debug_assert!(old.is_none(), "a device has only one file");
    }

    /// Changes the device configuration and tells the driver ([`Core::change_config`]).
    pub(super) fn change_config(&self, change: impl FnOnce(&mut [u8])) {
        self.core.change_config(change);
    }

    /// Creates a device. `create` builds its backend, which can keep the signal and the
    /// tracker.
    ///
    /// Panics if the description is not possible: at least one queue is needed, and at most
    /// [`MOST_QUEUES`], because the state of all devices must fit into the file of a saved VM.
    pub(super) fn new(
        host: Host,
        description: &Description,
        create: impl FnOnce(Signal, IoTracker) -> io::Result<Box<dyn Backend>>,
    ) -> io::Result<Arc<Self>> {
        const PAGE: u64 = 0x1000;
        let config_len = description.config.len() as u64;
        assert!((4..=PAGE).contains(&config_len));
        let queue_count = description.queue_sizes.len();
        assert!(
            (1..=MOST_QUEUES).contains(&queue_count),
            "a device with {queue_count} queues"
        );
        let queue_count = queue_count as u64;
        // One for each queue and one for changes of the configuration.
        let vectors = queue_count as u16 + 1;

        let mut space = ConfigSpace::new(&Identity {
            vendor: VENDOR,
            device: FIRST_DEVICE_ID + description.device_type,
            revision: REVISION,
            class: description.class,
            subsystem_vendor: VENDOR,
            subsystem: SUBSYSTEM,
        });
        let (number, bar) = Self::ONLY_BAR;
        space.add_bar(number, bar);
        // The guest sees the order, so it must stay as it is.
        let multiplier = (NOTIFY_MULTIPLIER as u32).to_le_bytes();
        let notify_len = queue_count * NOTIFY_MULTIPLIER;
        add_capability(&mut space, 1, COMMON, common::LEN, &[]);
        add_capability(&mut space, 2, NOTIFY, notify_len, &multiplier);
        add_capability(&mut space, 3, ISR, 1, &[]);
        add_capability(&mut space, 4, CONFIG, config_len, &[]);
        let window = add_capability(&mut space, 5, 0, 0, &[0; 4]);
        space.make_writable(window + CAPABILITY_BAR, [0xff]);
        space.make_writable(window + CAPABILITY_OFFSET, [0xff; 12]);
        let place = MsixPlace {
            bar: BAR,
            table: VECTOR_TABLE as u32,
            pending_bits: PENDING_BITS as u32,
        };
        let msix = Msix::with_sender(host.send_message, &mut space, vectors, place);
        if host.behind_port {
            // The last one, so that the others are where they are on bus 0.
            space.make_express(ExpressKind::Endpoint);
        }

        let signal = Signal::new()?;
        let io = IoTracker::new(signal.clone(), host.keep_vm);
        let core = Arc::new({
            Core {
                engine: EngineLock::new(Engine {
                    backend: create(signal.clone(), io.clone())?,
                    queues: Queues::default(),
                    state: State::Stopped,
                    bus_master: false,
                    pause: Pause::Off,
                    detach: Detach::No,
                    resetting: false,
                    unusable: false,
                    new_config: None,
                    restored: false,
                }),
                memory: host.memory,
                msix,
                registers: Mutex::new(Registers::new(description, vectors)),
                signal: signal.clone(),
                io,
                failures: Failures::default(),
                #[cfg(test)]
                after_giving_up: Mutex::default(),
                #[cfg(test)]
                panic_in_reset: AtomicBool::new(false),
            }
        });
        let (has_state, tap) = {
            let engine = core.engine.lock();
            (engine.backend.state().is_some(), engine.backend.tap())
        };
        let thread = DeviceThread::start(Arc::clone(&core) as _, signal, tap, host.vm)?;
        Ok(Arc::new(Self {
            has_state,
            device_type: description.device_type,
            source: Mutex::default(),
            detached_since: OnceLock::new(),
            core,
            space: Mutex::new(space),
            window,
            config_len,
            queue_count,
            set_ioeventfd: host.set_ioeventfd,
            ioeventfds: Mutex::new(0),
            threads: Mutex::new(Threads {
                current: thread,
                next: None,
            }),
        }))
    }

    /// The number of interrupts that no vCPU accepted ([`Msix::lost_messages`]).
    pub fn lost_messages(&self) -> u64 {
        self.core.msix.lost_messages()
    }

    /// The state of each queue, or `None` for one that is not enabled. Empty if the device
    /// does not run.
    ///
    /// Panics if the device is not stopped.
    #[cfg(test)]
    pub(super) fn queue_states(&self) -> Vec<Option<crate::virtqueue::QueueState>> {
        let engine = self.core.engine.lock();
        assert!(matches!(engine.pause, Pause::Stopped));
        let states = engine.queues.list.iter();
        states
            .map(|queue| Some(queue.as_ref()?.state().expect("the queue is stopped")))
            .collect()
    }

    /// Whether the VM stops the device, and whether the host takes its file back. Both are true from the
    /// beginning, also while the device still waits for its I/O.
    #[cfg(test)]
    pub(super) fn stops_for_test(&self) -> (bool, bool) {
        let engine = self.core.engine.lock();
        let by_vm = !matches!(engine.pause, Pause::Off);
        (by_vm, !matches!(engine.detach, Detach::No))
    }

    /// Does what the device thread does after a signal, until there is nothing more to do.
    #[cfg(test)]
    pub(super) fn run_for_test(&self) {
        while thread::Work::run(&*self.core) {}
    }

    /// Whether the host has another thread for the device ([`DeviceThread::without_tap`]).
    #[cfg(test)]
    pub(super) fn refuse_next_thread_for_test(&self, refuses: bool) {
        lock(&self.threads).current.refuse_next_for_test(refuses);
    }

    #[cfg(test)]
    pub(super) fn has_next_thread_for_test(&self) -> bool {
        lock(&self.threads).next.is_some()
    }

    /// While the result exists, the device thread does nothing.
    #[cfg(test)]
    pub(super) fn block_thread_for_test(&self) -> impl Drop + use<> {
        lock(&self.threads).current.block_for_test()
    }

    /// Calls `act` once, right after the backend has put back the requests that would end only
    /// after something else.
    #[cfg(test)]
    pub(super) fn after_giving_up_for_test(&self, act: impl FnOnce(&dyn Backend) + Send + 'static) {
        *lock(&self.core.after_giving_up) = Some(Box::new(act));
    }

    /// The next reset panics once, but not in the backend.
    #[cfg(test)]
    pub(super) fn panic_in_next_reset_for_test(&self) {
        self.core.panic_in_reset.store(true, Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(super) fn waiting_for_flush_for_test(&self) -> usize {
        self.core.engine.lock().backend.waiting_for_flush()
    }

    #[cfg(test)]
    pub(crate) fn io_for_test(&self) -> &IoTracker {
        &self.core.io
    }

    #[cfg(test)]
    pub(super) fn memory_for_test(&self) -> &Arc<GuestMemory> {
        &self.core.memory
    }

    /// Finds the part of the BAR that contains the whole access, and the offset in there.
    /// The parts for MSI-X are not included.
    fn find(&self, offset: u64, len: usize) -> Option<(Part, u64)> {
        let end = offset.checked_add(len as u64)?;
        [
            (Part::Common, COMMON, common::LEN),
            (Part::Isr, ISR, 1),
            (Part::Config, CONFIG, self.config_len),
            (Part::Notify, NOTIFY, self.queue_count * NOTIFY_MULTIPLIER),
        ]
        .into_iter()
        .find(|&(_, start, len)| offset >= start && end <= start + len)
        .map(|(part, start, _)| (part, offset - start))
    }

    fn read_part(&self, part: Part, offset: u64, data: &mut [u8]) {
        let mut registers = self.core.registers();
        match part {
            Part::Common => registers.read_common(offset, data),
            Part::Isr => data.fill(registers.take_isr()),
            Part::Config => registers.read_config(offset, data),
            Part::Notify => {}
        }
    }

    fn write_part(&self, part: Part, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        match part {
            Part::Common => {
                let mut registers = self.core.registers();
                match registers.write_common(&self.core.memory, offset, data) {
                    Ok(work) => return work.then_some(ConfigChange::UpdatePci(None)),
                    Err(violation) => {
                        // The device has not started, so nothing has to stop, and no
                        // interrupt is allowed.
                        registers.set_needs_reset();
                        // With the lock, so that this does not come after a reset by another
                        // vCPU, which ends the failure.
                        self.core.failures.report(&Fault::from(violation));
                    }
                }
            }
            Part::Notify => self.core.signal.send(),
            // The driver cannot change anything in the device configuration.
            Part::Isr | Part::Config => {}
        }
        None
    }

    /// The place that the window in the configuration space shows, if it is allowed. The
    /// last value is the number of bytes.
    fn window_target(&self, space: &ConfigSpace) -> Option<(Part, u64, usize)> {
        let [bar] = space.get(self.window + CAPABILITY_BAR);
        let field = |at| u32::from_le_bytes(space.get(self.window + at));
        let offset = u64::from(field(CAPABILITY_OFFSET));
        let len = field(CAPABILITY_LEN) as usize;
        if bar != BAR || !matches!(len, 1 | 2 | 4) || !offset.is_multiple_of(len as u64) {
            return None;
        }
        let (part, offset) = self.find(offset, len)?;
        Some((part, offset, len))
    }

    /// Whether an access in the configuration space touches the data of the window. Accesses
    /// never cross a multiple of 4.
    fn is_window(&self, offset: usize) -> bool {
        offset / 4 * 4 == self.window + CAPABILITY_EXTRA
    }
}

impl Drop for VirtioPci {
    fn drop(&mut self) {
        // I/O that is in flight keeps what it needs.
        self.core.close();
    }
}

/// The parts of the BAR that virtio capabilities describe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    Common,
    Isr,
    Config,
    Notify,
}

/// Adds a virtio capability for a part of the BAR. Returns its offset.
fn add_capability(space: &mut ConfigSpace, kind: u8, offset: u64, len: u64, extra: &[u8]) -> usize {
    // Without the ID and the pointer to the next one, which `space` adds.
    let mut body = vec![(CAPABILITY_EXTRA + extra.len()) as u8, kind, BAR, 0, 0, 0];
    body.extend((offset as u32).to_le_bytes());
    body.extend((len as u32).to_le_bytes());
    body.extend(extra);
    space.add_capability(CAPABILITY_ID, &body)
}

impl PciFunction for VirtioPci {
    fn config_read(&self, offset: usize, data: &mut [u8]) {
        let space = lock(&self.space);
        space.read(offset, data);
        if (offset..offset + data.len()).contains(&PCI_STATUS)
            && self.core.registers().isr() != 0
            && !self.core.msix.is_enabled_in(&space)
        {
            data[PCI_STATUS - offset] |= PCI_INTERRUPT_STATUS;
        }
        if !self.is_window(offset) {
            return;
        }
        let Some((part, at, len)) = self.window_target(&space) else {
            data.fill(0xff);
            return;
        };
        // The bytes after the length keep what the guest wrote.
        let mut window: [u8; 4] = space.get(self.window + CAPABILITY_EXTRA);
        drop(space);
        window[..len].fill(0xff);
        self.read_part(part, at, &mut window[..len]);
        data.copy_from_slice(&window[offset % 4..][..data.len()]);
    }

    fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
        let mut space = lock(&self.space);
        let change = space.write(offset, data);
        if !self.is_window(offset) {
            drop(space);
            self.core
                .msix
                .config_written(&self.space, offset, data.len());
            return change;
        }
        // Nothing else is in these four bytes, so `change` is `None`.
        let (part, at, len) = self.window_target(&space)?;
        let window: [u8; 4] = space.get(self.window + CAPABILITY_EXTRA);
        drop(space);
        self.write_part(part, at, &window[..len])
    }

    fn decoding(&self) -> Decoding {
        lock(&self.space).decoding()
    }

    fn bar_read(&self, bar: u8, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        if !self.core.msix.read(bar, offset, data)
            && let Some((part, at)) = self.find(offset, data.len())
        {
            self.read_part(part, at, data);
        }
        None
    }

    fn bar_write(&self, bar: u8, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        if self.core.msix.write(bar, offset, data) {
            return None;
        }
        let (part, at) = self.find(offset, data.len())?;
        self.write_part(part, at, data)
    }

    fn attach_bar(
        &self,
        _: u8,
        range: AddressRange,
        operations: &mut SlowOperations,
    ) -> io::Result<()> {
        let mut registered = lock(&self.ioeventfds);
        while *registered < self.queue_count {
            let address = range.start() + NOTIFY + *registered * NOTIFY_MULTIPLIER;
            operations.add(1);
            if (self.set_ioeventfd)(address, self.core.signal.as_fd(), true).is_err() {
                // The others reach `bar_write`, which does the same (S-E5).
                break;
            }
            *registered += 1;
        }
        Ok(())
    }

    fn detach_bar(
        &self,
        _: u8,
        range: AddressRange,
        operations: &mut SlowOperations,
    ) -> io::Result<()> {
        let mut registered = lock(&self.ioeventfds);
        while let Some(index) = registered.checked_sub(1) {
            let address = range.start() + NOTIFY + index * NOTIFY_MULTIPLIER;
            operations.add(1);
            (self.set_ioeventfd)(address, self.core.signal.as_fd(), false)?;
            *registered = index;
        }
        Ok(())
    }

    fn bars_attached(&self) {
        self.core.signal.send();
    }

    fn bus_master_enabled(&self, operations: &mut SlowOperations) {
        self.core.enable_bus_master(operations);
    }

    fn bus_master_disabled(&self, _: &mut SlowOperations, io: IoCompletion) {
        self.core.disable_bus_master(io);
    }

    fn vm_ended(&self, _: &mut SlowOperations, work: IoCompletion) {
        self.core.vm_ended(work);
    }

    fn apply_registers(
        &self,
        operations: &mut SlowOperations,
        wait_for_io: &mut dyn FnMut() -> IoCompletion,
    ) {
        self.core.apply_registers(operations, wait_for_io);
    }

    fn connect(&self, failures: FailureReporter) {
        self.core.connect(failures);
    }

    fn stop(&self, stopped: StopCompletion) {
        self.core.stop(stopped);
    }

    fn flush(&self, done: FlushCompletion) {
        self.core.flush(done);
    }

    fn resume(&self, operations: &mut SlowOperations) {
        self.core.resume(operations);
    }

    fn left_open(&self) -> Option<LeftOpen> {
        Some(match lock(&self.source).as_ref()? {
            Source::Disk(disk) => disk.left_open(),
            Source::Nic(nic) => nic.left_open(),
        })
    }

    fn begin_detach(&self, stopped: IoCompletion) -> Result<(), NotDetachable> {
        let has_tap = match lock(&self.source).as_ref() {
            None => return Err(NotDetachable::NoFile),
            Some(Source::Disk(_)) => false,
            Some(Source::Nic(_)) => true,
        };
        if has_tap {
            // First, because after a failure nothing has changed.
            let mut threads = lock(&self.threads);
            let next = threads.current.without_tap();
            threads.next = Some(next.map_err(NotDetachable::Host)?);
        }
        self.core.begin_detach(stopped);
        Ok(())
    }

    fn detached_since(&self) -> Option<Instant> {
        self.detached_since.get().copied()
    }

    fn cancel_detach(&self, operations: &mut SlowOperations) {
        self.core.cancel_detach(operations);
        // It has done nothing, so this does not wait for any work.
        drop(lock(&self.threads).next.take());
    }

    fn detach(&self, operations: &mut SlowOperations) -> Option<LeftOpen> {
        let mut source = lock(&self.source);
        let (backend, mut left) = match source.as_ref()? {
            Source::Disk(disk) => {
                let backend = disk.leave_device(|| self.core.detach(Kind::Disk, operations))?;
                (backend, disk.left_open())
            }
            Source::Nic(nic) => {
                let backend = nic.leave_device(|| self.core.detach(Kind::Nic, operations))?;
                (backend, nic.left_open())
            }
        };
        let _ = self.detached_since.set(Instant::now());
        // Only what is left has the file now.
        *source = None;
        let threads = &mut *lock(&self.threads);
        if let Some(next) = threads.next.take() {
            let start = next.starter();
            let old = std::mem::replace(&mut threads.current, next);
            old.ask_to_end();
            // They are never at work at the same time.
            left.do_first(move || drop(old));
            left.do_first(move || start.send());
        }
        left.do_first(move || drop(backend));
        Some(left)
    }

    fn oldest_io(&self) -> Option<Instant> {
        self.core.io.oldest_io()
    }

    fn failed_io(&self) -> Option<Instant> {
        self.core.io.failed_io().as_ref().map(|failed| failed.since)
    }

    fn retry_failed_io(&self) {
        let mut failed = self.core.io.failed_io();
        if failed.is_some() {
            self.core.failures.disk_tries_again();
        }
        let has_failed = failed.take().is_some();
        drop(failed);
        if has_failed {
            self.core.signal.send();
        }
    }

    fn health(&self) -> Health {
        if let Some(error) = self.core.failures.current() {
            return Health::Failed(error);
        }
        match &*self.core.io.failed_io() {
            Some(failed) => Health::Waits(failed.error.clone()),
            None => Health::Works,
        }
    }

    fn saveable(&self) -> Option<&dyn Saveable> {
        self.has_state.then_some(self)
    }
}

impl Saveable for VirtioPci {
    fn config_space(&self) -> &Mutex<ConfigSpace> {
        &self.space
    }

    fn kind(&self) -> Option<DeviceKind> {
        match self.device_type {
            Rng::DEVICE_TYPE => Some(DeviceKind::VirtioRng),
            Disk::DEVICE_TYPE => Some(DeviceKind::VirtioDisk),
            Nic::DEVICE_TYPE => Some(DeviceKind::VirtioNic),
            _ => None,
        }
    }

    fn state(&self) -> Result<DeviceState, DeviceNotSaved> {
        self.core.state().map(DeviceState::Virtio)
    }

    fn set_state(&self, state: &DeviceState) -> Result<(), DeviceNotRestored> {
        match state {
            DeviceState::Virtio(state) => self.core.set_state(&self.space, state),
            _ => Err(DeviceNotRestored::OtherKind),
        }
    }

    fn check_content(&self) -> Result<Option<RecordedContent>, DeviceNotRestored> {
        self.core.engine.lock().backend.check_content()
    }

    fn all_restored(&self) {
        self.core.engine.lock().backend.all_restored();
    }
}
