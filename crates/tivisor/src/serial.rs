//! A 16550A UART that only sends.
//!
//! The register behaviour follows the data sheet of the 16550A. There is no receive
//! path, so the empty transmitter is the only cause of interrupts.

use std::io::Write;
use std::sync::{Mutex, PoisonError};

use crate::bus::{ConfigChange, Device};
use crate::device_state::InvalidState;
use crate::interrupts::IrqLine;
use crate::saved::format::record;

/// First I/O port of the first serial port of a PC.
pub const COM1: u16 = 0x3f8;
/// Interrupt input of the first serial port of a PC.
pub const COM1_IRQ: u8 = 4;
/// Number of I/O ports of a UART.
pub const PORTS: u32 = 8;

const IER_BITS: u8 = 0x0f;
const IER_TRANSMITTER_EMPTY: u8 = 1 << 1;
const IIR_NONE: u8 = 0x01;
const IIR_TRANSMITTER_EMPTY: u8 = 0x02;
const IIR_FIFO_ENABLED: u8 = 0xc0;
const FCR_ENABLE: u8 = 1 << 0;
const LCR_DIVISOR_ACCESS: u8 = 1 << 7;
const MCR_BITS: u8 = 0x1f;
/// PCs connect the interrupt only while this output is active.
const MCR_OUT2: u8 = 1 << 3;
const MCR_LOOPBACK: u8 = 1 << 4;
/// The transmitter is always empty, because bytes are passed on immediately.
const LSR_TRANSMITTER_EMPTY: u8 = 0x60;
/// Carrier detect, data set ready and clear to send: a terminal is connected.
const MSR_CONNECTED: u8 = 0xb0;

/// The state of a UART, for saving and restoring a VM. Bytes that were sent are already in the
/// output, so nothing of them is left here.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SerialState {
    /// The divisor of the baud rate, which has no effect.
    pub divisor: [u8; 2],
    /// The interrupt enable register (IER).
    pub interrupt_enable: u8,
    /// Whether the FIFOs are enabled, which is the only bit of the FCR that is stored.
    pub fifo_enabled: bool,
    /// The line control register (LCR).
    pub line_control: u8,
    /// The modem control register (MCR).
    pub modem_control: u8,
    /// The scratch register.
    pub scratch: u8,
    /// The transmitter became empty and nobody has read that from the IIR yet.
    pub transmitter_event: bool,
}

record!(SerialState {
    divisor: [u8; 2],
    interrupt_enable: u8,
    fifo_enabled: bool,
    line_control: u8,
    modem_control: u8,
    scratch: u8,
    transmitter_event: bool,
} check SerialState::check);

impl SerialState {
    fn check(&self) -> Result<(), InvalidState> {
        InvalidState::check(
            "serial port",
            &[
                (
                    self.interrupt_enable & !IER_BITS == 0,
                    "interrupt enable register",
                ),
                (
                    self.modem_control & !MCR_BITS == 0,
                    "modem control register",
                ),
            ],
        )
    }
}

struct Registers<W> {
    output: W,
    irq: Option<IrqLine>,
    divisor: [u8; 2],
    interrupt_enable: u8,
    fifo_enabled: bool,
    line_control: u8,
    modem_control: u8,
    scratch: u8,
    /// The transmitter became empty and nobody has read that from the IIR yet.
    transmitter_event: bool,
}

/// The UART. Bytes that the guest sends go to `W`.
///
/// `W` is called on the thread of the vCPU and must not block for long. The guest
/// decides how much is written, so `W` must limit what it keeps (S-G3). Bytes that
/// it fails to write are lost, as on a cable that is not connected.
///
/// The thread of a vCPU of [`VcpuThreads`](crate::vcpu_threads::VcpuThreads) can only make a few
/// system calls. `W` can use locks and channels, but for example not write to a file.
pub struct Serial<W>(Mutex<Registers<W>>);

impl<W: Write + Send> Serial<W> {
    /// Creates a UART in its reset state. Without `irq`, drivers have to poll.
    pub fn new(output: W, irq: Option<IrqLine>) -> Self {
        Self(Mutex::new(Registers {
            output,
            irq,
            divisor: [0; 2],
            interrupt_enable: 0,
            fifo_enabled: false,
            line_control: 0,
            modem_control: 0,
            scratch: 0,
            transmitter_event: false,
        }))
    }

    /// Takes the state while all vCPUs are stopped.
    pub fn state(&self) -> SerialState {
        let registers = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        // Names all fields, so that none can be forgotten.
        let &Registers {
            output: _,
            // Follows from the others.
            irq: _,
            divisor,
            interrupt_enable,
            fifo_enabled,
            line_control,
            modem_control,
            scratch,
            transmitter_event,
        } = &*registers;
        SerialState {
            divisor,
            interrupt_enable,
            fifo_enabled,
            line_control,
            modem_control,
            scratch,
            transmitter_event,
        }
    }

    /// Continues with a state, before any vCPU has run. The output stays the same. This also
    /// sets the interrupt line.
    pub fn set_state(&self, state: &SerialState) -> Result<(), InvalidState> {
        state.check()?;
        // Names all fields, so that none can be forgotten.
        let &SerialState {
            divisor,
            interrupt_enable,
            fifo_enabled,
            line_control,
            modem_control,
            scratch,
            transmitter_event,
        } = state;
        let mut registers = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        registers.divisor = divisor;
        registers.interrupt_enable = interrupt_enable;
        registers.fifo_enabled = fifo_enabled;
        registers.line_control = line_control;
        registers.modem_control = modem_control;
        registers.scratch = scratch;
        registers.transmitter_event = transmitter_event;
        registers.update_irq();
        Ok(())
    }
}

impl<W: Write> Registers<W> {
    fn divisor_access(&self) -> bool {
        self.line_control & LCR_DIVISOR_ACCESS != 0
    }

    fn read(&mut self, register: u64) -> u8 {
        match register {
            0 | 1 if self.divisor_access() => self.divisor[register as usize],
            0 => 0,
            1 => self.interrupt_enable,
            2 => self.identify_interrupt(),
            3 => self.line_control,
            4 => self.modem_control,
            5 => LSR_TRANSMITTER_EMPTY,
            6 => self.modem_status(),
            7 => self.scratch,
            _ => 0xff,
        }
    }

    fn write(&mut self, register: u64, value: u8) {
        match register {
            0 | 1 if self.divisor_access() => self.divisor[register as usize] = value,
            0 => {
                if self.modem_control & MCR_LOOPBACK == 0 {
                    let _ = self.output.write_all(&[value]);
                }
                // The byte ends the current interrupt, and is sent at once. A driver
                // that does not read the IIR needs the new edge.
                self.transmitter_event = false;
                self.update_irq();
                self.transmitter_event = true;
            }
            1 => {
                let enabled = value & !self.interrupt_enable;
                if enabled & IER_TRANSMITTER_EMPTY != 0 {
                    self.transmitter_event = true;
                }
                self.interrupt_enable = value & IER_BITS;
            }
            2 => self.fifo_enabled = value & FCR_ENABLE != 0,
            3 => self.line_control = value,
            4 => self.modem_control = value & MCR_BITS,
            7 => self.scratch = value,
            // The status registers are read-only.
            _ => {}
        }
    }

    fn interrupt_pending(&self) -> bool {
        self.transmitter_event && self.interrupt_enable & IER_TRANSMITTER_EMPTY != 0
    }

    fn update_irq(&mut self) {
        let connected = self.modem_control & (MCR_OUT2 | MCR_LOOPBACK) == MCR_OUT2;
        let active = connected && self.interrupt_pending();
        if let Some(irq) = &mut self.irq {
            irq.set(active);
        }
    }

    /// Reading this register acknowledges the event that it reports.
    fn identify_interrupt(&mut self) -> u8 {
        let cause = if self.interrupt_pending() {
            self.transmitter_event = false;
            IIR_TRANSMITTER_EMPTY
        } else {
            IIR_NONE
        };
        cause
            | if self.fifo_enabled {
                IIR_FIFO_ENABLED
            } else {
                0
            }
    }

    fn modem_status(&self) -> u8 {
        let control = self.modem_control;
        if control & MCR_LOOPBACK == 0 {
            return MSR_CONNECTED;
        }
        // DTR, RTS, OUT1 and OUT2 are connected to DSR, CTS, RI and DCD.
        (control & 1) << 5 | (control & 2) << 3 | (control & 4) << 4 | (control & 8) << 4
    }
}

impl<W: Write + Send> Device for Serial<W> {
    // The registers are 8 bits wide, so wider accesses reach several of them.
    fn read(&self, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        let mut registers = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        for (register, byte) in (offset..).zip(data) {
            *byte = registers.read(register);
        }
        registers.update_irq();
        None
    }

    fn write(&self, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        let mut registers = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        for (register, &byte) in (offset..).zip(data) {
            registers.write(register, byte);
            registers.update_irq();
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::mpsc;

    use super::*;
    use crate::address_map::AddressMap;
    use crate::device_state::random_numbers;
    use crate::host::Host;
    use crate::topology::Topology;
    use crate::vm::VmBuilder;

    struct Sink(mpsc::Sender<u8>);

    impl Write for Sink {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            for &byte in data {
                self.0.send(byte).map_err(io::Error::other)?;
            }
            Ok(data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn serial() -> (Serial<Sink>, mpsc::Receiver<u8>) {
        let (sender, output) = mpsc::channel();
        (Serial::new(Sink(sender), None), output)
    }

    fn read(serial: &Serial<Sink>, register: u64) -> u8 {
        let mut data = [0xff];
        assert_eq!(serial.read(register, &mut data), None);
        data[0]
    }

    fn write(serial: &Serial<Sink>, register: u64, value: u8) {
        assert_eq!(serial.write(register, &[value]), None);
    }

    #[test]
    fn sends_bytes_and_is_always_ready() {
        let (serial, output) = serial();
        for byte in *b"ok" {
            assert_eq!(read(&serial, 5) & 0x20, 0x20);
            write(&serial, 0, byte);
        }
        assert_eq!(output.try_iter().collect::<Vec<_>>(), b"ok");
        assert_eq!(read(&serial, 5) & 1, 0, "nothing is received");
    }

    #[test]
    fn divisor_is_not_sent() {
        let (serial, output) = serial();
        write(&serial, 1, 0x05);
        write(&serial, 3, 0x83);
        write(&serial, 0, 0x01);
        write(&serial, 1, 0x02);
        assert_eq!((read(&serial, 0), read(&serial, 1)), (0x01, 0x02));
        write(&serial, 3, 0x03);
        assert_eq!(read(&serial, 1), 0x05, "the other register is unchanged");
        assert_eq!(output.try_iter().count(), 0);
    }

    #[test]
    fn transmitter_event_is_reported_once_until_the_next_byte() {
        let (serial, _output) = serial();
        write(&serial, 0, b'a');
        assert_eq!(read(&serial, 2), 0x01, "not enabled");
        write(&serial, 1, 0x02);
        assert_eq!(read(&serial, 2), 0x02);
        assert_eq!(read(&serial, 2), 0x01, "acknowledged by the first read");
        write(&serial, 0, b'b');
        assert_eq!(read(&serial, 2), 0x02);
        // Enabling it again while the transmitter is empty reports it again.
        write(&serial, 1, 0);
        write(&serial, 1, 0x02);
        assert_eq!(read(&serial, 2), 0x02);
    }

    #[test]
    fn drivers_can_identify_a_16550a() {
        let (serial, output) = serial();
        write(&serial, 1, 0xff);
        assert_eq!(read(&serial, 1), 0x0f, "the upper bits do not exist");
        write(&serial, 1, 0);
        write(&serial, 2, 0x01);
        assert_eq!(read(&serial, 2), 0xc1, "FIFOs work");
        write(&serial, 2, 0);
        assert_eq!(read(&serial, 2), 0x01);
        write(&serial, 7, 0x5a);
        assert_eq!(read(&serial, 7), 0x5a);

        assert_eq!(read(&serial, 6), 0xb0);
        for (control, status) in [(0x11, 0x20), (0x12, 0x10), (0x14, 0x40), (0x18, 0x80)] {
            write(&serial, 4, control);
            assert_eq!(read(&serial, 6), status);
        }
        write(&serial, 0, b'x');
        assert_eq!(output.try_iter().count(), 0, "loopback sends nothing");
    }

    #[test]
    fn wide_accesses_and_a_failing_output_are_harmless() {
        let (serial, output) = serial();
        assert_eq!(serial.write(6, &[1, 2, 3, 4]), None);
        let mut data = [0; 4];
        assert_eq!(serial.read(6, &mut data), None);
        assert_eq!(data, [0xb0, 2, 0xff, 0xff]);
        drop(output);
        write(&serial, 0, b'a');
        assert_eq!(read(&serial, 5), 0x60);
    }

    /// Two UARTs of one VM, each with an interrupt input of its own.
    fn connected() -> [(Serial<Sink>, mpsc::Receiver<u8>); 2] {
        let host = Host::open().unwrap();
        let map = AddressMap::direct_boot(2 << 20, host.guest_address_bits().unwrap()).unwrap();
        let vm = VmBuilder::new(&host, &map, Topology::one_package(1));
        let vm = vm.unwrap().build();
        [COM1_IRQ, 3].map(|input| {
            let (sender, output) = mpsc::channel();
            let line = vm.interrupts().line(input);
            assert!(line.is_some());
            (Serial::new(Sink(sender), line), output)
        })
    }

    fn irq_is_active(serial: &Serial<Sink>) -> bool {
        serial.0.lock().unwrap().irq.as_ref().unwrap().is_active()
    }

    /// Accesses a register, and returns what was read.
    fn random_access(serial: &Serial<Sink>, bits: u64) -> Option<u8> {
        let register = bits & 7;
        if bits & 0x18 == 0 {
            return Some(read(serial, register));
        }
        // Often what a driver uses.
        let value = match bits >> 8 & 3 {
            0 => (bits >> 16) as u8,
            1 => 0x0b,
            _ => 0x02,
        };
        write(serial, register, value);
        None
    }

    #[test]
    fn a_restored_uart_behaves_like_the_saved_one() {
        let [(saved, saved_output), (restored, restored_output)] = connected();
        let mut active = 0;
        for seed in 0..1000 {
            let mut random = random_numbers(seed);
            saved.set_state(&SerialState::default()).unwrap();
            for _ in 0..random() % 50 {
                random_access(&saved, random());
            }
            let state = saved.state();
            assert_eq!(saved.state(), state, "taking it changes nothing");
            restored.set_state(&state).unwrap();
            assert_eq!(restored.state(), state);
            assert_eq!(
                restored_output.try_iter().count(),
                0,
                "nothing is sent again"
            );
            saved_output.try_iter().for_each(drop);
            active += u32::from(irq_is_active(&saved));
            for _ in 0..20 {
                assert_eq!(
                    irq_is_active(&restored),
                    irq_is_active(&saved),
                    "{state:x?}"
                );
                let access = random();
                assert_eq!(
                    random_access(&restored, access),
                    random_access(&saved, access)
                );
            }
            for register in 0..8 {
                assert_eq!(read(&restored, register), read(&saved, register));
            }
            let sent: Vec<_> = saved_output.try_iter().collect();
            assert_eq!(restored_output.try_iter().collect::<Vec<_>>(), sent);
        }
        assert!((50..950).contains(&active), "{active}");
    }

    #[test]
    fn a_state_with_bits_that_do_not_exist_is_refused() {
        let (serial, _output) = serial();
        let good = SerialState {
            divisor: [0xff; 2],
            interrupt_enable: 0x0f,
            fifo_enabled: true,
            line_control: 0xff,
            modem_control: 0x1f,
            scratch: 0xff,
            transmitter_event: true,
        };
        serial.set_state(&good).unwrap();
        for bit in (0..8).map(|bit| 1 << bit) {
            let mut wrong = Vec::new();
            if bit > 0x0f {
                let interrupt_enable = bit;
                let state = SerialState {
                    interrupt_enable,
                    ..good
                };
                wrong.push(("interrupt enable register", state));
            }
            if bit > 0x1f {
                let modem_control = bit;
                let state = SerialState {
                    modem_control,
                    ..good
                };
                wrong.push(("modem control register", state));
            }
            for (item, state) in wrong {
                let device = "serial port";
                assert_eq!(serial.set_state(&state), Err(InvalidState { device, item }));
                assert_eq!(serial.state(), good, "unchanged");
            }
        }
    }
}
