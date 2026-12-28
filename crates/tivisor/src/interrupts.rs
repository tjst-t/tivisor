//! Interrupts of devices (S-I1 to S-I4, D-1, D-2). [`crate::msix`] contains MSI-X.
//!
//! Devices use an [`IrqLine`] and do not see which parts of the interrupt controllers
//! are in KVM: the LAPICs are, the IOAPIC is not. KVM reports the EOI of a
//! level-triggered interrupt if its vector is the route of one of the reserved GSIs,
//! no matter how the interrupt was sent. Pin n of the IOAPIC always has GSI n.
//!
//! One lock protects the IOAPIC and the table of routes. It is held while a message is
//! sent, so that messages, routes and Remote IRR cannot get out of step. No code calls
//! a device while it holds the lock, so devices can use their lines at any time.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Instant;

use kvm_bindings::{
    KVM_IRQ_ROUTING_MSI, KvmIrqRouting, kvm_irq_routing_entry, kvm_irq_routing_entry__bindgen_ty_1,
    kvm_irq_routing_msi, kvm_msi,
};

use crate::address_map::IOAPIC;
use crate::bus::{BusEditor, BusError, ConfigChange, Device};
use crate::clock::ClockMoment;
use crate::ioapic::{self, Ioapic, MsiSink};
use crate::pm_timer::PmTimer;
use crate::seccomp::{self, Allowed};
use crate::vcpu_state::{LapicState, RestoredVcpus, StateAtClocks};
use crate::vm::{VmError, VmKeepAlive};

pub use crate::ioapic::{IoapicState, IoapicStateError, Msi, PinState};

/// Number of GSIs that KVM has to reserve for the IOAPIC (S-I3).
pub(crate) const RESERVED_GSIS: u64 = ioapic::PINS as u64;

/// Sends messages through KVM and owns the table of routes.
struct KvmMessages {
    vm: VmKeepAlive,
    routes: BTreeMap<u32, Msi>,
}

impl KvmMessages {
    /// Sets the route of `gsi`. KVM can only replace the whole table, which is slow, so
    /// a route that is already there is not written again.
    fn set_route(&mut self, gsi: u32, msi: Msi) -> Result<(), kvm_ioctls::Error> {
        if self.routes.get(&gsi) == Some(&msi) {
            return Ok(());
        }
        let mut routes = self.routes.clone();
        routes.insert(gsi, msi);
        self.replace_routes(routes)
    }

    /// Replaces the routes of the IOAPIC with one call, and keeps all others.
    fn replace_ioapic_routes(&mut self, state: &IoapicState) -> Result<(), kvm_ioctls::Error> {
        let mut routes = self.routes.clone().split_off(&(ioapic::PINS as u32));
        let pins = state.pins.iter().zip(0..);
        routes.extend(pins.filter_map(|(pin, gsi)| Some((gsi, pin.route?))));
        self.replace_routes(routes)
    }

    /// Replaces the whole table with one call. After an error, nothing has changed.
    fn replace_routes(&mut self, routes: BTreeMap<u32, Msi>) -> Result<(), kvm_ioctls::Error> {
        let entries: Vec<_> = routes.iter().map(|(&g, &m)| route(g, m)).collect();
        let table = KvmIrqRouting::from_entries(&entries)
            .map_err(|_| kvm_ioctls::Error::new(libc::E2BIG))?;
        self.vm.fd().set_gsi_routing(&table)?;
        self.routes = routes;
        Ok(())
    }
}

/// Sends a message now. Returns whether at least one vCPU accepted it.
fn send(vm: &VmKeepAlive, msi: Msi) -> bool {
    let sent = vm.fd().signal_msi(kvm_msi {
        address_lo: msi.address as u32,
        address_hi: (msi.address >> 32) as u32,
        data: msi.data,
        ..Default::default()
    });
    // The number of vCPUs. KVM returns an error if the destination does not exist.
    matches!(sent, Ok(1..))
}

fn route(gsi: u32, msi: Msi) -> kvm_irq_routing_entry {
    kvm_irq_routing_entry {
        gsi,
        type_: KVM_IRQ_ROUTING_MSI,
        u: kvm_irq_routing_entry__bindgen_ty_1 {
            msi: kvm_irq_routing_msi {
                address_lo: msi.address as u32,
                address_hi: (msi.address >> 32) as u32,
                data: msi.data,
                ..Default::default()
            },
        },
        ..Default::default()
    }
}

impl MsiSink for KvmMessages {
    fn send(&mut self, gsi: u32, msi: Msi) -> bool {
        // A failure here is handled like a missing receiver: a level-triggered
        // interrupt is tried again.
        self.set_route(gsi, msi).is_ok() && send(&self.vm, msi)
    }

    fn route(&self, gsi: u32) -> Option<Msi> {
        self.routes.get(&gsi).copied()
    }
}

struct State {
    ioapic: Ioapic,
    messages: KvmMessages,
    /// The timer thread has to end.
    closed: bool,
    /// How many [`StoppedInterrupts`] exist. The timer thread waits while there is one.
    stops: usize,
}

struct Shared {
    /// For messages that do not concern the IOAPIC, which need no lock.
    vm: VmKeepAlive,
    state: Mutex<State>,
    /// Signalled when the timer thread has to look at the state again.
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Changes the IOAPIC, and wakes the timer thread if it has to wait for less time.
    fn change<T>(&self, f: impl FnOnce(&mut Ioapic, Instant, &mut KvmMessages) -> T) -> T {
        let mut state = self.lock();
        let State {
            ioapic, messages, ..
        } = &mut *state;
        let before = ioapic.next_deadline();
        let result = f(ioapic, Instant::now(), messages);
        let earlier = match (ioapic.next_deadline(), before) {
            (Some(new), Some(old)) => new < old,
            (new, _) => new.is_some(),
        };
        drop(state);
        if earlier {
            self.changed.notify_one();
        }
        result
    }

    /// Sends delayed interrupts until the state is closed.
    fn run_timer(&self) {
        let mut state = self.lock();
        while !state.closed {
            let now = Instant::now();
            let deadline = state.ioapic.next_deadline().filter(|_| state.stops == 0);
            state = match deadline {
                None => self
                    .changed
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner),
                Some(end) if end > now => {
                    let result = self.changed.wait_timeout(state, end - now);
                    result.unwrap_or_else(PoisonError::into_inner).0
                }
                Some(_) => {
                    let State {
                        ioapic, messages, ..
                    } = &mut *state;
                    ioapic.resume(now, messages);
                    state
                }
            };
        }
    }
}

/// Ends the timer thread when the last user of the interrupts is gone.
struct Owner {
    shared: Arc<Shared>,
    timer: Option<JoinHandle<()>>,
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.shared.lock().closed = true;
        self.shared.changed.notify_one();
        if let Some(timer) = self.timer.take() {
            // The thread only fails if it panicked, which was reported already.
            let _ = timer.join();
        }
    }
}

/// The interrupt controllers of a VM, as devices and vCPUs use them.
#[derive(Clone)]
pub struct Interrupts(Arc<Owner>);

impl fmt::Debug for Interrupts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Interrupts").finish_non_exhaustive()
    }
}

/// The system calls of the thread `interrupt-timer`.
fn allowed() -> Allowed {
    let mut allowed = Allowed::common();
    allowed.add_interrupts();
    allowed
}

impl Interrupts {
    /// Creates the controllers that are not in KVM. KVM must already have reserved
    /// [`RESERVED_GSIS`].
    pub(crate) fn new(vm: VmKeepAlive) -> io::Result<Self> {
        let shared = Arc::new(Shared {
            vm: vm.clone(),
            state: Mutex::new(State {
                ioapic: Ioapic::new(),
                messages: KvmMessages {
                    vm,
                    routes: BTreeMap::new(),
                },
                closed: false,
                stops: 0,
            }),
            changed: Condvar::new(),
        });
        let for_timer = Arc::clone(&shared);
        let timer = seccomp::spawn("interrupt-timer", allowed(), move || for_timer.run_timer())?;
        Ok(Self(Arc::new(Owner {
            shared,
            timer: Some(timer),
        })))
    }

    /// The power management timer of the VM.
    pub(crate) fn pm_timer(&self) -> Arc<PmTimer> {
        Arc::clone(self.0.shared.vm.pm_timer())
    }

    /// Makes the registers of the controllers available to the guest. Every VM needs
    /// this once, because the ACPI tables describe the controllers.
    pub fn attach(&self, editor: &mut BusEditor) -> Result<(), BusError> {
        let registers = Arc::new(IoapicRegisters(self.clone()));
        editor.add_mmio(IOAPIC.start(), IOAPIC.len(), registers)
    }

    /// Creates a connection to an interrupt input. Several devices can share one.
    /// Returns `None` if there is no such input.
    pub fn line(&self, input: u8) -> Option<IrqLine> {
        let pin = usize::from(input);
        (pin < ioapic::PINS).then(|| IrqLine {
            interrupts: self.clone(),
            pin,
            active: false,
            #[cfg(test)]
            edges: 0,
        })
    }

    /// Stops the timer, which sends interrupts again that no vCPU accepted or that came too
    /// often. It is the last source of interrupts when all vCPUs and devices are stopped.
    pub fn stop(&self) -> StoppedInterrupts {
        self.0.shared.lock().stops += 1;
        StoppedInterrupts(self.clone())
    }

    /// Whether a [`StoppedInterrupts`] exists.
    #[cfg(test)]
    pub(crate) fn is_stopped(&self) -> bool {
        self.0.shared.lock().stops != 0
    }

    /// Sends a message of a device. It is lost if it is not a valid interrupt or if no
    /// vCPU accepts it, as in a real machine. Returns whether a vCPU accepted it.
    ///
    /// Level-triggered messages are lost too. A device cannot withdraw its request, and
    /// the EOI could be mistaken for one of the IOAPIC (S-X2).
    pub(crate) fn send_message(&self, msi: Msi) -> bool {
        msi.is_interrupt() && !msi.is_level() && send(&self.0.shared.vm, msi)
    }

    /// Handles the EOI that KVM reported for a level-triggered interrupt.
    pub(crate) fn end_of_interrupt(&self, vector: u8) {
        self.0
            .shared
            .change(|ioapic, now, sink| ioapic.end_of_interrupt(vector, now, sink));
    }
}

/// While this exists, the IOAPIC sends nothing on its own. Its state can be saved or restored.
///
/// Dropping it starts the timer again. What was due in the meantime is then sent at once. A new
/// VM needs it until its vCPUs and devices may run.
///
/// The state is not available without it:
///
/// ```compile_fail,E0599
/// # use tivisor::vm::Vm;
/// fn save(vm: &Vm) {
///     vm.interrupts().state();
/// }
/// ```
#[derive(Debug)]
#[must_use = "dropping this starts the timer again"]
pub struct StoppedInterrupts(Interrupts);

impl StoppedInterrupts {
    /// The state of the IOAPIC and its routes (step 7 of S-L1). `vcpus` are the states that are
    /// saved with it, from [`Vcpu::state_since`](crate::vcpu::Vcpu::state_since) with `clocks`,
    /// of all vCPUs in the order of their IDs.
    ///
    /// The vCPUs must have been stopped first, then the devices, and then the timer. States of
    /// another VM, or that were read with other clocks, are errors.
    ///
    /// KVM can keep the report of an EOI until the vCPU runs again, and no state that can be
    /// saved has it. In another VM, the input would wait for it forever. So this looks for the
    /// interrupts in the LAPICs, and clears Remote IRR where the guest has already executed the
    /// EOI. Also returns the number of inputs that were corrected, for the log. The IOAPIC of
    /// this VM stays as it is, because it gets the report when the VM continues.
    ///
    /// ```compile_fail,E0061
    /// # use tivisor::interrupts::{IoapicState, StoppedInterrupts};
    /// fn save(interrupts: &StoppedInterrupts) -> (IoapicState, usize) {
    ///     interrupts.state().unwrap()
    /// }
    /// ```
    ///
    /// A state without its origin, for example from [`Vcpu::state`](crate::vcpu::Vcpu::state), is
    /// not enough:
    ///
    /// ```compile_fail,E0308
    /// # use tivisor::clock::ClockMoment;
    /// # use tivisor::interrupts::StoppedInterrupts;
    /// # use tivisor::vcpu::Vcpu;
    /// fn save(interrupts: &StoppedInterrupts, clocks: &ClockMoment, vcpu: &Vcpu) {
    ///     interrupts.state(clocks, &[vcpu.state().unwrap()]);
    /// }
    /// ```
    pub fn state(
        &self,
        clocks: &ClockMoment,
        vcpus: &[StateAtClocks],
    ) -> Result<(IoapicState, usize), VmError> {
        clocks.check_states(self.0.0.shared.vm.id(), vcpus)?;
        let mut state = self.state_beside();
        let corrected = state.accept_unreported_eois(vcpus.iter().map(|vcpu| &vcpu.lapic));
        Ok((state, corrected))
    }

    /// The state of the IOAPIC, which can wait for EOIs that have already come. Only for tests
    /// that do not stop the vCPUs.
    #[doc(hidden)]
    pub fn state_beside(&self) -> IoapicState {
        let state = self.0.0.shared.lock();
        state.ioapic.state(&state.messages)
    }

    /// Restores the IOAPIC, writes its routes at once, and then sends the interrupts that are
    /// due (steps 10 and 11 of S-L2). This can begin with an interrupt that was waiting for
    /// another try when the state was saved.
    ///
    /// The LAPICs come first. In a new VM they are disabled and accept nothing, and writing
    /// their state later would discard what they have accepted. `vcpus` proves the order:
    ///
    /// ```
    /// # use tivisor::interrupts::{IoapicState, StoppedInterrupts};
    /// # use tivisor::vcpu::Vcpu;
    /// # use tivisor::vcpu_state::TimedVcpus;
    /// fn restore(
    ///     interrupts: &StoppedInterrupts,
    ///     ioapic: &IoapicState,
    ///     vcpus: TimedVcpus,
    /// ) -> Vec<Vcpu> {
    ///     let vcpus = vcpus.finish().unwrap();
    ///     interrupts.restore(ioapic, &vcpus).unwrap();
    ///     vcpus.vcpus
    /// }
    /// ```
    ///
    /// ```compile_fail,E0308
    /// # use tivisor::interrupts::{IoapicState, StoppedInterrupts};
    /// # use tivisor::vcpu::Vcpu;
    /// # use tivisor::vcpu_state::TimedVcpus;
    /// fn restore(
    ///     interrupts: &StoppedInterrupts,
    ///     ioapic: &IoapicState,
    ///     vcpus: TimedVcpus,
    /// ) -> Vec<Vcpu> {
    ///     interrupts.restore(ioapic, &vcpus).unwrap();
    ///     let vcpus = vcpus.finish().unwrap();
    ///     vcpus.vcpus
    /// }
    /// ```
    ///
    /// The devices must already have set their lines. At this time all inputs are still masked,
    /// so that causes no edge. A line that becomes active later would cause one more. Nothing
    /// checks this here, but the steps in [`crate::restore`] have this order.
    ///
    /// Fails if an input waits for an EOI and no LAPIC has its interrupt, or if `vcpus` belong to
    /// another VM. After an error, nothing has changed.
    pub fn restore(
        &self,
        state: &IoapicState,
        vcpus: &RestoredVcpus,
    ) -> Result<(), IoapicStateError> {
        if vcpus.vm() != self.0.0.shared.vm.id() {
            return Err(IoapicStateError::OtherVm);
        }
        self.restore_beside(state, vcpus.lapics())
    }

    /// Like [`Self::restore`]. Only for tests that keep the vCPUs, whose LAPICs are `lapics`.
    #[doc(hidden)]
    pub fn restore_beside(
        &self,
        state: &IoapicState,
        lapics: &[LapicState],
    ) -> Result<(), IoapicStateError> {
        state.check()?;
        state.check_eois(lapics)?;
        self.0.0.shared.change(|ioapic, now, messages| {
            messages
                .replace_ioapic_routes(state)
                .map_err(IoapicStateError::Kvm)?;
            ioapic.restore(state, now, messages);
            Ok(())
        })
    }
}

impl Drop for StoppedInterrupts {
    fn drop(&mut self) {
        self.0.0.shared.lock().stops -= 1;
        self.0.0.shared.changed.notify_one();
    }
}

/// The connection of one device to an interrupt input.
///
/// The input is active while any of its lines is. What the guest receives depends on
/// how it configured the input: one interrupt each time the input becomes active, or
/// interrupts for as long as it is active.
///
/// Dropping the line makes it inactive.
#[derive(Debug)]
pub struct IrqLine {
    interrupts: Interrupts,
    pin: usize,
    active: bool,
    /// How often it became active.
    #[cfg(test)]
    edges: u64,
}

impl IrqLine {
    /// Makes the line active or inactive. Setting the same value again has no effect.
    pub fn set(&mut self, active: bool) {
        if self.active != active {
            self.active = active;
            #[cfg(test)]
            {
                self.edges += u64::from(active);
            }
            self.interrupts
                .0
                .shared
                .change(|ioapic, now, sink| ioapic.set_request(self.pin, active, now, sink));
        }
    }
}

#[cfg(test)]
impl IrqLine {
    pub(crate) fn is_active(&self) -> bool {
        self.active
    }

    pub(crate) fn edges(&self) -> u64 {
        self.edges
    }

    pub(crate) fn interrupts(&self) -> &Interrupts {
        &self.interrupts
    }
}

impl Drop for IrqLine {
    fn drop(&mut self) {
        self.set(false);
    }
}

struct IoapicRegisters(Interrupts);

impl Device for IoapicRegisters {
    fn read(&self, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        self.0.0.shared.lock().ioapic.read(offset, data);
        None
    }

    fn write(&self, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        self.0
            .0
            .shared
            .change(|ioapic, now, sink| ioapic.write(offset, data, now, sink));
        None
    }
}

#[cfg(test)]
mod tests {
    use std::thread;
    use std::time::Duration;

    use super::*;
    use crate::address_map::{AddressMap, Region, RegionKind};
    use crate::clock::read_clocks;
    use crate::host::Host;
    use crate::range_map::AddressRange;
    use crate::topology::Topology;
    use crate::vm::{Vm, VmBuilder};

    #[test]
    fn the_list_is_known() {
        crate::lists::check("interrupt-timer", &allowed(), &[]);
    }

    fn vm(vcpus: u32) -> Vm {
        let host = Host::open().expect("these tests need a host that passes `tivisor check`");
        let map = AddressMap::new([Region {
            range: AddressRange::new(0, 0x1000).unwrap(),
            kind: RegionKind::Ram,
        }]);
        VmBuilder::new(&host, &map.unwrap(), Topology::one_package(vcpus))
            .unwrap()
            .build()
    }

    /// The timer sets a new deadline each time it tries to send the interrupt again.
    #[test]
    fn the_timer_waits_until_the_last_stop_has_ended() {
        const TIMEOUT: Duration = Duration::from_secs(60);
        let vm = vm(1);
        // The LAPIC of the vCPU is off, so nobody accepts the interrupt.
        let _vcpus = vm.create_vcpus().unwrap();
        let interrupts = vm.interrupts();
        let next = || interrupts.0.shared.lock().ioapic.next_deadline();
        let registers = IoapicRegisters(interrupts.clone());
        let mut line = interrupts.line(0).unwrap();
        let [first, second] = [interrupts.stop(), interrupts.stop()];
        line.set(true);
        // The entry of input 0: level-triggered, with vector 0x40.
        for (register, value) in [(0x11, 0), (0x10, 0x8040u32)] {
            assert_eq!(registers.write(0, &[register]), None);
            assert_eq!(registers.write(0x10, &value.to_le_bytes()), None);
        }
        let due = next().expect("the interrupt was not accepted");
        drop(first);
        // Long after it is due.
        let end = due.max(Instant::now()) + Duration::from_millis(100);
        thread::sleep(end - Instant::now());
        assert_eq!(next(), Some(due), "one stop is left");
        drop(second);
        let start = Instant::now();
        while next() == Some(due) {
            assert!(start.elapsed() < TIMEOUT, "the timer does not go on");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn the_lapics_must_be_those_of_all_vcpus_of_the_vm() {
        let [one, other] = [vm(2), vm(2)];
        let states = |vm: &Vm| {
            let vcpus = vm.create_vcpus().unwrap();
            let clocks: Vec<_> = vcpus.iter().map(|v| v.clock().unwrap()).collect();
            let moment = read_clocks(vm, &clocks).1;
            let states = vcpus.iter().map(|v| v.state_since(&moment).unwrap());
            (states.collect::<Vec<_>>(), moment)
        };
        let ((vcpus, clocks), (others, other_clocks)) = (states(&one), states(&other));
        let stopped = one.interrupts().stop();
        assert_eq!(stopped.state(&clocks, &vcpus).unwrap().1, 0);
        for wrong in [0, 1] {
            let result = stopped.state(&clocks, &vcpus[..wrong]);
            let is_right =
                |e| matches!(e, VmError::VcpuCount { vcpus: 2, values } if values == wrong);
            assert!(result.is_err_and(is_right));
        }
        let reversed = [vcpus[1].clone(), vcpus[0].clone()];
        let mixed = [vcpus[0].clone(), others[1].clone()];
        for (clocks, vcpus) in [
            (&clocks, &reversed[..]),
            (&clocks, &others[..]),
            (&clocks, &mixed[..]),
            (&other_clocks, &vcpus[..]),
            (&other_clocks, &others[..]),
        ] {
            let result = stopped.state(clocks, vcpus);
            assert!(matches!(result, Err(VmError::OtherVcpus)));
        }
    }

    #[test]
    fn a_restore_needs_the_vcpus_of_the_same_vm() {
        let [one, other] = [vm(1), vm(1)];
        let old = one.create_vcpus().unwrap().remove(0);
        let (clocks, moment) = read_clocks(&one, &[old.clock().unwrap()]);
        let saved = vec![old.state_since(&moment).unwrap()];
        let ioapic = one.interrupts().stop().state(&moment, &saved).unwrap().0;
        let new = other.create_vcpus_to_restore().unwrap();
        let timed = new
            .prepare(saved.into_iter().map(StateAtClocks::into_state).collect())
            .unwrap()
            .set_clocks(&clocks, Duration::ZERO);
        let vcpus = timed.unwrap().finish().unwrap();
        let restore = |vm: &Vm| vm.interrupts().stop().restore(&ioapic, &vcpus);
        assert_eq!(restore(&one), Err(IoapicStateError::OtherVm));
        assert_eq!(restore(&other), Ok(()));
    }

    #[test]
    fn a_restore_keeps_the_routes_of_others() {
        let vm = vm(1);
        let msi = |vector| Msi {
            address: 0xfee0_0000,
            data: vector,
        };
        let interrupts = vm.interrupts();
        let routes = || interrupts.0.shared.lock().messages.routes.clone();
        let set_route = |gsi, msi| {
            let mut state = interrupts.0.shared.lock();
            state.messages.set_route(gsi, msi).unwrap();
        };
        let stopped = interrupts.stop();
        let empty = stopped.state_beside();
        set_route(23, msi(0x31));
        let saved = stopped.state_beside();
        assert_ne!(saved, empty);
        set_route(24, msi(0x32));
        stopped.restore_beside(&empty, &[]).unwrap();
        assert_eq!(routes(), BTreeMap::from([(24, msi(0x32))]));
        stopped.restore_beside(&saved, &[]).unwrap();
        assert_eq!(routes(), BTreeMap::from([(23, msi(0x31)), (24, msi(0x32))]));
    }
}
