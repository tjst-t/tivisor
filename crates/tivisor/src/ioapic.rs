//! The IOAPIC (S-I2, S-I3).
//!
//! The registers follow the data sheet of the 82093AA. This module only contains the
//! state and its rules. [`crate::interrupts`] connects it to KVM, to the guest and to
//! the clock, and keeps all calls under one lock.
//!
//! The polarity of a pin has no effect: devices say whether they request an interrupt,
//! not which voltage that is.

use std::time::{Duration, Instant};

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
pub(crate) struct Msi {
    pub address: u64,
    pub data: u32,
}

impl Msi {
    /// Whether this is an interrupt that a device may send. The guest can program any
    /// address and data, and KVM checks neither the upper part of the address nor
    /// whether TiVisor supports the delivery mode.
    pub fn is_interrupt(self) -> bool {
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
    pub fn is_level(self) -> bool {
        self.data & MSI_LEVEL != 0
    }
}

/// Delivers messages.
pub(crate) trait MsiSink {
    /// Makes `msi` the route of `gsi` and then sends it. The route stays, so that the
    /// EOI of a level-triggered message is reported (S-I3).
    ///
    /// Returns whether at least one vCPU accepted the message.
    fn send(&mut self, gsi: u32, msi: Msi) -> bool;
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
        const MSI_LOGICAL: u64 = 1 << 2;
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
    use super::*;

    const VECTOR: u64 = 0x31;
    const PIN: usize = 5;

    /// Records messages. Vectors in `refused` find no vCPU.
    #[derive(Default)]
    struct Sink {
        sent: Vec<(u32, Msi)>,
        refuse: bool,
    }

    impl MsiSink for Sink {
        fn send(&mut self, gsi: u32, msi: Msi) -> bool {
            self.sent.push((gsi, msi));
            !self.refuse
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
        let mut random = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            random
        };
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
}
