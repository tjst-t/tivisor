//! A 16550A UART that only sends.
//!
//! The register behaviour follows the data sheet of the 16550A. There is no receive
//! path, so the empty transmitter is the only cause of interrupts.

use std::io::Write;
use std::sync::{Mutex, PoisonError};

use crate::bus::{ConfigChange, Device};
use crate::interrupts::IrqLine;

/// First I/O port of the first serial port of a PC.
pub const COM1: u16 = 0x3f8;
/// Interrupt input of the first serial port of a PC.
pub const COM1_IRQ: u8 = 4;
/// Number of I/O ports of a UART.
pub const PORTS: u32 = 8;

const IER_TRANSMITTER_EMPTY: u8 = 1 << 1;
const IIR_NONE: u8 = 0x01;
const IIR_TRANSMITTER_EMPTY: u8 = 0x02;
const IIR_FIFO_ENABLED: u8 = 0xc0;
const FCR_ENABLE: u8 = 1 << 0;
const LCR_DIVISOR_ACCESS: u8 = 1 << 7;
/// PCs connect the interrupt only while this output is active.
const MCR_OUT2: u8 = 1 << 3;
const MCR_LOOPBACK: u8 = 1 << 4;
/// The transmitter is always empty, because bytes are passed on immediately.
const LSR_TRANSMITTER_EMPTY: u8 = 0x60;
/// Carrier detect, data set ready and clear to send: a terminal is connected.
const MSR_CONNECTED: u8 = 0xb0;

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
                self.interrupt_enable = value & 0x0f;
            }
            2 => self.fifo_enabled = value & FCR_ENABLE != 0,
            3 => self.line_control = value,
            4 => self.modem_control = value & 0x1f,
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
}
