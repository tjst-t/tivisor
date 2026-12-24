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
use std::thread::{self, JoinHandle};
use std::time::Instant;

use kvm_bindings::{
    KVM_IRQ_ROUTING_MSI, KvmIrqRouting, kvm_irq_routing_entry, kvm_irq_routing_entry__bindgen_ty_1,
    kvm_irq_routing_msi, kvm_msi,
};

use crate::address_map::IOAPIC;
use crate::bus::{BusEditor, BusError, ConfigChange, Device};
use crate::ioapic::{self, Ioapic, MsiSink};
use crate::vm::VmKeepAlive;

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
            state = match state.ioapic.next_deadline() {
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
            }),
            changed: Condvar::new(),
        });
        let for_timer = Arc::clone(&shared);
        let timer = thread::Builder::new()
            .name("interrupt-timer".to_owned())
            .spawn(move || for_timer.run_timer())?;
        Ok(Self(Arc::new(Owner {
            shared,
            timer: Some(timer),
        })))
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
        })
    }

    /// The state of the IOAPIC and its routes (step 7 of S-L1). All vCPUs and devices must be
    /// stopped, or the state does not belong to theirs. For another VM, it has to be corrected
    /// with [`IoapicState::accept_unreported_eois`].
    pub fn state(&self) -> IoapicState {
        let state = self.0.shared.lock();
        state.ioapic.state(&state.messages)
    }

    /// Restores the IOAPIC, writes all routes at once, and then sends the interrupts that are
    /// due (steps 10 and 11 of S-L2). This can begin with an interrupt that was waiting for
    /// another try when the state was saved.
    ///
    /// The state of the LAPICs must already be there, because writing it would discard these
    /// interrupts. The devices must already have set their lines. At this time all inputs are
    /// still masked, so that causes no edge. A line that becomes active later would.
    ///
    /// After an error, nothing has changed.
    pub fn restore(&self, state: &IoapicState) -> Result<(), IoapicStateError> {
        state.check()?;
        let routes = state.pins.iter().zip(0..);
        let routes = routes.filter_map(|(pin, gsi)| Some((gsi, pin.route?)));
        let routes = routes.collect();
        self.0.shared.change(|ioapic, now, messages| {
            messages
                .replace_routes(routes)
                .map_err(IoapicStateError::Kvm)?;
            ioapic.restore(state, now, messages);
            Ok(())
        })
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
}

impl IrqLine {
    /// Makes the line active or inactive. Setting the same value again has no effect.
    pub fn set(&mut self, active: bool) {
        if self.active != active {
            self.active = active;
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
