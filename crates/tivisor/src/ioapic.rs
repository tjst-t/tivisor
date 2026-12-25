//! The IOAPIC (S-I2, S-I3).
//!
//! The registers follow the data sheet of the 82093AA. This module only contains the
//! state and its rules. [`crate::interrupts`] connects it to KVM, to the guest and to
//! the clock, and keeps all calls under one lock.
//!
//! The polarity of a pin has no effect: devices say whether they request an interrupt,
//! not which voltage that is.

use std::fmt;
use std::time::{Duration, Instant};

use crate::saved::format::record;
use crate::vcpu_state::LapicState;

/// Number of interrupt inputs.
pub(crate) const PINS: usize = 24;

/// The ID after a reset, which the ACPI tables repeat.
pub(crate) const RESET_ID: u8 = 0;

const REGISTER_SELECT: u64 = 0x00;
const REGISTER_WINDOW: u64 = 0x10;

const INDEX_ID: u8 = 0;
const INDEX_VERSION: u8 = 1;
const INDEX_ARBITRATION: u8 = 2;
const INDEX_ENTRIES: u8 = 0x10;
const ID_MASK: u32 = 0x0f00_0000;
/// Version 0x11, and the index of the last entry.
const VERSION: u32 = 0x11 | (PINS as u32 - 1) << 16;

// Fields of a redirection entry.
const LOGICAL_DESTINATION: u64 = 1 << 11;
const REMOTE_IRR: u64 = 1 << 14;
const LEVEL: u64 = 1 << 15;
const MASKED: u64 = 1 << 16;
/// Vector, delivery mode, destination mode, polarity, trigger, mask and destination.
/// Delivery Status and Remote IRR are read-only, and the other bits do not exist.
const WRITABLE: u64 = 0xff00_0000_0001_afff;

/// The bit in the address of a message that makes its destination a logical one.
const MSI_LOGICAL: u64 = 1 << 2;
/// The bit in the data of a message that makes it level-triggered.
const MSI_LEVEL: u32 = 1 << 15;

/// Lower vectors belong to the exceptions.
const MIN_VECTOR: u8 = 0x10;

/// Consecutive deliveries right after an EOI before the next one has to wait.
const MAX_REDELIVERIES: u32 = 10_000;
/// How long it waits then, and how long to wait before trying again when no vCPU
/// accepted an interrupt.
const DELAY: Duration = Duration::from_millis(10);

/// An interrupt message as KVM expects it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Msi {
    /// The address, which contains the destination.
    pub address: u64,
    /// The data, which contain the vector.
    pub data: u32,
}

record!(Msi {
    address: u64,
    data: u32,
});

impl Msi {
    /// Whether this is an interrupt that a device may send. The guest can program any
    /// address and data, and KVM checks neither the upper part of the address nor
    /// whether TiVisor supports the delivery mode.
    pub(crate) fn is_interrupt(self) -> bool {
        const ADDRESSES: std::ops::RangeInclusive<u64> = 0xfee0_0000..=0xfeef_ffff;
        let valid_mode = match self.data >> 8 & 0b111 {
            // Fixed and lowest priority.
            0 | 1 => self.data as u8 >= MIN_VECTOR,
            // NMI and INIT.
            4 | 5 => true,
            // There is no SMM and no PIC, and the other modes are reserved.
            _ => false,
        };
        valid_mode && ADDRESSES.contains(&self.address)
    }

    /// Whether the interrupt is level-triggered, which only the IOAPIC supports.
    pub(crate) fn is_level(self) -> bool {
        self.data & MSI_LEVEL != 0
    }

    pub(crate) fn vector(self) -> u8 {
        self.data as u8
    }

    /// Whether there is an entry of the IOAPIC that results in this message.
    fn is_from_ioapic(self) -> bool {
        let mut pin = Pin::new();
        pin.entry = (self.address >> 12 & 0xff) << 56 | u64::from(self.data) & (0x7ff | LEVEL);
        if self.address & MSI_LOGICAL != 0 {
            pin.entry |= LOGICAL_DESTINATION;
        }
        pin.message() == Some(self)
    }
}

/// Delivers messages.
pub(crate) trait MsiSink {
    /// Makes `msi` the route of `gsi` and then sends it. The route stays, so that the
    /// EOI of a level-triggered message is reported (S-I3).
    ///
    /// Returns whether at least one vCPU accepted the message.
    fn send(&mut self, gsi: u32, msi: Msi) -> bool;

    /// The route of `gsi`, which is the last message that was sent.
    fn route(&self, gsi: u32) -> Option<Msi>;
}

/// One interrupt input in an [`IoapicState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PinState {
    /// The redirection entry, without the read-only bits Remote IRR and Delivery Status.
    pub entry: u64,
    /// Whether the EOI of the last message is missing (Remote IRR).
    pub remote_irr: bool,
    /// The last message, if there was one. It is the route in KVM.
    ///
    /// The guest can change the entry before the EOI. The EOI then still has the vector of this
    /// message, and KVM reports it only for this route (S-I3).
    pub route: Option<Msi>,
}

record!(PinState {
    entry: u64,
    remote_irr: bool,
    route: Option<Msi>,
});

impl PinState {
    /// Whether one of the LAPICs has the last message, as a level-triggered interrupt that is
    /// not finished.
    fn is_in_a_lapic<'a>(&self, lapics: impl IntoIterator<Item = &'a LapicState>) -> bool {
        // Not the vector of the entry, which the guest may have changed since.
        let Some(vector) = self.route.map(Msi::vector) else {
            return false;
        };
        lapics.into_iter().any(|lapic| {
            (lapic.is_requested(vector) || lapic.is_in_service(vector))
                && lapic.is_level_triggered(vector)
        })
    }
}

/// The state of the IOAPIC, for saving and restoring a VM (S-L1, S-L2).
///
/// [`StoppedInterrupts::state`](crate::interrupts::StoppedInterrupts::state) returns it.
///
/// These parts of the IOAPIC are not in the state:
///
/// - Which devices request an interrupt. The devices know it, and set their lines again.
/// - The waiting times before an interrupt is sent again. It is sent at once after a restore.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IoapicState {
    /// The register that the guest has selected.
    pub selected: u8,
    /// The ID, which has 4 bits.
    pub id: u8,
    /// The interrupt inputs.
    pub pins: [PinState; PINS],
}

record!(IoapicState {
    selected: u8,
    id: u8,
    pins: [PinState; PINS],
} check IoapicState::check);

/// Why an [`IoapicState`] cannot be restored. The number is that of the interrupt input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoapicStateError {
    /// The ID has more than 4 bits.
    Id(u8),
    /// The entry has bits that the guest cannot write.
    Entry(usize),
    /// The route is not a message that the IOAPIC can send.
    Route(usize),
    /// Remote IRR is set, but the entry or the route is not level-triggered.
    RemoteIrr(usize),
    /// Remote IRR is set, but no LAPIC has the interrupt. The input would wait forever.
    NoInterrupt(usize),
    /// The vCPUs belong to another VM.
    OtherVm,
    /// KVM refused the routes.
    Kvm(kvm_ioctls::Error),
}

impl fmt::Display for IoapicStateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Id(id) => write!(f, "the IOAPIC cannot have the ID {id:#x}"),
            Self::Entry(pin) => write!(f, "the entry of IOAPIC input {pin} has unknown bits"),
            Self::Route(pin) => write!(f, "the route of IOAPIC input {pin} is not an interrupt"),
            Self::RemoteIrr(pin) => write!(
                f,
                "IOAPIC input {pin} waits for an EOI, but is not level-triggered"
            ),
            Self::NoInterrupt(pin) => write!(
                f,
                "IOAPIC input {pin} waits for an EOI, but no LAPIC has its interrupt"
            ),
            Self::OtherVm => write!(f, "the vCPUs belong to another VM than the IOAPIC"),
            Self::Kvm(source) => write!(f, "cannot set the interrupt routes: {source}"),
        }
    }
}

impl std::error::Error for IoapicStateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Kvm(source) => Some(source),
            _ => None,
        }
    }
}

impl IoapicState {
    /// Clears Remote IRR where the guest has already executed the EOI. `lapics` are those of
    /// all vCPUs, from the same moment. Returns the number of inputs that were corrected.
    ///
    /// KVM can keep the report of an EOI until the vCPU runs again, and then the report is not
    /// in any state that can be saved. In another VM, the input would wait for it forever. So
    /// an interrupt is only unfinished if a LAPIC still has the vector that was sent, as a
    /// level-triggered interrupt (S-L1). If the device still requests one, the restore sends
    /// it again.
    ///
    /// The IOAPIC of the VM that was stopped must stay as it is, because it gets the report
    /// when the VM continues.
    pub(crate) fn accept_unreported_eois<'a>(
        &mut self,
        lapics: impl IntoIterator<Item = &'a LapicState, IntoIter: Clone>,
    ) -> usize {
        let lapics = lapics.into_iter();
        let mut corrected = 0;
        for pin in &mut self.pins {
            if pin.remote_irr && !pin.is_in_a_lapic(lapics.clone()) {
                pin.remote_irr = false;
                corrected += 1;
            }
        }
        corrected
    }

    /// Fails if an input waits for an EOI that will not come. A saved state that was
    /// corrected never does.
    pub(crate) fn check_eois<'a>(
        &self,
        lapics: impl IntoIterator<Item = &'a LapicState, IntoIter: Clone>,
    ) -> Result<(), IoapicStateError> {
        let lapics = lapics.into_iter();
        let waits_forever = |pin: &PinState| pin.remote_irr && !pin.is_in_a_lapic(lapics.clone());
        match self.pins.iter().position(waits_forever) {
            Some(pin) => Err(IoapicStateError::NoInterrupt(pin)),
            None => Ok(()),
        }
    }

    /// Fails if no guest can bring the IOAPIC into this state.
    pub(crate) fn check(&self) -> Result<(), IoapicStateError> {
        if self.id > (ID_MASK >> 24) as u8 {
            return Err(IoapicStateError::Id(self.id));
        }
        for (index, state) in self.pins.iter().enumerate() {
            if state.entry & !WRITABLE != 0 {
                return Err(IoapicStateError::Entry(index));
            }
            if state.route.is_some_and(|msi| !msi.is_from_ioapic()) {
                return Err(IoapicStateError::Route(index));
            }
            let mut pin = Pin::new();
            pin.entry = state.entry;
            if state.remote_irr && !(pin.level() && state.route.is_some_and(Msi::is_level)) {
                return Err(IoapicStateError::RemoteIrr(index));
            }
        }
        Ok(())
    }
}

/// Why a level-triggered interrupt that could be sent is not sent yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wait {
    /// No vCPU accepted it. Any event of the pin is a reason to try again earlier.
    Receiver(Instant),
    /// It was sent again too often. Nothing makes the wait shorter except that the
    /// devices withdraw their request.
    Storm(Instant),
}

impl Wait {
    fn end(self) -> Instant {
        match self {
            Self::Receiver(end) | Self::Storm(end) => end,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Pin {
    /// The redirection entry without Remote IRR.
    entry: u64,
    /// Number of devices that request an interrupt.
    requests: u32,
    /// Remote IRR: the vector of the level-triggered interrupt whose EOI is missing.
    ///
    /// The guest can change the entry during that time. The route is replaced only by
    /// the next message, so the EOI of the old vector is still reported.
    unfinished: Option<u8>,
    /// Consecutive EOIs after which the request was still there.
    redeliveries: u32,
    wait: Option<Wait>,
}

impl Pin {
    fn new() -> Self {
        Self {
            entry: MASKED,
            requests: 0,
            unfinished: None,
            redeliveries: 0,
            wait: None,
        }
    }

    fn vector(&self) -> u8 {
        self.entry as u8
    }

    fn delivery_mode(&self) -> u64 {
        self.entry >> 8 & 0b111
    }

    fn masked(&self) -> bool {
        self.entry & MASKED != 0
    }

    /// Whether the pin is level-triggered. Only the fixed and lowest-priority modes can
    /// be, because no EOI follows the others.
    fn level(&self) -> bool {
        self.entry & LEVEL != 0 && self.delivery_mode() <= 1
    }

    fn read(&self) -> u64 {
        self.entry
            | if self.unfinished.is_some() {
                REMOTE_IRR
            } else {
                0
            }
    }

    /// The message for the current entry, if the entry is valid.
    fn message(&self) -> Option<Msi> {
        const MSI_BASE: u64 = 0xfee0_0000;
        const MSI_ASSERT: u32 = 1 << 14;

        let mut address = MSI_BASE | (self.entry >> 56) << 12;
        if self.entry & LOGICAL_DESTINATION != 0 {
            address |= MSI_LOGICAL;
        }
        let mut data = (self.entry & 0x7ff) as u32;
        if self.level() {
            data |= MSI_ASSERT | MSI_LEVEL;
        }
        Some(Msi { address, data }).filter(|msi| msi.is_interrupt())
    }
}

/// The complete state of the IOAPIC, including interrupts that are not sent yet.
#[derive(Debug)]
pub(crate) struct Ioapic {
    /// Index of the register that the window shows.
    selected: u8,
    id: u32,
    pins: [Pin; PINS],
}

impl Ioapic {
    /// The state after a reset: every pin is masked.
    pub fn new() -> Self {
        Self {
            selected: 0,
            id: u32::from(RESET_ID) << 24,
            pins: [Pin::new(); PINS],
        }
    }

    /// The state to save. `sink` has the routes.
    pub fn state(&self, sink: &impl MsiSink) -> IoapicState {
        IoapicState {
            selected: self.selected,
            id: (self.id >> 24) as u8,
            pins: std::array::from_fn(|index| {
                let pin = &self.pins[index];
                PinState {
                    entry: pin.entry,
                    remote_irr: pin.unfinished.is_some(),
                    route: sink.route(index as u32),
                }
            }),
        }
    }

    /// Replaces everything but the requests of the devices, which must already be there: a
    /// request that begins later would be an edge. `state` must have passed its check, and
    /// `sink` must already have its routes.
    ///
    /// Then sends the level-triggered interrupts that are due.
    pub fn restore(&mut self, state: &IoapicState, now: Instant, sink: &mut impl MsiSink) {
        self.selected = state.selected;
        self.id = u32::from(state.id) << 24;
        for (pin, state) in self.pins.iter_mut().zip(&state.pins) {
            *pin = Pin {
                entry: state.entry,
                requests: pin.requests,
                unfinished: state.route.filter(|_| state.remote_irr).map(Msi::vector),
                ..Pin::new()
            };
        }
        for index in 0..PINS {
            self.update(index, now, sink);
        }
    }

    /// Reads memory-mapped registers. What does not exist leaves `data` untouched.
    pub fn read(&self, offset: u64, data: &mut [u8]) {
        let (start, value) = match offset {
            REGISTER_SELECT..0x04 => (REGISTER_SELECT, self.selected.into()),
            REGISTER_WINDOW..0x14 => match self.read_selected() {
                Some(value) => (REGISTER_WINDOW, value),
                None => return,
            },
            _ => return,
        };
        let bytes = value.to_le_bytes();
        for (to, from) in data.iter_mut().zip(&bytes[(offset - start) as usize..]) {
            *to = *from;
        }
    }

    /// Writes memory-mapped registers. The window ignores accesses that are narrower
    /// than its 32 bits.
    pub fn write(&mut self, offset: u64, data: &[u8], now: Instant, sink: &mut impl MsiSink) {
        match offset {
            REGISTER_SELECT => {
                if let Some(&index) = data.first() {
                    self.selected = index;
                }
            }
            REGISTER_WINDOW => {
                if let Some(&value) = data.first_chunk() {
                    self.write_selected(u32::from_le_bytes(value), now, sink);
                }
            }
            _ => {}
        }
    }

    /// The pin and the half of its entry that the window shows.
    fn selected_entry(&self) -> Option<(usize, u32)> {
        let index = self.selected.checked_sub(INDEX_ENTRIES)?;
        let pin = usize::from(index / 2);
        (pin < PINS).then_some((pin, u32::from(index % 2) * 32))
    }

    fn read_selected(&self) -> Option<u32> {
        match self.selected {
            INDEX_ID | INDEX_ARBITRATION => Some(self.id),
            INDEX_VERSION => Some(VERSION),
            _ => {
                let (pin, shift) = self.selected_entry()?;
                Some((self.pins[pin].read() >> shift) as u32)
            }
        }
    }

    fn write_selected(&mut self, value: u32, now: Instant, sink: &mut impl MsiSink) {
        if self.selected == INDEX_ID {
            self.id = value & ID_MASK;
        } else if let Some((index, shift)) = self.selected_entry() {
            let pin = &mut self.pins[index];
            let other_half = pin.entry & !(0xffff_ffff << shift);
            pin.entry = (other_half | u64::from(value) << shift) & WRITABLE;
            if !pin.level() {
                // Linux uses this as a replacement for the EOI.
                pin.unfinished = None;
                pin.redeliveries = 0;
                pin.wait = None;
            }
            self.update(index, now, sink);
        }
    }

    /// Changes the number of devices that request an interrupt at a pin. The pin is
    /// active while there is at least one.
    pub fn set_request(&mut self, index: usize, on: bool, now: Instant, sink: &mut impl MsiSink) {
        let pin = &mut self.pins[index];
        if !on {
            pin.requests -= 1;
            if pin.requests == 0 {
                pin.redeliveries = 0;
                pin.wait = None;
            }
            return;
        }
        pin.requests += 1;
        if pin.level() {
            self.update(index, now, sink);
        } else if pin.requests == 1 && !pin.masked() {
            // An edge that nobody can accept is lost, as is one at a masked pin.
            if let Some(msi) = pin.message() {
                sink.send(index as u32, msi);
            }
        }
    }

    /// Handles the EOI of a level-triggered interrupt.
    pub fn end_of_interrupt(&mut self, vector: u8, now: Instant, sink: &mut impl MsiSink) {
        for index in 0..PINS {
            let pin = &mut self.pins[index];
            if pin.unfinished != Some(vector) {
                continue;
            }
            pin.unfinished = None;
            if pin.requests > 0 {
                pin.redeliveries += 1;
                if pin.redeliveries >= MAX_REDELIVERIES {
                    pin.redeliveries = 0;
                    pin.wait = Some(Wait::Storm(now + DELAY));
                }
            }
            self.update(index, now, sink);
        }
    }

    /// When [`Self::resume`] has something to do next.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.pins.iter().filter_map(|p| Some(p.wait?.end())).min()
    }

    /// Sends the interrupts whose wait is over.
    pub fn resume(&mut self, now: Instant, sink: &mut impl MsiSink) {
        for index in 0..PINS {
            if self.pins[index].wait.is_some_and(|w| w.end() <= now) {
                self.update(index, now, sink);
            }
        }
    }

    /// Sends the interrupt of a level-triggered pin if it is due.
    fn update(&mut self, index: usize, now: Instant, sink: &mut impl MsiSink) {
        let pin = &mut self.pins[index];
        if let Some(Wait::Storm(end)) = pin.wait
            && now < end
        {
            return;
        }
        pin.wait = None;
        if !pin.level() || pin.requests == 0 || pin.masked() || pin.unfinished.is_some() {
            return;
        }
        // An invalid entry has to be changed first, so there is nothing to wait for.
        let Some(msi) = pin.message() else { return };
        if sink.send(index as u32, msi) {
            pin.unfinished = Some(pin.vector());
        } else {
            pin.wait = Some(Wait::Receiver(now + DELAY));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    const VECTOR: u64 = 0x31;
    const PIN: usize = 5;

    /// Records messages. With `refuse`, they find no vCPU.
    #[derive(Default)]
    struct Sink {
        sent: Vec<(u32, Msi)>,
        routes: BTreeMap<u32, Msi>,
        refuse: bool,
    }

    impl MsiSink for Sink {
        fn send(&mut self, gsi: u32, msi: Msi) -> bool {
            self.sent.push((gsi, msi));
            self.routes.insert(gsi, msi);
            !self.refuse
        }

        fn route(&self, gsi: u32) -> Option<Msi> {
            self.routes.get(&gsi).copied()
        }
    }

    #[test]
    fn only_some_messages_are_interrupts() {
        let is_interrupt = |address, data| Msi { address, data }.is_interrupt();
        for (address, valid) in [
            (0, false),
            (0xfedf_ffff, false),
            (0xfee0_0000, true),
            (0xfeef_ffff, true),
            (0xfef0_0000, false),
            (0x1_fee0_0000, false),
            (0x100_fee0_0000, false),
            (0x8000_0000_fee0_0000, false),
            // For KVM this means all vCPUs.
            (0xffff_ff00_feef_f000, false),
        ] {
            assert_eq!(is_interrupt(address, 0x40), valid, "{address:#x}");
        }
        for mode in 0..8 {
            for (vector, valid) in [(0, false), (0xf, false), (0x10, true), (0xff, true)] {
                let valid = match mode {
                    0 | 1 => valid,
                    4 | 5 => true,
                    _ => false,
                };
                // The other bits do not matter.
                for data in [0, 0xffff_f800].map(|rest| rest | mode << 8 | vector) {
                    assert_eq!(is_interrupt(0xfee0_0000, data), valid, "{data:#x}");
                }
            }
        }
    }

    struct Machine {
        ioapic: Ioapic,
        sink: Sink,
        now: Instant,
    }

    impl Machine {
        fn new() -> Self {
            Self {
                ioapic: Ioapic::new(),
                sink: Sink::default(),
                now: Instant::now(),
            }
        }

        fn with_entry(entry: u64) -> Self {
            let mut machine = Self::new();
            machine.set_entry(PIN, entry);
            machine
        }

        fn write(&mut self, offset: u64, data: &[u8]) {
            self.ioapic.write(offset, data, self.now, &mut self.sink);
        }

        fn set_register(&mut self, index: u8, value: u32) {
            self.write(0, &u32::from(index).to_le_bytes());
            self.write(0x10, &value.to_le_bytes());
        }

        fn register(&mut self, index: u8) -> u32 {
            self.write(0, &[index]);
            let mut data = [0xff; 4];
            self.ioapic.read(0x10, &mut data);
            u32::from_le_bytes(data)
        }

        /// Writes the upper half first, as drivers do when they enable a pin.
        fn set_entry(&mut self, pin: usize, entry: u64) {
            let index = 0x10 + 2 * pin as u8;
            self.set_register(index + 1, (entry >> 32) as u32);
            self.set_register(index, entry as u32);
        }

        fn entry(&mut self, pin: usize) -> u64 {
            let index = 0x10 + 2 * pin as u8;
            u64::from(self.register(index)) | u64::from(self.register(index + 1)) << 32
        }

        fn request(&mut self, on: bool) {
            self.ioapic.set_request(PIN, on, self.now, &mut self.sink);
        }

        fn eoi(&mut self, vector: u64) {
            self.ioapic
                .end_of_interrupt(vector as u8, self.now, &mut self.sink);
        }

        fn pass(&mut self, time: Duration) {
            self.now += time;
            self.ioapic.resume(self.now, &mut self.sink);
        }

        /// Vectors sent since the last call.
        fn sent(&mut self) -> Vec<u64> {
            let sent = self.sink.sent.drain(..);
            sent.map(|(_, msi)| u64::from(msi.data & 0xff)).collect()
        }

        fn remote_irr(&mut self) -> bool {
            self.entry(PIN) & REMOTE_IRR != 0
        }

        fn state(&self) -> IoapicState {
            self.ioapic.state(&self.sink)
        }

        /// Moves the state to a new IOAPIC, whose devices request the same interrupts.
        fn moved(&self) -> Self {
            let state = self.state();
            state.check().unwrap();
            let mut new = Self::new();
            new.now = self.now;
            for (index, pin) in self.ioapic.pins.iter().enumerate() {
                for _ in 0..pin.requests {
                    new.ioapic.set_request(index, true, new.now, &mut new.sink);
                }
            }
            assert_eq!(new.sent(), [], "all pins are still masked");
            for (index, pin) in state.pins.iter().enumerate() {
                if let Some(msi) = pin.route {
                    new.sink.routes.insert(index as u32, msi);
                }
            }
            new.ioapic.restore(&state, new.now, &mut new.sink);
            new
        }

        /// Does one of the things that a guest, a device or the time can do. The numbers
        /// select it. Only a few pins and vectors are in use, so that they meet.
        fn random_operation(&mut self, operation: u64, details: u64) {
            const PINS_IN_USE: usize = 4;
            let part = |shift: u32, limit: u64| (details >> shift) % limit;
            let pin = part(0, PINS_IN_USE as u64) as usize;
            self.sink.refuse = operation >> 8 & 7 == 0;
            match operation % 8 {
                0 | 1 => {
                    let mode = [0, 0, 0, 1, 2, 4][part(8, 6) as usize] << 8;
                    let trigger = if part(16, 4) == 0 { 0 } else { LEVEL };
                    let mask = if part(20, 4) == 0 { MASKED } else { 0 };
                    let vector = VECTOR + part(24, 3);
                    let destination = part(32, 1 << 9) << 55 & !LOGICAL_DESTINATION;
                    self.set_entry(pin, destination | mode | trigger | mask | vector);
                }
                2 => self.set_register(details as u8 % 0x20, (details >> 32) as u32),
                3 | 4 => {
                    let requests = self.ioapic.pins[pin].requests;
                    let on = requests == 0 || requests < 3 && part(8, 2) == 0;
                    self.ioapic.set_request(pin, on, self.now, &mut self.sink);
                }
                5 | 6 => self.eoi(VECTOR + part(8, 3)),
                _ => self.pass(Duration::from_millis(part(8, 8))),
            }
        }
    }

    fn random_numbers() -> impl FnMut() -> u64 {
        let mut random = 0x9e37_79b9_7f4a_7c15u64;
        move || {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            random
        }
    }

    #[test]
    fn registers_after_reset() {
        let mut m = Machine::new();
        assert_eq!(m.register(0), 0);
        assert_eq!(m.register(1), 0x0017_0011);
        assert_eq!(m.register(2), 0);
        for pin in 0..PINS {
            assert_eq!(m.entry(pin), MASKED);
        }
        for index in [3, 0xf, 0x40, 0xff] {
            assert_eq!(m.register(index), u32::MAX, "{index:#x} does not exist");
        }
    }

    #[test]
    fn only_writable_bits_change() {
        let mut m = Machine::new();
        m.set_register(0, u32::MAX);
        assert_eq!((m.register(0), m.register(2)), (0x0f00_0000, 0x0f00_0000));
        // Windows writes the version register.
        m.set_register(1, 0);
        assert_eq!(m.register(1), 0x0017_0011);
        m.set_entry(PIN, u64::MAX);
        assert_eq!(m.entry(PIN), 0xff00_0000_0001_afff);
        assert_eq!(m.entry(PIN - 1), MASKED);
        assert_eq!(m.entry(PIN + 1), MASKED);
        m.set_entry(PIN, 0);
        assert_eq!(m.entry(PIN), 0);
    }

    #[test]
    fn access_widths() {
        let mut m = Machine::new();
        m.write(0, &[0x11 + 2 * PIN as u8]);
        for data in [&[0xab][..], &[0xab; 2], &[0xab; 3], &[]] {
            m.write(0x10, data);
            m.write(0x11, data);
        }
        assert_eq!(m.entry(PIN), MASKED, "narrow writes are ignored");
        m.write(0x10, &[0xab; 8]);
        assert_eq!(m.entry(PIN) >> 32, 0xab00_0000);

        m.write(0, &[1]);
        let read = |offset, len| {
            let mut data = vec![0xff; len];
            m.ioapic.read(offset, &mut data);
            data
        };
        assert_eq!(read(0x10, 4), [0x11, 0, 0x17, 0]);
        assert_eq!(read(0x12, 1), [0x17]);
        assert_eq!(read(0x12, 4), [0x17, 0, 0xff, 0xff]);
        assert_eq!(read(0, 8), [1, 0, 0, 0, 0xff, 0xff, 0xff, 0xff]);
        for offset in [4, 0xc, 0x14, 0x20, 0x40, 0xffc, u64::MAX] {
            assert_eq!(read(offset, 4), [0xff; 4], "{offset:#x}");
        }
    }

    #[test]
    fn messages_contain_every_field() {
        let send = |entry: u64| {
            let mut m = Machine::with_entry(entry);
            m.request(true);
            m.sink.sent
        };
        let msi = |address, data| vec![(PIN as u32, Msi { address, data })];
        assert_eq!(send(VECTOR), msi(0xfee0_0000, 0x31));
        // All 8 bits of the destination count, also in physical mode.
        assert_eq!(send(0xff << 56 | VECTOR), msi(0xfeef_f000, 0x31));
        assert_eq!(
            send(0x81 << 56 | LEVEL | LOGICAL_DESTINATION | 0x100 | VECTOR),
            msi(0xfee8_1004, 0xc131)
        );
        // NMI and INIT are always edge-triggered.
        assert_eq!(send(LEVEL | 0x400), msi(0xfee0_0000, 0x400));
        assert_eq!(send(LEVEL | 0x500), msi(0xfee0_0000, 0x500));
    }

    #[test]
    fn invalid_entries_send_nothing() {
        for entry in [0, 0x0f, 0x10f, 0x200, 0x331, 0x631, 0x731] {
            for trigger in [0, LEVEL] {
                let mut m = Machine::with_entry(entry | trigger);
                m.request(true);
                assert_eq!(m.sent(), [], "{entry:#x}");
                assert!(!m.remote_irr());
                assert_eq!(m.ioapic.next_deadline(), None);
            }
        }
        // A level request is not forgotten.
        let mut m = Machine::with_entry(LEVEL);
        m.request(true);
        m.set_entry(PIN, LEVEL | VECTOR);
        assert_eq!(m.sent(), [VECTOR]);
    }

    #[test]
    fn edge_is_sent_once_per_rise() {
        let mut m = Machine::with_entry(VECTOR);
        m.request(true);
        // A second device at the same pin causes no edge.
        m.request(true);
        m.request(false);
        assert_eq!(m.sent(), [VECTOR]);
        m.eoi(VECTOR);
        m.request(false);
        assert_eq!(m.sent(), []);
        m.request(true);
        assert_eq!(m.sent(), [VECTOR], "no EOI is needed");
        assert!(!m.remote_irr());
    }

    #[test]
    fn edge_at_a_masked_pin_is_dropped() {
        let mut m = Machine::with_entry(MASKED | VECTOR);
        m.request(true);
        m.set_entry(PIN, VECTOR);
        assert_eq!(m.sent(), []);
        m.request(false);
        m.request(true);
        assert_eq!(m.sent(), [VECTOR]);
    }

    #[test]
    fn level_is_sent_again_after_the_eoi_while_requested() {
        let mut m = Machine::with_entry(LEVEL | VECTOR);
        m.request(true);
        m.request(true);
        assert_eq!(m.sent(), [VECTOR]);
        assert!(m.remote_irr());
        m.eoi(VECTOR + 1);
        assert_eq!(m.sent(), [], "EOI of another vector");
        assert!(m.remote_irr());
        // One device is satisfied, the other one is not.
        m.request(false);
        m.eoi(VECTOR);
        assert_eq!(m.sent(), [VECTOR]);
        m.request(false);
        m.eoi(VECTOR);
        assert_eq!(m.sent(), []);
        assert!(!m.remote_irr());
        m.eoi(VECTOR);
        assert_eq!(m.sent(), [], "nothing was unfinished");
    }

    #[test]
    fn level_request_waits_for_the_unmask() {
        let mut m = Machine::with_entry(LEVEL | MASKED | VECTOR);
        m.request(true);
        assert_eq!(m.sent(), []);
        m.set_entry(PIN, LEVEL | VECTOR);
        assert_eq!(m.sent(), [VECTOR]);
        // Masking does not end the interrupt, and unmasking does not repeat it.
        m.set_entry(PIN, LEVEL | MASKED | VECTOR);
        assert!(m.remote_irr());
        m.set_entry(PIN, LEVEL | VECTOR);
        assert_eq!(m.sent(), []);
        // An EOI while masked is not lost either.
        m.set_entry(PIN, LEVEL | MASKED | VECTOR);
        m.eoi(VECTOR);
        assert!(!m.remote_irr());
        assert_eq!(m.sent(), []);
        m.set_entry(PIN, LEVEL | VECTOR);
        assert_eq!(m.sent(), [VECTOR]);
    }

    #[test]
    fn switching_to_edge_replaces_the_eoi() {
        let mut m = Machine::with_entry(LEVEL | VECTOR);
        m.request(true);
        assert_eq!(m.sent(), [VECTOR]);
        m.set_entry(PIN, MASKED | VECTOR);
        assert!(!m.remote_irr());
        m.set_entry(PIN, LEVEL | VECTOR);
        assert_eq!(m.sent(), [VECTOR]);
    }

    #[test]
    fn vector_can_change_before_the_eoi() {
        let mut m = Machine::with_entry(LEVEL | VECTOR);
        m.request(true);
        m.set_entry(PIN, LEVEL | 0x55);
        // The new vector, and with it the new route, has to wait for the old EOI.
        assert_eq!(m.sent(), [VECTOR]);
        assert!(m.remote_irr());
        m.eoi(0x55);
        assert!(m.remote_irr());
        m.eoi(VECTOR);
        assert_eq!(m.sent(), [0x55]);
        m.request(false);
        m.eoi(0x55);
        assert!(!m.remote_irr());
    }

    #[test]
    fn pins_can_share_a_vector() {
        let mut m = Machine::with_entry(LEVEL | VECTOR);
        m.set_entry(PIN + 1, LEVEL | VECTOR);
        m.request(true);
        m.ioapic.set_request(PIN + 1, true, m.now, &mut m.sink);
        assert_eq!(m.sink.sent.len(), 2);
        m.sink.sent.clear();
        m.eoi(VECTOR);
        let gsis: Vec<_> = m.sink.sent.iter().map(|(gsi, _)| *gsi).collect();
        assert_eq!(gsis, [PIN as u32, PIN as u32 + 1]);
    }

    #[test]
    fn level_without_a_receiver_is_tried_again() {
        let mut m = Machine::with_entry(LEVEL | VECTOR);
        m.sink.refuse = true;
        m.request(true);
        assert!(!m.remote_irr());
        assert_eq!(m.sent().len(), 1);
        for _ in 0..3 {
            m.pass(DELAY - Duration::from_nanos(1));
            assert_eq!(m.sent(), [], "not before the wait is over");
            m.pass(Duration::from_nanos(1));
            assert_eq!(m.sent(), [VECTOR]);
        }
        // A change of the entry is a reason to try again at once.
        m.sink.refuse = false;
        m.set_entry(PIN, LEVEL | VECTOR);
        assert!(m.remote_irr());
        assert_eq!(m.ioapic.next_deadline(), None);

        // Without a request there is nothing left to try.
        let mut m = Machine::with_entry(LEVEL | VECTOR);
        m.sink.refuse = true;
        m.request(true);
        m.request(false);
        assert_eq!(m.ioapic.next_deadline(), None);
        // The same if the pin is masked.
        m.request(true);
        m.set_entry(PIN, LEVEL | MASKED | VECTOR);
        assert_eq!(m.ioapic.next_deadline(), None);
    }

    #[test]
    fn endless_redelivery_is_slowed_down() {
        let mut m = Machine::with_entry(LEVEL | VECTOR);
        m.request(true);
        for round in 0..3 {
            m.sent();
            for _ in 1..MAX_REDELIVERIES {
                m.eoi(VECTOR);
            }
            assert_eq!(m.sent().len() as u32, MAX_REDELIVERIES - 1, "{round}");
            m.eoi(VECTOR);
            assert!(!m.remote_irr());
            // Writing the entry does not shorten the wait.
            m.set_entry(PIN, LEVEL | MASKED | VECTOR);
            m.set_entry(PIN, LEVEL | VECTOR);
            m.pass(DELAY - Duration::from_nanos(1));
            assert_eq!(m.sent(), []);
            m.pass(Duration::from_nanos(1));
            assert_eq!(m.sent(), [VECTOR]);
        }
    }

    #[test]
    fn a_satisfied_device_is_not_slowed_down() {
        let mut m = Machine::with_entry(LEVEL | VECTOR);
        for _ in 0..3 * MAX_REDELIVERIES {
            m.request(true);
            m.eoi(VECTOR);
            m.request(false);
            m.eoi(VECTOR);
        }
        assert_eq!(m.ioapic.next_deadline(), None);
        assert_eq!(m.sent().len() as u32, 6 * MAX_REDELIVERIES);

        // A new request does not have to wait for the end of an earlier storm.
        m.request(true);
        for _ in 0..MAX_REDELIVERIES {
            m.eoi(VECTOR);
        }
        assert!(m.ioapic.next_deadline().is_some());
        m.sent();
        m.request(false);
        m.request(true);
        assert_eq!(m.sent(), [VECTOR]);
    }

    /// Whatever the guest writes, nothing panics, and a request at a valid
    /// level-triggered pin is always sent, unfinished or waiting.
    #[test]
    fn random_operations_keep_the_rules() {
        let mut next = random_numbers();
        let mut m = Machine::new();
        let mut requested = [false; PINS];
        for _ in 0..1_000_000 {
            let r = next();
            let data = next().to_le_bytes();
            let len = (r >> 8) as usize % 9;
            // Mostly the two registers, sometimes anything.
            let offset = match r >> 16 & 7 {
                0..=2 => 0,
                3..=5 => 0x10,
                6 => r >> 32 & 0x1f,
                _ => next(),
            };
            m.sink.refuse = r >> 20 & 7 == 0;
            match r & 7 {
                0..=2 => m.write(offset, &data[..len]),
                3 => m.write(0, &[0x10 + data[0] % 0x30]),
                4 => m.ioapic.read(offset, &mut [0; 8][..len]),
                5 => {
                    let pin = data[0] as usize % PINS;
                    requested[pin] ^= true;
                    m.ioapic
                        .set_request(pin, requested[pin], m.now, &mut m.sink);
                }
                6 => m.eoi(data[0].into()),
                _ => m.pass(Duration::from_millis(r >> 24 & 7)),
            }
            m.sink.sent.clear();
            for (pin, requested) in m.ioapic.pins.iter().zip(requested) {
                assert_eq!(pin.entry & !WRITABLE, 0);
                let due = requested && pin.level() && !pin.masked() && pin.message().is_some();
                assert!(!due || pin.unfinished.is_some() || pin.wait.is_some());
                assert!(pin.level() || pin.unfinished.is_none());
            }
        }
    }

    /// The guest and the devices cannot tell a restored IOAPIC from the old one, once the
    /// waiting times of the old one are over.
    #[test]
    fn a_restored_ioapic_goes_on_like_the_old_one() {
        let mut next = random_numbers();
        let [mut unfinished, mut waiting, mut changed] = [0; 3];
        for case in 0..10_000 {
            let mut old = Machine::new();
            for _ in 0..next() % 100 {
                old.random_operation(next(), next());
            }
            old.sink.sent.clear();
            old.sink.refuse = false;
            for pin in &old.ioapic.pins {
                unfinished += u32::from(pin.unfinished.is_some());
                waiting += u32::from(pin.wait.is_some());
                changed += u32::from(pin.unfinished.is_some_and(|v| v != pin.vector()));
            }

            let mut new = old.moved();
            for m in [&mut old, &mut new] {
                m.pass(DELAY);
                // The new one did not wait, so the order can differ.
                m.sink.sent.sort_by_key(|(gsi, _)| *gsi);
            }
            for step in 0..100 {
                assert_eq!(old.sink.sent, new.sink.sent, "case {case}, step {step}");
                assert_eq!(old.state(), new.state(), "case {case}, step {step}");
                let (operation, details) = (next(), next());
                for m in [&mut old, &mut new] {
                    m.sink.sent.clear();
                    m.random_operation(operation, details);
                }
            }
        }
        println!("{unfinished} unfinished, {waiting} waiting, {changed} with another vector");
        assert!(unfinished > 1000 && waiting > 1000 && changed > 1000);
    }

    #[test]
    fn a_restored_ioapic_waits_for_the_eoi_of_the_old_vector() {
        let mut old = Machine::with_entry(LEVEL | VECTOR);
        old.request(true);
        old.set_entry(PIN, LEVEL | 0x55);
        let mut m = old.moved();
        assert_eq!(m.sent(), []);
        assert!(m.remote_irr());
        // KVM reports the EOI only for the route with the old vector.
        assert_eq!(m.state().pins[PIN].route, old.sink.route(PIN as u32));
        m.eoi(0x55);
        assert_eq!(m.sent(), []);
        m.eoi(VECTOR);
        assert_eq!(m.sent(), [0x55]);
    }

    #[test]
    fn a_restore_ends_all_waits_and_causes_no_edge() {
        // Nobody accepted the interrupt.
        let mut old = Machine::with_entry(LEVEL | VECTOR);
        old.sink.refuse = true;
        old.request(true);
        assert!(old.ioapic.next_deadline().is_some());
        let mut m = old.moved();
        assert_eq!((m.sent(), m.ioapic.next_deadline()), (vec![VECTOR], None));

        // It was sent too often.
        let mut old = Machine::with_entry(LEVEL | VECTOR);
        old.request(true);
        for _ in 0..MAX_REDELIVERIES {
            old.eoi(VECTOR);
        }
        assert!(old.ioapic.next_deadline().is_some());
        let mut m = old.moved();
        assert_eq!((m.sent(), m.ioapic.next_deadline()), (vec![VECTOR], None));

        // The request is there, but its edge was before.
        let mut old = Machine::with_entry(VECTOR);
        old.request(true);
        let mut m = old.moved();
        assert_eq!(m.sent(), []);
        m.request(false);
        m.request(true);
        assert_eq!(m.sent(), [VECTOR]);
    }

    #[test]
    fn impossible_states_are_refused() {
        use IoapicStateError as E;
        let level = Msi {
            address: 0xfee0_0000,
            data: 0xc031,
        };
        let edge = Msi {
            data: 0x31,
            ..level
        };
        let check = |change: &dyn Fn(&mut IoapicState)| {
            let mut state = Machine::new().state();
            state.pins[PIN] = PinState {
                entry: LEVEL | VECTOR,
                remote_irr: true,
                route: Some(level),
            };
            change(&mut state);
            state.check()
        };
        assert_eq!(check(&|_| {}), Ok(()));
        // The registers that do not exist can be selected, and all IDs can be written.
        assert_eq!(check(&|s| (s.selected, s.id) = (0xff, 0xf)), Ok(()));
        assert_eq!(check(&|s| s.id = 0x10), Err(E::Id(0x10)));
        for bit in (0..64).filter(|bit| WRITABLE >> bit & 1 == 0) {
            let result = check(&|s| s.pins[PIN].entry |= 1 << bit);
            assert_eq!(result, Err(E::Entry(PIN)), "{bit}");
        }

        let route = |msi| check(&|s| s.pins[PIN].route = Some(msi));
        for bit in 0..64 {
            // The destination and its kind.
            let valid = (12..20).contains(&bit) || bit == 2;
            let result = route(Msi {
                address: level.address ^ 1 << bit,
                ..level
            });
            let expected = if valid { Ok(()) } else { Err(E::Route(PIN)) };
            assert_eq!(result, expected, "{bit}");
        }
        for data in [
            0xc000,
            0xc00f,
            0xc231,
            0xc331,
            0xc431,
            0xc531,
            0xc631,
            0xc731,
            0x8031,
            0x4031,
            0xc831,
            0x1_c031,
            0x8000_c031,
            0x200,
            0,
        ] {
            let result = route(Msi { data, ..level });
            assert_eq!(result, Err(E::Route(PIN)), "{data:#x}");
        }
        assert_eq!(
            route(Msi {
                data: 0xc1ff,
                ..level
            }),
            Ok(())
        );

        let missing = Err(E::RemoteIrr(PIN));
        assert_eq!(check(&|s| s.pins[PIN].route = None), missing);
        assert_eq!(route(edge), missing);
        for entry in [VECTOR, LEVEL | 0x400, LEVEL | 0x231] {
            assert_eq!(check(&|s| s.pins[PIN].entry = entry), missing, "{entry:#x}");
        }
        // The guest can mask the pin, or write an entry that sends nothing.
        for entry in [LEVEL | MASKED | VECTOR, LEVEL] {
            assert_eq!(check(&|s| s.pins[PIN].entry = entry), Ok(()), "{entry:#x}");
        }
        // An edge-triggered route stays after a change to level.
        let result = check(&|s| {
            s.pins[PIN].route = Some(edge);
            s.pins[PIN].remote_irr = false;
        });
        assert_eq!(result, Ok(()));
    }

    /// Any state is refused, or keeps the rules.
    #[test]
    fn random_states_do_no_harm() {
        let mut next = random_numbers();
        let mut accepted = 0;
        for _ in 0..20_000 {
            let mut old = Machine::new();
            for _ in 0..30 {
                old.random_operation(next(), next());
            }
            let mut state = old.state();
            for _ in 0..next() % 3 {
                let r = next();
                let pin = &mut state.pins[r as usize % 4];
                let bit = 1u64 << (r >> 8 & 63);
                match r >> 16 & 7 {
                    0 => pin.entry ^= bit,
                    1 => pin.entry = next(),
                    2 => pin.remote_irr ^= true,
                    3 => pin.route = None,
                    4 => {
                        pin.route = Some(Msi {
                            address: next(),
                            data: next() as u32,
                        })
                    }
                    5 => {
                        if let Some(route) = &mut pin.route {
                            route.data ^= bit as u32;
                        }
                    }
                    6 => {
                        if let Some(route) = &mut pin.route {
                            route.address ^= bit;
                        }
                    }
                    _ => (state.selected, state.id) = (next() as u8, next() as u8 & 0x1f),
                }
            }
            if state.check().is_err() {
                continue;
            }
            accepted += 1;
            let mut m = Machine::new();
            for pin in 0..4 {
                m.ioapic.set_request(pin, true, m.now, &mut m.sink);
            }
            for (pin, gsi) in state.pins.iter().zip(0..) {
                m.sink.routes.extend(pin.route.map(|msi| (gsi, msi)));
            }
            m.ioapic.restore(&state, m.now, &mut m.sink);
            for _ in 0..30 {
                m.random_operation(next(), next());
                assert_eq!(m.state().check(), Ok(()));
            }
            assert!(m.sink.sent.iter().all(|(_, msi)| msi.is_interrupt()));
        }
        assert!((5_000..19_000).contains(&accepted), "{accepted}");
    }

    #[test]
    fn unreported_eois_are_found_in_the_lapics() {
        const IN_SERVICE: usize = 0x100;
        const TRIGGER_MODE: usize = 0x180;
        const REQUEST: usize = 0x200;
        let lapic = |bits: &[(usize, u64)]| {
            let mut bytes = [0; 1024];
            for &(first, vector) in bits {
                let n = vector as usize;
                bytes[first + n / 32 * 16 + n % 32 / 8] |= 1 << (n % 8);
            }
            LapicState::from_bytes(bytes)
        };
        let idle = lapic(&[]);
        // The guest has changed the vector since the interrupt was sent.
        let mut m = Machine::with_entry(LEVEL | VECTOR);
        m.request(true);
        m.set_entry(PIN, LEVEL | 0x55);
        // This pin is not unfinished, whatever the LAPICs say.
        m.set_entry(PIN + 1, LEVEL | VECTOR);
        let saved = m.state();

        for (bits, finished) in [
            (vec![(REQUEST, VECTOR), (TRIGGER_MODE, VECTOR)], false),
            (vec![(IN_SERVICE, VECTOR), (TRIGGER_MODE, VECTOR)], false),
            (vec![], true),
            // From the last interrupt, which has ended.
            (vec![(TRIGGER_MODE, VECTOR)], true),
            // Edge-triggered, so it is not the one of this pin.
            (vec![(REQUEST, VECTOR)], true),
            (vec![(IN_SERVICE, VECTOR)], true),
            (vec![(IN_SERVICE, VECTOR), (TRIGGER_MODE, VECTOR + 1)], true),
            // The vector that comes next.
            (vec![(IN_SERVICE, 0x55), (TRIGGER_MODE, 0x55)], true),
        ] {
            let used = lapic(&bits);
            for lapics in [[&used, &idle, &idle], [&idle, &idle, &used]] {
                let mut state = saved.clone();
                assert_eq!(state.accept_unreported_eois(lapics), finished.into());
                let mut expected = saved.clone();
                expected.pins[PIN].remote_irr = !finished;
                assert_eq!(state, expected, "{bits:x?}");
                assert_eq!(state.check(), Ok(()));
                // Only the first call finds something.
                assert_eq!(state.accept_unreported_eois(lapics), 0);
            }
        }
        // The trigger mode counts only on the same vCPU.
        let mut state = saved.clone();
        let split = [
            lapic(&[(REQUEST, VECTOR)]),
            lapic(&[(TRIGGER_MODE, VECTOR)]),
        ];
        assert_eq!(state.accept_unreported_eois(&split), 1);
        // The IOAPIC itself still waits for the report.
        assert_eq!(m.state(), saved);
        assert_eq!(m.sent(), [VECTOR]);
        m.eoi(VECTOR);
        assert_eq!(m.sent(), [0x55]);
    }
}
