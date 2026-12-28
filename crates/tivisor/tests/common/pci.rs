//! PCI devices for tests.

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tivisor::bus::{ConfigChange, Device};
use tivisor::config_space::{Bar, BarKind, ConfigSpace, Decoding, ExpressKind, Identity};
use tivisor::interrupts::Interrupts;
use tivisor::msix::{Msix, MsixPlace};
use tivisor::pci::{IoCompletion, PciFunction, PciRoot, SlowOperations, StopCompletion};
use tivisor::serial::Serial;

/// Its BARs contain nothing but memory. The first 4 bytes of each are its ID.
pub struct TestDevice {
    space: Mutex<ConfigSpace>,
    content: [Mutex<Vec<u8>>; 6],
    /// See [`Self::hide_bars`].
    are_bars_hidden: AtomicBool,
}

impl TestDevice {
    pub const BARS: [(u8, Bar); 3] = [
        (
            0,
            Bar {
                kind: BarKind::Memory32,
                size: 0x1000,
            },
        ),
        (
            1,
            Bar {
                kind: BarKind::Ports,
                size: 0x10,
            },
        ),
        (
            2,
            Bar {
                kind: BarKind::Memory64 { prefetchable: true },
                size: 0x1_0000,
            },
        ),
    ];

    pub fn new(id: u32) -> Self {
        let device = Self::with_bars(&Self::BARS);
        for (index, _) in Self::BARS {
            let mut content = device.content[usize::from(index)].lock().unwrap();
            content[..4].copy_from_slice(&id.to_le_bytes());
        }
        device
    }

    /// A device with these BARs. The guest must not use those that are larger than 16 MiB.
    pub fn with_bars(bars: &[(u8, Bar)]) -> Self {
        let mut space = ConfigSpace::new(&Identity {
            vendor: 0x1234,
            device: 0x5678,
            class: [0xff, 0, 0],
            ..Identity::default()
        });
        let mut content = [const { Mutex::new(Vec::new()) }; 6];
        for &(index, bar) in bars {
            space.add_bar(index, bar);
            let content = content[usize::from(index)].get_mut().unwrap();
            content.resize(bar.size.min(16 << 20) as usize, 0);
        }
        Self {
            space: Mutex::new(space),
            content,
            are_bars_hidden: AtomicBool::new(false),
        }
    }

    /// Does not tell the VMM about the BARs while this is true. The guest finds them in any case. So a
    /// VM can be created whose BARs do not fit, which shows what the guest does then.
    #[allow(dead_code, reason = "not every test needs it")]
    pub fn hide_bars(&self, are_hidden: bool) {
        self.are_bars_hidden.store(are_hidden, Ordering::SeqCst);
    }

    /// The same for a place behind a root port.
    #[allow(dead_code, reason = "not every test needs it")]
    pub fn behind_port(bars: &[(u8, Bar)]) -> Self {
        let device = Self::with_bars(bars);
        let mut space = device.space.lock().unwrap();
        space.make_express(ExpressKind::Endpoint);
        drop(space);
        device
    }

    /// Adds devices in the slots 5 and 6, whose IDs are the same numbers.
    pub fn add_two(root: &mut PciRoot) -> [Arc<Self>; 2] {
        [5, 6].map(|slot| {
            let device = Arc::new(Self::new(slot.into()));
            root.add(slot, Arc::<Self>::clone(&device)).unwrap();
            device
        })
    }

    pub fn content(&self, bar: usize, offset: usize) -> u32 {
        let content = self.content[bar].lock().unwrap();
        u32::from_le_bytes(content[offset..offset + 4].try_into().unwrap())
    }
}

impl PciFunction for TestDevice {
    fn config_read(&self, offset: usize, data: &mut [u8]) {
        self.space.lock().unwrap().read(offset, data);
    }

    fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
        self.space.lock().unwrap().write(offset, data)
    }

    fn decoding(&self) -> Decoding {
        let mut decoding = self.space.lock().unwrap().decoding();
        if self.are_bars_hidden.load(Ordering::SeqCst) {
            decoding.bars = Default::default();
        }
        decoding
    }

    fn bar_read(&self, bar: u8, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        let content = self.content[usize::from(bar)].lock().unwrap();
        data.copy_from_slice(&content[offset as usize..][..data.len()]);
        None
    }

    fn bar_write(&self, bar: u8, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        let mut content = self.content[usize::from(bar)].lock().unwrap();
        // The ID is read-only.
        let start = offset as usize;
        for (i, byte) in (start..).zip(data).filter(|(i, _)| *i >= 4) {
            content[i] = *byte;
        }
        None
    }

    fn bus_master_disabled(&self, _: &mut SlowOperations, io: IoCompletion) {
        io.complete();
    }

    fn stop(&self, stopped: StopCompletion) {
        stopped.complete();
    }

    fn resume(&self, _: &mut SlowOperations) {}

    fn oldest_io(&self) -> Option<Instant> {
        None
    }
}

/// Collects what a guest writes.
#[derive(Clone, Default)]
struct Output(Arc<Mutex<Vec<u8>>>);

impl Write for Output {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A serial port with MSI-X and no other interrupt. It has the IDs of a card for which
/// the standard driver of Linux uses MSI-X.
pub struct MsixSerial {
    space: Mutex<ConfigSpace>,
    pub msix: Msix,
    serial: Serial<Output>,
    output: Output,
    /// Line control and interrupt enable.
    registers: Mutex<[u8; 2]>,
}

impl MsixSerial {
    const PLACE: MsixPlace = MsixPlace {
        bar: 2,
        table: 0x8000,
        pending_bits: 0x4000,
    };
    /// In the interrupt enable register, and the number of the interrupt in the
    /// identification.
    const TRANSMITTER_EMPTY: u8 = 1 << 1;

    pub fn new(interrupts: &Interrupts) -> Self {
        let mut space = ConfigSpace::new(&Identity {
            vendor: 0x9710,
            device: 0x9900,
            class: [0x07, 0x00, 0x02],
            subsystem_vendor: 0xa000,
            subsystem: 0x1000,
            ..Identity::default()
        });
        let (kind, size) = (BarKind::Ports, 8);
        space.add_bar(0, Bar { kind, size });
        let kind = BarKind::Memory64 { prefetchable: true };
        let size = 0x1_0000;
        space.add_bar(Self::PLACE.bar, Bar { kind, size });
        let output = Output::default();
        Self {
            msix: Msix::new(interrupts, &mut space, 4, Self::PLACE),
            space: Mutex::new(space),
            serial: Serial::new(output.clone(), None),
            output,
            registers: Mutex::default(),
        }
    }

    pub fn output(&self) -> Vec<u8> {
        self.output.0.lock().unwrap().clone()
    }

    /// The Message Control register.
    pub fn message_control(&self) -> u16 {
        u16::from_le_bytes(self.space.lock().unwrap().get(0x42))
    }

    /// Changes an interrupt identification that says "none" to "transmitter empty" while
    /// the driver has enabled that interrupt.
    ///
    /// A read of the register normally ends the interrupt. Linux tests that when it opens
    /// the port, and its interrupt handler on another CPU can be the first to read. Then
    /// Linux takes the port for a broken one, and sends without waiting for interrupts.
    fn keep_transmitter_interrupt(&self, identification: &mut u8) {
        const NONE: u8 = 1 << 0;
        let [_, enabled] = *self.registers.lock().unwrap();
        if enabled & Self::TRANSMITTER_EMPTY != 0 && *identification & NONE != 0 {
            *identification ^= NONE | Self::TRANSMITTER_EMPTY;
        }
    }

    /// Requests an interrupt each time the transmitter becomes empty, or when the driver
    /// enables that interrupt.
    fn after_write(&self, register: u64, value: u8) {
        const DIVISOR_ACCESS: u8 = 1 << 7;
        let mut registers = self.registers.lock().unwrap();
        let [line_control, enabled] = &mut *registers;
        let event = match register {
            0 | 1 if *line_control & DIVISOR_ACCESS != 0 => false,
            0 => *enabled & Self::TRANSMITTER_EMPTY != 0,
            1 => {
                let new = value & !*enabled;
                *enabled = value;
                new & Self::TRANSMITTER_EMPTY != 0
            }
            3 => {
                *line_control = value;
                false
            }
            _ => false,
        };
        drop(registers);
        if event {
            self.msix.request(0);
        }
    }
}

impl PciFunction for MsixSerial {
    fn config_read(&self, offset: usize, data: &mut [u8]) {
        self.space.lock().unwrap().read(offset, data);
    }

    fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
        let change = self.space.lock().unwrap().write(offset, data);
        self.msix.config_written(&self.space, offset, data.len());
        change
    }

    fn decoding(&self) -> Decoding {
        self.space.lock().unwrap().decoding()
    }

    fn bar_read(&self, bar: u8, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        if !self.msix.read(bar, offset, data) && bar == 0 {
            let change = self.serial.read(offset, data);
            if offset == 2 {
                self.keep_transmitter_interrupt(&mut data[0]);
            }
            return change;
        }
        None
    }

    fn bar_write(&self, bar: u8, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        if !self.msix.write(bar, offset, data) && bar == 0 {
            let _ = self.serial.write(offset, data);
            self.after_write(offset, data[0]);
        }
        None
    }

    fn bus_master_enabled(&self, _: &mut SlowOperations) {
        self.msix.set_bus_master(true);
    }

    fn bus_master_disabled(&self, _: &mut SlowOperations, io: IoCompletion) {
        self.msix.set_bus_master(false);
        io.complete();
    }

    fn stop(&self, stopped: StopCompletion) {
        stopped.complete();
    }

    fn resume(&self, _: &mut SlowOperations) {}

    fn oldest_io(&self) -> Option<Instant> {
        None
    }
}
