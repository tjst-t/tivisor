//! MSI-X for devices in the VMM (S-X1 to S-X3, S-I5, D-32).
//!
//! A device asks for an interrupt with [`Msix::request`]. Whether it is sent now or
//! stays pending depends on what the guest has set in the table, in the configuration
//! space and in the command register.
//!
//! One lock protects all of that. It is held while a message is sent, so once the guest
//! has masked a vector or changed its destination, no message follows for the old state.
//! A request waits in one place only, the pending bit, and only while it cannot be sent.

use std::fmt;
use std::ops::Range;
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::config_space::{BarKind, ConfigSpace};
use crate::interrupts::Interrupts;
use crate::ioapic::Msi;
use crate::saved::format::record;

/// The largest number of vectors that a function can have here. PCI allows 2048, but all
/// of them can be sent while the lock is held, and other vCPUs wait for it (D-32).
pub const MAX_VECTORS: u16 = 128;

const CAPABILITY_ID: u8 = 0x11;
/// Offset of the Message Control register in the capability.
const CONTROL: usize = 2;
const FUNCTION_MASK: u16 = 1 << 14;
const ENABLE: u16 = 1 << 15;

/// Size of an entry of the table: address, data and Vector Control.
const ENTRY_SIZE: u64 = 16;
/// The only bit of Vector Control that exists.
const VECTOR_MASK: u32 = 1 << 0;

/// Where the guest finds the table and the pending bits. Both begin at a page boundary,
/// and other registers must be on other pages (S-X1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MsixPlace {
    /// Index of the first register of the BAR that contains both.
    pub bar: u8,
    /// Offset of the table in the BAR.
    pub table: u32,
    /// Offset of the pending bits in the BAR.
    pub pending_bits: u32,
}

/// One vector: its entry in the table and its pending bit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MsixVector {
    /// Message address.
    pub address: u64,
    /// Message data.
    pub data: u32,
    /// Whether the guest has masked this vector.
    pub masked: bool,
    /// Whether an interrupt waits until it can be sent.
    pub pending: bool,
}

record!(MsixVector {
    address: u64,
    data: u32,
    masked: bool,
    pending: bool,
});

impl MsixVector {
    const RESET: Self = Self {
        address: 0,
        data: 0,
        masked: true,
        pending: false,
    };

    fn registers(&self) -> [u32; 4] {
        [
            self.address as u32,
            (self.address >> 32) as u32,
            self.data,
            u32::from(self.masked) * VECTOR_MASK,
        ]
    }

    fn set_registers(&mut self, [low, high, data, control]: [u32; 4]) {
        self.address = u64::from(high) << 32 | u64::from(low);
        self.data = data;
        self.masked = control & VECTOR_MASK != 0;
    }
}

/// A saved state has another number of vectors than the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WrongVectorCount {
    /// Number of vectors in the saved state.
    pub saved: usize,
    /// Number of vectors of the device.
    pub device: usize,
}

impl fmt::Display for WrongVectorCount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { saved, device } = self;
        write!(
            f,
            "the saved state has {saved} MSI-X vectors, but the device has {device}"
        )
    }
}

impl std::error::Error for WrongVectorCount {}

struct State {
    enabled: bool,
    function_masked: bool,
    bus_master: bool,
    vectors: Box<[MsixVector]>,
    lost_messages: u64,
}

/// The MSI-X registers of a PCI function.
///
/// The function has to pass on what concerns them:
///
/// - After each write to its configuration space, and without its lock, it calls
///   [`Self::config_written`].
/// - `bar_read` and `bar_write` first call [`Self::read`] and [`Self::write`].
/// - `bus_master_enabled` and `bus_master_disabled` call [`Self::set_bus_master`].
pub struct Msix {
    /// Returns whether a vCPU accepted the message.
    send: Box<dyn Fn(Msi) -> bool + Send + Sync>,
    place: MsixPlace,
    /// Offset of the Message Control register in the configuration space.
    control: usize,
    /// Number of vectors, for everything that does not need the lock.
    vectors: u16,
    state: Mutex<State>,
}

impl fmt::Debug for Msix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Msix")
            .field("place", &self.place)
            .finish_non_exhaustive()
    }
}

impl Msix {
    /// Adds the capability to `space`, which must already have the BAR. MSI-X is
    /// disabled and all vectors are masked.
    ///
    /// Panics if the number of vectors or the place is not possible.
    pub fn new(
        interrupts: &Interrupts,
        space: &mut ConfigSpace,
        vectors: u16,
        place: MsixPlace,
    ) -> Self {
        let interrupts = interrupts.clone();
        let send = move |msi| interrupts.send_message(msi);
        Self::with_sender(Box::new(send), space, vectors, place)
    }

    pub(crate) fn with_sender(
        send: Box<dyn Fn(Msi) -> bool + Send + Sync>,
        space: &mut ConfigSpace,
        vectors: u16,
        place: MsixPlace,
    ) -> Self {
        const PAGE: u32 = 0x1000;
        let bar = space.decoding().bars.get(usize::from(place.bar)).copied();
        let bar_size = match bar.flatten() {
            Some((bar, _)) if bar.kind != BarKind::Ports => bar.size,
            _ => 0,
        };
        let table = table_range(place, vectors.into());
        let pending_bits = pending_range(place, vectors.into());
        assert!(
            (1..=MAX_VECTORS).contains(&vectors)
                && place.table.is_multiple_of(PAGE)
                && place.pending_bits.is_multiple_of(PAGE)
                && table.end.max(pending_bits.end) <= bar_size
                && (table.end <= pending_bits.start || pending_bits.end <= table.start),
            "{vectors} MSI-X vectors cannot be at {place:?}"
        );

        let mut body = [0; 10];
        body[..2].copy_from_slice(&(vectors - 1).to_le_bytes());
        // The lowest bits of the offsets contain the BAR.
        let bar = u32::from(place.bar);
        body[2..6].copy_from_slice(&(place.table | bar).to_le_bytes());
        body[6..].copy_from_slice(&(place.pending_bits | bar).to_le_bytes());
        let control = space.add_capability(CAPABILITY_ID, &body) + CONTROL;
        space.make_writable(control, (ENABLE | FUNCTION_MASK).to_le_bytes());
        Self {
            send,
            place,
            control,
            vectors,
            state: Mutex::new(State {
                enabled: false,
                function_masked: false,
                bus_master: false,
                vectors: vec![MsixVector::RESET; vectors.into()].into(),
                lost_messages: 0,
            }),
        }
    }

    /// Whether the guest has enabled MSI-X, as the registers in `space` say.
    pub(crate) fn is_enabled_in(&self, space: &ConfigSpace) -> bool {
        u16::from_le_bytes(space.get(self.control)) & ENABLE != 0
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Requests an interrupt. While it cannot be sent, any number of requests for the
    /// same vector count as one.
    ///
    /// Returns false if MSI-X is disabled. The request is then forgotten, and the device
    /// has to tell the guest in another way (S-X3). Requests for vectors that do not
    /// exist have no effect.
    pub fn request(&self, vector: u16) -> bool {
        let state = &mut *self.lock();
        let vector = usize::from(vector);
        if state.enabled && vector < state.vectors.len() {
            state.vectors[vector].pending = true;
            self.send_pending(state, vector..vector + 1);
        }
        state.enabled
    }

    /// Sends the pending interrupts of these vectors as far as that is allowed now.
    /// Everything that can allow it has to call this.
    fn send_pending(&self, state: &mut State, vectors: Range<usize>) {
        if !state.enabled || state.function_masked || !state.bus_master {
            return;
        }
        for vector in &mut state.vectors[vectors] {
            if vector.pending && !vector.masked {
                vector.pending = false;
                let accepted = (self.send)(Msi {
                    address: vector.address,
                    data: vector.data,
                });
                state.lost_messages += u64::from(!accepted);
            }
        }
    }

    fn send_all_pending(&self, state: &mut State) {
        self.send_pending(state, 0..state.vectors.len());
    }

    /// Follows the registers in the configuration space, after a write of `len` bytes at
    /// `offset`.
    ///
    /// The caller must not hold the lock of `space`. All pending interrupts may be sent here,
    /// and nobody who needs the configuration space should wait for that.
    pub fn config_written(&self, space: &Mutex<ConfigSpace>, offset: usize, len: usize) {
        if offset >= self.control + 2 || offset.saturating_add(len) <= self.control {
            return;
        }
        self.config_restored(space);
    }

    /// Follows all registers in the configuration space, after they were restored. As with
    /// [`Self::config_written`], the caller must not hold the lock of `space`.
    pub fn config_restored(&self, space: &Mutex<ConfigSpace>) {
        // The registers are read with this lock. Whichever vCPU comes last therefore sees the
        // last write, and none returns before its own write has an effect.
        let state = &mut *self.lock();
        let space = space.lock().unwrap_or_else(PoisonError::into_inner);
        let control = u16::from_le_bytes(space.get(self.control));
        drop(space);
        let new = (control & ENABLE != 0, control & FUNCTION_MASK != 0);
        // The guest can write the same value at any rate.
        if new != (state.enabled, state.function_masked) {
            (state.enabled, state.function_masked) = new;
            self.send_all_pending(state);
        }
    }

    /// Follows the bus master bit, without which nothing may be sent (S-E7).
    pub fn set_bus_master(&self, enabled: bool) {
        let state = &mut *self.lock();
        if enabled != state.bus_master {
            state.bus_master = enabled;
            self.send_all_pending(state);
        }
    }

    /// Reads from the table or the pending bits. Returns false if other registers are at
    /// this offset.
    pub fn read(&self, bar: u8, offset: u64, data: &mut [u8]) -> bool {
        let Some((area, offset)) = self.find(bar, offset) else {
            return false;
        };
        if !is_allowed(offset, data.len()) {
            return true;
        }
        let state = self.lock();
        for (i, register) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let offset = offset as usize + i * 4;
            let value = match area {
                Area::Table => {
                    let vector = &state.vectors[offset / ENTRY_SIZE as usize];
                    vector.registers()[offset % ENTRY_SIZE as usize / 4]
                }
                Area::PendingBits => {
                    let vectors = state.vectors.iter().skip(offset * 8).take(32);
                    vectors.zip(0..).fold(0, |bits, (vector, bit)| {
                        bits | u32::from(vector.pending) << bit
                    })
                }
            };
            *register = value.to_le_bytes();
        }
        true
    }

    /// Writes to the table or the pending bits. Returns false if other registers are at
    /// this offset.
    pub fn write(&self, bar: u8, offset: u64, data: &[u8]) -> bool {
        let Some((area, offset)) = self.find(bar, offset) else {
            return false;
        };
        // The pending bits are read-only.
        if matches!(area, Area::Table) && is_allowed(offset, data.len()) {
            let state = &mut *self.lock();
            let index = (offset / ENTRY_SIZE) as usize;
            let vector = &mut state.vectors[index];
            let mut registers = vector.registers();
            let first = (offset % ENTRY_SIZE / 4) as usize;
            for (register, new) in registers[first..].iter_mut().zip(data.as_chunks().0) {
                *register = u32::from_le_bytes(*new);
            }
            vector.set_registers(registers);
            self.send_pending(state, index..index + 1);
        }
        true
    }

    /// Finds what is at an offset of a BAR, and the offset in there. This works without
    /// the lock, so that accesses to other registers never wait for messages.
    fn find(&self, bar: u8, offset: u64) -> Option<(Area, u64)> {
        let vectors = self.vectors.into();
        let areas = [
            (Area::Table, table_range(self.place, vectors)),
            (Area::PendingBits, pending_range(self.place, vectors)),
        ];
        areas
            .into_iter()
            .find(|(_, range)| bar == self.place.bar && range.contains(&offset))
            .map(|(area, range)| (area, offset - range.start))
    }

    /// The number of messages that no vCPU accepted, for example because the guest wrote
    /// an invalid address to the table. There is no log message for them, because the
    /// guest can cause any number.
    pub fn lost_messages(&self) -> u64 {
        self.lock().lost_messages
    }

    /// Forgets all pending interrupts. A reset of a virtio device needs this, because no
    /// interrupt may follow it (S-Q4), but the table stays as it is.
    ///
    /// Nothing that was requested before is sent after this returns, even if another
    /// thread changes a mask at the same time. The device must have stopped to make new
    /// requests.
    pub fn discard_pending(&self) {
        for vector in &mut self.lock().vectors {
            vector.pending = false;
        }
    }

    /// Resets the registers here and in the configuration space, as a reset of the PCI
    /// function does (S-E8). The bus master bit is not one of them: `space` contains it,
    /// and [`Self::set_bus_master`] reports it.
    pub fn reset(&self, space: &Mutex<ConfigSpace>) {
        let mut state = self.lock();
        let mut space = space.lock().unwrap_or_else(PoisonError::into_inner);
        let control = u16::from_le_bytes(space.get(self.control)) & !(ENABLE | FUNCTION_MASK);
        space.set(self.control, control.to_le_bytes());
        state.enabled = false;
        state.function_masked = false;
        state.vectors.fill(MsixVector::RESET);
    }

    /// Everything that has to be saved and is not in the configuration space.
    pub fn vectors(&self) -> Vec<MsixVector> {
        self.lock().vectors.to_vec()
    }

    /// Restores what [`Self::vectors`] returned. Restore the configuration space first,
    /// and then call [`Self::config_restored`], [`Self::set_bus_master`] and this in any
    /// order. The last of them sends the pending interrupts that may be sent.
    pub fn restore_vectors(&self, saved: &[MsixVector]) -> Result<(), WrongVectorCount> {
        let state = &mut *self.lock();
        if saved.len() != state.vectors.len() {
            return Err(WrongVectorCount {
                saved: saved.len(),
                device: state.vectors.len(),
            });
        }
        state.vectors.copy_from_slice(saved);
        self.send_all_pending(state);
        Ok(())
    }
}

enum Area {
    Table,
    PendingBits,
}

fn table_range(place: MsixPlace, vectors: u64) -> Range<u64> {
    let start = u64::from(place.table);
    start..start + vectors * ENTRY_SIZE
}

/// The guest reads the pending bits in units of 64.
fn pending_range(place: MsixPlace, vectors: u64) -> Range<u64> {
    let start = u64::from(place.pending_bits);
    start..start + vectors.div_ceil(64) * 8
}

/// Whether the table and the pending bits support an access. The others read as ones and
/// write nothing (S-X1). An allowed access never crosses the end of an entry.
fn is_allowed(offset: u64, len: usize) -> bool {
    matches!(len, 4 | 8) && offset.is_multiple_of(len as u64)
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::config_space::{Bar, Identity};

    const PLACE: MsixPlace = MsixPlace {
        bar: 2,
        table: 0x8000,
        pending_bits: 0x4000,
    };
    /// The last words of the table and of the pending bits are only partly used.
    const VECTORS: u16 = 70;
    const VECTOR: u16 = 66;
    const BIT: [u64; 2] = [0, 1 << (VECTOR - 64)];
    const MESSAGE: Msi = Msi {
        address: 0xfee0_1000,
        data: 0x41,
    };
    const DEADLINE: Duration = Duration::from_secs(60);
    /// The tests with many rounds end before this, however slow the host is. It is so long because the
    /// threads get few CPUs there, and nothing else depends on it: a message that is lost is found after
    /// [`DEADLINE`].
    const LONGEST: Duration = Duration::from_secs(900);

    fn space() -> ConfigSpace {
        let mut space = ConfigSpace::new(&Identity::default());
        let kind = BarKind::Memory64 { prefetchable: true };
        let size = 0x1_0000;
        space.add_bar(PLACE.bar, Bar { kind, size });
        space
    }

    fn accept(send: impl Fn(Msi)) -> impl Fn(Msi) -> bool {
        move |msi| {
            send(msi);
            true
        }
    }

    /// A function that uses MSI-X as a device does.
    struct Function {
        space: Mutex<ConfigSpace>,
        msix: Msix,
    }

    impl Function {
        fn new(send: impl Fn(Msi) + Send + Sync + 'static) -> Self {
            let mut space = space();
            let msix = Msix::with_sender(Box::new(accept(send)), &mut space, VECTORS, PLACE);
            Self {
                space: Mutex::new(space),
                msix,
            }
        }

        fn config_write(&self, offset: usize, data: &[u8]) {
            assert_eq!(self.space.lock().unwrap().write(offset, data), None);
            self.msix.config_written(&self.space, offset, data.len());
        }

        /// Writes only the upper byte of Message Control.
        fn set_control(&self, enable: bool, function_mask: bool) {
            let value = u8::from(enable) << 7 | u8::from(function_mask) << 6;
            self.config_write(self.msix.control + 1, &[value]);
        }

        fn table_write(&self, vector: u16, offset: u64, data: &[u8]) {
            let offset = 0x8000 + u64::from(vector) * 16 + offset;
            assert!(self.msix.write(PLACE.bar, offset, data));
        }

        fn mask(&self, vector: u16, masked: bool) {
            self.table_write(vector, 12, &u32::from(masked).to_le_bytes());
        }

        fn set_message(&self, vector: u16, message: Msi) {
            self.table_write(vector, 0, &message.address.to_le_bytes());
            self.table_write(vector, 8, &message.data.to_le_bytes());
        }

        fn read<const N: usize>(&self, offset: u64) -> [u8; N] {
            let mut data = [0xff; N];
            assert!(self.msix.read(PLACE.bar, offset, &mut data));
            data
        }

        fn pending(&self) -> [u64; 2] {
            [0x4000, 0x4008].map(|offset| u64::from_le_bytes(self.read(offset)))
        }
    }

    /// A function whose messages are collected, with a message for `VECTOR`.
    fn collecting() -> (Function, impl Fn() -> Vec<Msi>) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&sent);
        let function = Function::new(move |msi| sink.lock().unwrap().push(msi));
        function.set_message(VECTOR, MESSAGE);
        (function, move || std::mem::take(&mut *sent.lock().unwrap()))
    }

    /// Everything that can prevent an interrupt.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Reason {
        Disabled,
        FunctionMask,
        VectorMask,
        NoBusMaster,
    }
    use Reason::{Disabled, FunctionMask, NoBusMaster, VectorMask};
    const REASONS: [Reason; 4] = [Disabled, FunctionMask, VectorMask, NoBusMaster];

    /// Makes exactly these reasons true. `changed` says which register to write.
    fn set(function: &Function, changed: Reason, reasons: &[Reason]) {
        let is = |reason| reasons.contains(&reason);
        match changed {
            Disabled | FunctionMask => function.set_control(!is(Disabled), is(FunctionMask)),
            VectorMask => function.mask(VECTOR, is(VectorMask)),
            NoBusMaster => function.msix.set_bus_master(!is(NoBusMaster)),
        }
    }

    fn orders(reasons: &[Reason]) -> Vec<Vec<Reason>> {
        if reasons.is_empty() {
            return vec![Vec::new()];
        }
        let mut all = Vec::new();
        for first in reasons {
            let rest: Vec<_> = reasons.iter().copied().filter(|r| r != first).collect();
            for mut order in orders(&rest) {
                order.insert(0, *first);
                all.push(order);
            }
        }
        all
    }

    /// Every combination of reasons, which end in every order.
    #[test]
    fn a_request_is_sent_once_when_the_last_reason_against_it_ends() {
        let mut cases = 0;
        for combination in 0..16 {
            let reasons = (0..4).filter(|i| combination & 1 << i != 0);
            let reasons: Vec<_> = reasons.map(|i| REASONS[i]).collect();
            for order in orders(&reasons) {
                for requests in 1..=3 {
                    let (function, sent) = collecting();
                    for reason in REASONS {
                        set(&function, reason, &[]);
                    }
                    // It works before the reasons begin.
                    assert!(function.msix.request(VECTOR));
                    assert_eq!(sent(), [MESSAGE]);
                    for (i, reason) in reasons.iter().enumerate() {
                        set(&function, *reason, &reasons[..=i]);
                    }

                    let enabled = !reasons.contains(&Disabled);
                    for _ in 0..requests {
                        assert_eq!(function.msix.request(VECTOR), enabled);
                    }
                    if reasons.is_empty() {
                        assert_eq!(sent(), vec![MESSAGE; requests]);
                    }
                    let waits = enabled && !reasons.is_empty();
                    for (i, reason) in order.iter().enumerate() {
                        let pending = if waits { BIT } else { [0, 0] };
                        assert_eq!(function.pending(), pending, "{order:?} {i}");
                        assert_eq!(sent(), [], "{order:?} {i}");
                        set(&function, *reason, &order[i + 1..]);
                    }
                    let expected = if waits { &[MESSAGE][..] } else { &[] };
                    assert_eq!(sent(), expected, "{order:?}");
                    assert_eq!(function.pending(), [0, 0], "{order:?}");

                    // It does not come again.
                    for reason in REASONS {
                        set(&function, reason, &[reason]);
                        set(&function, reason, &[]);
                    }
                    assert_eq!(sent(), [], "{order:?}");
                    cases += 1;
                }
            }
        }
        assert_eq!(cases, 3 * (1 + 4 + 6 * 2 + 4 * 6 + 24));
    }

    /// The guest disables MSI-X while an interrupt is pending, for every combination of
    /// the other reasons, and all of them end in every order.
    #[test]
    fn a_pending_interrupt_survives_while_msix_is_disabled() {
        let mut cases = 0;
        for combination in 1..8 {
            let others = (0..3).filter(|i| combination & 1 << i != 0);
            let mut reasons: Vec<_> = others.map(|i| REASONS[i + 1]).collect();
            reasons.push(Disabled);
            for order in orders(&reasons) {
                let (function, sent) = collecting();
                for reason in REASONS {
                    set(&function, reason, &reasons[..reasons.len() - 1]);
                }
                assert!(function.msix.request(VECTOR));
                set(&function, Disabled, &reasons);
                assert!(!function.msix.request(VECTOR));
                for (i, reason) in order.iter().enumerate() {
                    assert_eq!(function.pending(), BIT, "{order:?} {i}");
                    assert_eq!(sent(), [], "{order:?} {i}");
                    set(&function, *reason, &order[i + 1..]);
                }
                assert_eq!(sent(), [MESSAGE], "{order:?}");
                assert_eq!(function.pending(), [0, 0], "{order:?}");
                cases += 1;
            }
        }
        assert_eq!(cases, 3 * 2 + 3 * 6 + 24);
    }

    /// The guest can write the same value at any rate, so nothing may be searched then.
    #[test]
    fn the_same_value_again_changes_nothing() {
        let (function, sent) = collecting();
        function.msix.set_bus_master(true);
        function.set_control(true, false);
        function.mask(VECTOR, false);
        // This state is not possible. It shows whether the vectors are searched.
        let pretend = || function.msix.lock().vectors[usize::from(VECTOR)].pending = true;
        pretend();
        function.set_control(true, false);
        // Another register.
        function.config_write(0x3c, &[1]);
        function.msix.set_bus_master(true);
        assert_eq!(sent(), []);
        assert_eq!(function.pending(), BIT);

        function.set_control(true, true);
        function.set_control(true, false);
        assert_eq!(sent(), [MESSAGE]);
        pretend();
        function.msix.set_bus_master(false);
        function.msix.set_bus_master(true);
        assert_eq!(sent(), [MESSAGE]);
    }

    /// Sending can take long, and other registers of the device have nothing to do with
    /// it.
    #[test]
    fn other_registers_do_not_wait_for_a_message() {
        let (begun, sending) = mpsc::channel();
        let (finish, finished) = mpsc::channel::<()>();
        let finished = Mutex::new(finished);
        let function = &Function::new(move |_| {
            begun.send(()).unwrap();
            // Ends with an error when the test drops the sender.
            let _ = finished.lock().unwrap().recv();
        });
        function.msix.set_bus_master(true);
        function.set_control(true, false);
        function.mask(VECTOR, false);
        thread::scope(|s| {
            // Dropped before the scope waits for the threads, also after a panic.
            let finish = finish;
            s.spawn(|| function.msix.request(VECTOR));
            sending.recv_timeout(DEADLINE).unwrap();
            let (done, results) = mpsc::channel();
            s.spawn(move || {
                let msix = &function.msix;
                let read = msix.read(PLACE.bar, 0, &mut [0; 4]);
                done.send(read || msix.write(PLACE.bar, 0, &[0; 4]))
            });
            assert_eq!(results.recv_timeout(DEADLINE), Ok(false));
            drop(finish);
        });
    }

    /// The end of the function mask can send a message for every vector. Meanwhile other
    /// vCPUs and the control thread use the configuration space.
    #[test]
    fn the_configuration_space_does_not_wait_for_messages() {
        let (begun, sending) = mpsc::channel();
        let (finish, finished) = mpsc::channel::<()>();
        let finished = Mutex::new(finished);
        let function = &Function::new(move |_| {
            begun.send(()).unwrap();
            // Ends with an error when the test drops the sender.
            let _ = finished.lock().unwrap().recv();
        });
        function.msix.set_bus_master(true);
        function.set_control(true, true);
        function.mask(VECTOR, false);
        assert!(function.msix.request(VECTOR));
        thread::scope(|s| {
            // Dropped before the scope waits for the threads, also after a panic.
            let finish = finish;
            s.spawn(|| function.set_control(true, false));
            sending.recv_timeout(DEADLINE).unwrap();
            let (done, results) = mpsc::channel();
            s.spawn(move || {
                // The interrupt line, and the register before Message Control.
                function.config_write(0x3c, &[7]);
                function.config_write(0x40, &[0; 2]);
                let decoding = function.space.lock().unwrap().decoding();
                done.send(decoding.bus_master)
            });
            assert_eq!(results.recv_timeout(DEADLINE), Ok(false));
            // A write to Message Control waits, because it has to have an effect.
            let (done, results) = mpsc::channel();
            s.spawn(move || {
                function.set_control(true, true);
                done.send(())
            });
            assert!(results.recv_timeout(Duration::from_millis(50)).is_err());
            drop(finish);
            assert_eq!(results.recv_timeout(DEADLINE), Ok(()));
        });
    }

    #[test]
    fn a_pending_interrupt_uses_the_new_message() {
        let (function, sent) = collecting();
        function.msix.set_bus_master(true);
        function.set_control(true, false);
        assert!(function.msix.request(VECTOR));
        let new = Msi {
            address: 0xfee0_2004,
            data: 0x52,
        };
        function.set_message(VECTOR, new);
        assert_eq!(sent(), []);
        function.mask(VECTOR, false);
        assert_eq!(sent(), [new]);
        // Data and mask in one write, which must not send the old data.
        function.mask(VECTOR, true);
        assert!(function.msix.request(VECTOR));
        function.table_write(VECTOR, 8, &u64::from(MESSAGE.data).to_le_bytes());
        let data = MESSAGE.data;
        assert_eq!(sent(), [Msi { data, ..new }]);
    }

    #[test]
    fn vectors_do_not_affect_each_other() {
        let (function, sent) = collecting();
        function.msix.set_bus_master(true);
        function.set_control(true, true);
        let message = |vector: u16| Msi {
            address: 0xfee0_0000 | u64::from(vector) << 12,
            data: 0x20 + u32::from(vector),
        };
        for vector in 0..VECTORS {
            function.set_message(vector, message(vector));
            function.mask(vector, vector % 3 == 0);
            if vector % 2 == 0 {
                assert!(function.msix.request(vector));
            }
        }
        for vector in [VECTORS, 2047, u16::MAX] {
            assert!(function.msix.request(vector), "ignored");
        }
        let bits = |select: fn(u16) -> bool| {
            [0, 64].map(|start| {
                let vectors = (start..VECTORS.min(start + 64)).filter(|v| select(*v));
                vectors.fold(0, |bits, v| bits | 1u64 << (v - start))
            })
        };
        assert_eq!(function.pending(), bits(|v| v % 2 == 0));
        function.set_control(true, false);
        let expected: Vec<_> = (0..VECTORS).filter(|v| v % 2 == 0 && v % 3 != 0).collect();
        let expected: Vec<_> = expected.into_iter().map(message).collect();
        assert_eq!(sent(), expected);
        assert_eq!(function.pending(), bits(|v| v % 6 == 0));
        // 4 bytes at a time.
        let [low, _] = function.pending();
        assert_eq!(function.read(0x4004), ((low >> 32) as u32).to_le_bytes());
    }

    #[test]
    fn the_capability_describes_the_table() {
        let (function, _) = collecting();
        let space = || function.space.lock().unwrap().clone();
        assert_eq!(space().get(0x34), [0x40]);
        let expected = [0x11, 0, 69, 0, 2, 0x80, 0, 0, 2, 0x40, 0, 0];
        assert_eq!(space().get(0x40), expected);
        // Only two bits are writable.
        function.config_write(0x40, &[0xff; 12]);
        let mut written = expected;
        written[3] = 0xc0;
        assert_eq!(space().get(0x40), written);
        function.config_write(0x42, &[0, 0]);
        assert_eq!(space().get(0x40), expected);
    }

    #[test]
    fn the_table_supports_two_widths() {
        const ENTRY: u64 = 0x8000 + VECTOR as u64 * 16;
        let (function, _) = collecting();
        let entry = || [function.read::<8>(ENTRY), function.read(ENTRY + 8)].concat();
        let reset = [&[0; 12][..], &[1, 0, 0, 0]].concat();
        assert_eq!(function.read::<8>(0x8000), [0; 8]);
        assert_eq!(function.read::<8>(0x8008), [0, 0, 0, 0, 1, 0, 0, 0]);

        let bytes: Vec<u8> = (0x10..0x20).collect();
        let mut expected = bytes.clone();
        // The reserved bits of Vector Control stay 0.
        expected[12..].copy_from_slice(&[0; 4]);
        for width in [4, 8] {
            for (i, part) in bytes.chunks(width).enumerate() {
                function.table_write(VECTOR, (i * width) as u64, part);
            }
            assert_eq!(entry(), expected, "{width}");
            for (i, part) in reset.chunks(4).enumerate() {
                function.table_write(VECTOR, i as u64 * 4, part);
            }
            assert_eq!(entry(), reset);
        }

        let before = function.msix.vectors();
        for (offset, len) in [
            (0, 0),
            (0, 1),
            (0, 2),
            (0, 3),
            (0, 5),
            (0, 7),
            (0, 16),
            (1, 4),
            (2, 4),
            (4, 8),
            (12, 8),
        ] {
            function.table_write(VECTOR, offset, &vec![0; len]);
            for start in [ENTRY, 0x4000] {
                let mut data = vec![0xff; len];
                assert!(function.msix.read(PLACE.bar, start + offset, &mut data));
                assert_eq!(data, vec![0xff; len], "{offset} {len}");
            }
        }
        // The pending bits are read-only.
        assert!(function.msix.write(PLACE.bar, 0x4000, &[0xff; 8]));
        assert_eq!(function.msix.vectors(), before);

        // Other registers are none of its business.
        let end = 0x8000 + u64::from(VECTORS) * 16;
        for (bar, offset) in [
            (0, 0x8000),
            (2, 0),
            (2, 0x3ffc),
            (2, 0x4010),
            (2, end),
            (2, u64::MAX),
        ] {
            assert!(!function.msix.write(bar, offset, &[0; 4]), "{offset:#x}");
            let mut data = [0xff; 4];
            assert!(!function.msix.read(bar, offset, &mut data), "{offset:#x}");
            assert_eq!(data, [0xff; 4]);
        }
    }

    #[test]
    fn a_reset_forgets_everything_but_the_bus_master() {
        let (function, sent) = collecting();
        function.msix.set_bus_master(true);
        function.set_control(true, true);
        function.mask(VECTOR, false);
        assert!(function.msix.request(VECTOR));
        function.msix.reset(&function.space);
        let new = Function::new(|_| {});
        assert_eq!(function.msix.vectors(), new.msix.vectors());
        assert_eq!(*function.space.lock().unwrap(), *new.space.lock().unwrap());
        assert!(!function.msix.request(VECTOR));

        function.set_control(true, false);
        function.set_message(VECTOR, MESSAGE);
        function.mask(VECTOR, false);
        assert_eq!(sent(), []);
        assert!(function.msix.request(VECTOR));
        assert_eq!(sent(), [MESSAGE]);
    }

    #[test]
    fn discarded_interrupts_do_not_arrive_later() {
        let (function, sent) = collecting();
        function.msix.set_bus_master(true);
        function.set_control(true, false);
        assert!(function.msix.request(VECTOR));
        function.msix.discard_pending();
        function.mask(VECTOR, false);
        assert_eq!(sent(), []);
        assert!(function.msix.request(VECTOR));
        assert_eq!(sent(), [MESSAGE]);
    }

    /// Two vCPUs write to Message Control at the same time. The last write counts, also for
    /// the vCPU that wrote first.
    #[test]
    fn simultaneous_changes_of_the_mask_agree_with_the_register() {
        for masked in [true, false] {
            let (function, _) = collecting();
            function.set_control(true, !masked);
            let function = &function;
            let is_masked = || {
                let [control]: [u8; 1] = function.space.lock().unwrap().get(register(function));
                control & 1 << 6 != 0
            };
            thread::scope(|s| {
                // The first vCPU has written, but cannot continue.
                let mut state = function.msix.lock();
                s.spawn(move || function.set_control(true, masked));
                let start = Instant::now();
                while is_masked() != masked {
                    assert!(start.elapsed() < DEADLINE);
                    thread::yield_now();
                }
                thread::sleep(Duration::from_millis(50));
                // The second one writes, and is the first that finds out about it.
                let value = 1 << 7 | u8::from(!masked) << 6;
                let mut space = function.space.lock().unwrap();
                assert_eq!(space.write(register(function), &[value]), None);
                drop(space);
                state.function_masked = !masked;
            });
            assert_eq!(function.msix.lock().function_masked, is_masked());
            assert_eq!(is_masked(), !masked);
        }
    }

    /// The upper byte of Message Control.
    fn register(function: &Function) -> usize {
        function.msix.control + 1
    }

    /// Another thread sends pending interrupts by removing the mask at the same time.
    #[test]
    fn nothing_follows_after_the_pending_interrupts_are_discarded() {
        const ROUNDS: u32 = 20_000;
        const LEAST: u32 = 100;
        let [begun, sent] = [(); 2].map(|()| Arc::new(AtomicU32::new(0)));
        let (begin, sink) = (Arc::clone(&begun), Arc::clone(&sent));
        let function = &Function::new(move |_| {
            begin.fetch_add(1, Ordering::SeqCst);
            // Makes it likely that this overlaps with the other thread.
            thread::yield_now();
            sink.fetch_add(1, Ordering::SeqCst);
        });
        function.msix.set_bus_master(true);
        function.set_control(true, true);
        function.mask(VECTOR, false);
        let (finish, finished) = mpsc::channel::<()>();
        let start = Instant::now();
        let [mut arrived, mut discarded] = [0; 2];
        thread::scope(|s| {
            // Dropped before the scope waits for the thread, also after a panic.
            let finish = finish;
            s.spawn(move || {
                while finished.try_recv() == Err(mpsc::TryRecvError::Empty) {
                    function.set_control(true, false);
                    function.set_control(true, true);
                    thread::yield_now();
                }
            });
            let mut late = 0;
            // A slow host does fewer rounds, but enough of both.
            while arrived.min(discarded) < ROUNDS && start.elapsed() < DEADLINE
                || arrived.min(discarded) <= LEAST
            {
                let counts = (arrived, discarded);
                assert!(start.elapsed() < LONGEST, "too few: {counts:?}");
                let before = sent.load(Ordering::SeqCst);
                let before_begin = begun.load(Ordering::SeqCst);
                assert!(function.msix.request(VECTOR));
                for _ in 0..(arrived + discarded) % 512 {
                    std::hint::spin_loop();
                }
                // With few CPUs, the other thread hardly ever runs just now. Then this waits until the
                // message is on its way, which is the moment that matters.
                if arrived < discarded {
                    let wait = Instant::now();
                    while begun.load(Ordering::SeqCst) == before_begin {
                        assert!(wait.elapsed() < DEADLINE, "a message is lost");
                        thread::yield_now();
                    }
                }
                function.msix.discard_pending();
                let after = sent.load(Ordering::SeqCst);
                for _ in 0..3 {
                    thread::yield_now();
                }
                late += sent.load(Ordering::SeqCst) - after;
                if after == before {
                    discarded += 1;
                } else {
                    arrived += 1;
                }
            }
            drop(finish);
            assert_eq!(late, 0, "after {arrived} arrived and {discarded} discarded");
        });
        println!("{arrived} arrived, {discarded} discarded");
    }

    #[test]
    fn a_restored_device_continues() {
        let (old, _) = collecting();
        old.set_control(true, false);
        old.mask(VECTOR, false);
        assert!(old.msix.request(VECTOR));
        assert!(old.msix.request(3));

        let (new, sent) = collecting();
        *new.space.lock().unwrap() = old.space.lock().unwrap().clone();
        new.msix.config_restored(&new.space);
        new.msix.restore_vectors(&old.msix.vectors()).unwrap();
        assert_eq!(new.pending(), old.pending());
        assert_eq!(sent(), []);
        new.msix.set_bus_master(true);
        assert_eq!(sent(), [MESSAGE]);
        assert_eq!(new.pending(), [1 << 3, 0]);

        // The table comes last.
        let (last, sent) = collecting();
        *last.space.lock().unwrap() = old.space.lock().unwrap().clone();
        last.msix.set_bus_master(true);
        last.msix.config_restored(&last.space);
        last.msix.restore_vectors(&old.msix.vectors()).unwrap();
        assert_eq!(sent(), [MESSAGE]);
        assert_eq!(last.pending(), [1 << 3, 0]);

        let error = new.msix.restore_vectors(&old.msix.vectors()[1..]);
        let (saved, device) = (69, 70);
        assert_eq!(error, Err(WrongVectorCount { saved, device }));
        assert_eq!(new.pending(), [1 << 3, 0]);
    }

    #[test]
    fn impossible_places_are_refused() {
        let new = |vectors, place| {
            let send = Box::new(|_| true);
            catch_unwind(AssertUnwindSafe(|| {
                Msix::with_sender(send, &mut space(), vectors, place);
            }))
        };
        let at = |table, pending_bits| MsixPlace {
            bar: 2,
            table,
            pending_bits,
        };
        for (vectors, place) in [
            (1, at(0, 0x1000)),
            (128, at(0xf000, 0xe000)),
            (128, at(0, 0xf000)),
        ] {
            assert!(new(vectors, place).is_ok(), "{vectors} {place:?}");
        }
        for (vectors, place) in [
            (0, PLACE),
            (129, at(0, 0xf000)),
            (1, at(0x800, 0x1000)),
            (1, at(0, 0x1008)),
            (1, at(0, 0)),
            (1, at(0x1_0000, 0)),
            (1, at(0, 0x1_0000)),
            (1, MsixPlace { bar: 0, ..PLACE }),
            (1, MsixPlace { bar: 3, ..PLACE }),
            (1, MsixPlace { bar: 6, ..PLACE }),
        ] {
            assert!(new(vectors, place).is_err(), "{vectors} {place:?}");
        }
    }

    #[test]
    fn random_accesses_do_not_panic() {
        let (function, sent) = collecting();
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut random = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut messages = 0;
        for _ in 0..300_000 {
            let choice = random();
            let data = random().to_le_bytes().repeat(3);
            let data = &data[..random() as usize % 20];
            let start = [0, 0x3ff0, 0x4000, 0x8000, 0x8000][(choice >> 8) as usize % 5];
            let offset = start + (random() % 0x500) / 4 * 4 + (random() & random() & 3);
            match choice & 7 {
                0 => {
                    let offset = 0x40 + (choice >> 16 & 15) as usize;
                    let _ = function.space.lock().unwrap().write(offset, data);
                    let (msix, space) = (&function.msix, &function.space);
                    msix.config_written(space, offset, data.len());
                }
                1 => function.msix.set_bus_master(choice >> 16 & 3 != 0),
                2 | 3 => {
                    function.msix.request((choice >> 16) as u16 % (VECTORS + 2));
                }
                4 => {
                    let mut data = data.to_vec();
                    function.msix.read(2, offset, &mut data);
                }
                _ => {
                    function.msix.write(2, offset, data);
                }
            }
            messages += sent().len();
            let state = function.msix.lock();
            if state.enabled && !state.function_masked && state.bus_master {
                assert!(state.vectors.iter().all(|v| v.masked || !v.pending));
            }
        }
        assert!(messages > 1000, "{messages} messages are too few");
    }

    /// Threads request interrupts and wait for them, while others change everything that
    /// decides about them.
    #[test]
    fn concurrent_changes_lose_and_repeat_nothing() {
        const SOURCES: usize = 3;
        const REQUESTS: u32 = 20_000;
        const CHANGES: u32 = 20_000;
        #[derive(Default)]
        struct Source {
            /// The only data that may be sent now.
            data: AtomicU32,
            sent: AtomicU32,
        }
        /// Tells the other threads about a panic, or they would go on until the limit.
        struct Tell<'a>(&'a AtomicBool);
        impl Drop for Tell<'_> {
            fn drop(&mut self) {
                self.0.fetch_or(thread::panicking(), Ordering::SeqCst);
            }
        }
        let has_failed = &AtomicBool::new(false);
        let sources: Arc<[Source; SOURCES]> = Arc::default();
        let wrong = Arc::new(AtomicU32::new(0));
        let (sink, wrong_sink) = (Arc::clone(&sources), Arc::clone(&wrong));
        let function = &Function::new(move |msi| {
            let source = &sink[(msi.address >> 12 & 0xff) as usize];
            if source.data.load(Ordering::SeqCst) != msi.data {
                wrong_sink.fetch_add(1, Ordering::SeqCst);
            }
            source.sent.fetch_add(1, Ordering::SeqCst);
        });
        function.set_control(true, false);
        function.msix.set_bus_master(true);
        let sent = |i: usize| sources[i].sent.load(Ordering::SeqCst);
        let all = || (0..SOURCES).map(sent).sum::<u32>();
        let requested = &AtomicU32::new(0);
        let changed = &[const { AtomicU32::new(0) }; 2 + SOURCES];
        // Everything continues until there was enough of everything.
        let start = Instant::now();
        let done = || {
            let changes = changed.iter().map(|c| c.load(Ordering::SeqCst)).min();
            let requests = requested.load(Ordering::SeqCst);
            assert!(!has_failed.load(Ordering::SeqCst), "see the other thread");
            assert!(start.elapsed() < LONGEST, "{requests} {changes:?}");
            requests >= REQUESTS && changes >= Some(CHANGES)
        };
        // Nothing may arrive between the return of `block` and `unblock`.
        let toggle = |i: usize, count: &dyn Fn() -> u32, block: &dyn Fn(), end: &dyn Fn()| {
            let _tell = Tell(has_failed);
            let mut without_yield = 0;
            while !done() {
                block();
                let before = count();
                for _ in 0..changed[i].load(Ordering::Relaxed) % 64 {
                    std::hint::spin_loop();
                }
                let after = count();
                end();
                assert_eq!(before, after);
                changed[i].fetch_add(1, Ordering::SeqCst);
                // If others need the CPU, each return takes many milliseconds. Then there are more changes
                // before the next one, or the test would need a quarter of an hour.
                if without_yield > 0 {
                    without_yield -= 1;
                    continue;
                }
                let begin = Instant::now();
                thread::yield_now();
                if begin.elapsed() > Duration::from_millis(1) {
                    without_yield = 32;
                }
            }
        };
        let counts = thread::scope(|s| {
            s.spawn(|| {
                let set = |mask| function.set_control(true, mask);
                toggle(0, &all, &|| set(true), &|| set(false));
            });
            s.spawn(|| {
                let set = |enabled| function.msix.set_bus_master(enabled);
                toggle(1, &all, &|| set(false), &|| set(true));
            });
            let (sources, sent, toggle, done) = (&sources, &sent, &toggle, &done);
            let requesters: Vec<_> = (0..SOURCES)
                .map(|i| {
                    let vector = i as u16;
                    s.spawn(move || {
                        let unblock = || {
                            let old = sources[i].data.fetch_add(1, Ordering::SeqCst);
                            let address = 0xfee0_0000 | (i as u64) << 12;
                            let data = old + 1;
                            function.set_message(vector, Msi { address, data });
                            function.mask(vector, false);
                        };
                        let block = || function.mask(vector, true);
                        toggle(2 + i, &|| sent(i), &block, &unblock);
                    });
                    s.spawn(move || {
                        let _tell = Tell(has_failed);
                        let mut count = 0;
                        while !done() {
                            assert!(function.msix.request(vector));
                            count += 1;
                            let wait = Instant::now();
                            while sent(i) < count {
                                // This also looks for a failure.
                                done();
                                assert!(wait.elapsed() < DEADLINE, "request {count} is lost");
                                thread::yield_now();
                            }
                            requested.fetch_add(1, Ordering::SeqCst);
                        }
                        count
                    })
                })
                .collect();
            let requesters = requesters.into_iter();
            requesters.map(|r| r.join().unwrap()).collect::<Vec<_>>()
        });
        assert_eq!((0..SOURCES).map(sent).collect::<Vec<_>>(), counts);
        assert_eq!(wrong.load(Ordering::SeqCst), 0, "old messages");
        assert_eq!(function.pending(), [0, 0]);
        let changes = changed.each_ref().map(|c| c.load(Ordering::SeqCst));
        println!("{counts:?} requests, {changes:?} changes");
    }
}
