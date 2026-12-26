//! A 16550A UART.
//!
//! The register behaviour follows the data sheet of the 16550A. Bytes take no time on the line:
//! the transmitter is always empty, and what is below the trigger level of the receiver counts as
//! waiting for long enough, so it is reported at once. The line never has errors. Only the guest
//! can cause an overrun, in the loopback mode.

use std::collections::VecDeque;
use std::fmt;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::bus::{ConfigChange, Device};
use crate::device_state::InvalidState;
use crate::interrupts::IrqLine;
use crate::saved::format::record;

mod input;

use input::Receiver;
pub use input::SerialInput;
#[cfg(test)]
pub(crate) use input::TestEnd;

/// First I/O port of the first serial port of a PC.
pub const COM1: u16 = 0x3f8;
/// Interrupt input of the first serial port of a PC.
pub const COM1_IRQ: u8 = 4;
/// Number of I/O ports of a UART.
pub const PORTS: u32 = 8;

/// Bytes that the receiver keeps while its FIFO is enabled.
const FIFO_SIZE: usize = 16;

const IER_BITS: u8 = 0x0f;
const IER_RECEIVED: u8 = 1 << 0;
const IER_LINE_STATUS: u8 = 1 << 2;
const IER_TRANSMITTER_EMPTY: u8 = 1 << 1;
const IIR_NONE: u8 = 0x01;
const IIR_TRANSMITTER_EMPTY: u8 = 0x02;
const IIR_RECEIVED: u8 = 0x04;
const IIR_LINE_STATUS: u8 = 0x06;
/// Bytes below the trigger level wait.
const IIR_TIMEOUT: u8 = 0x0c;
/// Without the bit that tells a timeout from enough bytes. Both are about received bytes.
const IIR_KIND: u8 = 0x07;
const IIR_FIFO_ENABLED: u8 = 0xc0;
const FCR_ENABLE: u8 = 1 << 0;
const FCR_CLEAR_RECEIVER: u8 = 1 << 1;
const FCR_TRIGGER_SHIFT: u32 = 6;
/// How many bytes each value of the trigger field stands for.
const TRIGGER_LEVELS: [usize; 4] = [1, 4, 8, 14];
const LCR_DIVISOR_ACCESS: u8 = 1 << 7;
const MCR_BITS: u8 = 0x1f;
/// PCs connect the interrupt only while this output is active.
const MCR_OUT2: u8 = 1 << 3;
const MCR_LOOPBACK: u8 = 1 << 4;
/// The transmitter is always empty, because bytes are passed on immediately.
const LSR_TRANSMITTER_EMPTY: u8 = 0x60;
const LSR_DATA_READY: u8 = 1 << 0;
const LSR_OVERRUN: u8 = 1 << 1;
/// Carrier detect, data set ready and clear to send: a terminal is connected.
const MSR_CONNECTED: u8 = 0xb0;

/// The state of a UART, for saving and restoring a VM. Bytes that were sent are already in the
/// output, so nothing of them is left here.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SerialState {
    /// The divisor of the baud rate, which has no effect.
    pub divisor: [u8; 2],
    /// The interrupt enable register (IER).
    pub interrupt_enable: u8,
    /// Whether the FIFOs are enabled (bit 0 of the FCR).
    pub fifo_enabled: bool,
    /// The trigger level of the receiver, as in the bits 6 and 7 of the FCR. 0 without FIFOs.
    pub trigger: u8,
    /// The line control register (LCR).
    pub line_control: u8,
    /// The modem control register (MCR).
    pub modem_control: u8,
    /// The scratch register.
    pub scratch: u8,
    /// The transmitter became empty and nobody has read that from the IIR yet.
    pub transmitter_event: bool,
    /// Received bytes that the guest has not read yet, the oldest first. At most 16, or 1
    /// without FIFOs.
    pub received: Vec<u8>,
    /// Bytes were lost in the loopback mode, and nobody has read that from the LSR yet.
    pub overrun: bool,
}

record!(SerialState {
    divisor: [u8; 2],
    interrupt_enable: u8,
    fifo_enabled: bool,
    trigger: u8,
    line_control: u8,
    modem_control: u8,
    scratch: u8,
    transmitter_event: bool,
    received: Vec<u8> [FIFO_SIZE],
    overrun: bool,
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
                (
                    usize::from(self.trigger) < TRIGGER_LEVELS.len()
                        && (self.fifo_enabled || self.trigger == 0),
                    "trigger level",
                ),
                (
                    self.received.len() <= capacity(self.fifo_enabled),
                    "number of received bytes",
                ),
            ],
        )
    }
}

/// How many bytes the receiver keeps.
fn capacity(fifo_enabled: bool) -> usize {
    if fifo_enabled { FIFO_SIZE } else { 1 }
}

struct Registers<W> {
    output: W,
    irq: Option<IrqLine>,
    divisor: [u8; 2],
    interrupt_enable: u8,
    fifo_enabled: bool,
    trigger: u8,
    line_control: u8,
    modem_control: u8,
    scratch: u8,
    /// The transmitter became empty and nobody has read that from the IIR yet.
    transmitter_event: bool,
    received: VecDeque<u8>,
    overrun: bool,
    /// How many [`StoppedInput`] exist.
    stops: usize,
    /// Where the received bytes come from.
    input: Option<SerialInput>,
    /// The input waits until [`Self::accepts`] is true.
    input_waits: bool,
}

/// The UART. Bytes that the guest sends go to `W`.
///
/// `W` is called on the thread of the vCPU and must not block for long. The guest
/// decides how much is written, so `W` must limit what it keeps (S-G3). Bytes that
/// it fails to write are lost, as on a cable that is not connected.
///
/// The UART is locked while it calls `W`, and [`SerialInput::send`] and [`SerialInput::wait`] lock it
/// too. To answer the guest, `W` must therefore pass the bytes on to another thread. If `W` called
/// one of these functions for the same VM, or waited for a lock whose owner calls one, the vCPU
/// would never continue.
///
/// The thread of a vCPU of [`VcpuThreads`](crate::vcpu_threads::VcpuThreads) can only make a few
/// system calls. `W` can use locks and channels, but for example not write to a file.
pub struct Serial<W>(Arc<Mutex<Registers<W>>>);

impl<W: Write + Send> Serial<W> {
    /// Creates a UART in its reset state. Without `irq`, drivers have to poll.
    pub fn new(output: W, irq: Option<IrqLine>) -> Self {
        Self(Arc::new(Mutex::new(Registers {
            output,
            irq,
            divisor: [0; 2],
            interrupt_enable: 0,
            fifo_enabled: false,
            trigger: 0,
            line_control: 0,
            modem_control: 0,
            scratch: 0,
            transmitter_event: false,
            received: VecDeque::with_capacity(FIFO_SIZE),
            overrun: false,
            stops: 0,
            input: None,
            input_waits: false,
        })))
    }

    /// Lets the guest receive what `input` sends, until this UART is dropped or the input is
    /// connected to another one. A UART has one input at a time, and only one thread can connect
    /// one.
    ///
    /// A UART whose state is still to be set must not be connected yet.
    pub fn connect(&self, input: &SerialInput)
    where
        W: 'static,
    {
        let before = self.lock().input.replace(input.clone());
        if let Some(before) = before.filter(|before| !before.is_same(input)) {
            before.disconnect(&self.receiver());
        }
        input.connect(self.receiver());
    }

    fn receiver(&self) -> Arc<dyn Receiver>
    where
        W: 'static,
    {
        Arc::<Mutex<Registers<W>>>::clone(&self.0)
    }

    /// Accepts no input until the result is dropped, so that no byte is missing in a saved state
    /// and no interrupt comes during a save. The input waits.
    pub(crate) fn stop_input(self: &Arc<Self>) -> StoppedInput
    where
        W: 'static,
    {
        self.lock().stops += 1;
        StoppedInput {
            receiver: self.receiver(),
            is_abandoned: AtomicBool::new(false),
        }
    }

    /// Takes the state while all vCPUs are stopped.
    pub fn state(&self) -> SerialState {
        let registers = self.lock();
        // Names all fields, so that none can be forgotten.
        let &Registers {
            output: _,
            // Follows from the others.
            irq: _,
            divisor,
            interrupt_enable,
            fifo_enabled,
            trigger,
            line_control,
            modem_control,
            scratch,
            transmitter_event,
            ref received,
            overrun,
            // Not of the guest.
            stops: _,
            input: _,
            input_waits: _,
        } = &*registers;
        SerialState {
            divisor,
            interrupt_enable,
            fifo_enabled,
            trigger,
            line_control,
            modem_control,
            scratch,
            transmitter_event,
            received: received.iter().copied().collect(),
            overrun,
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
            trigger,
            line_control,
            modem_control,
            scratch,
            transmitter_event,
            ref received,
            overrun,
        } = state;
        let mut registers = self.lock();
        registers.divisor = divisor;
        registers.interrupt_enable = interrupt_enable;
        registers.fifo_enabled = fifo_enabled;
        registers.line_control = line_control;
        registers.modem_control = modem_control;
        registers.scratch = scratch;
        registers.transmitter_event = transmitter_event;
        registers.trigger = trigger;
        registers.received.clear();
        registers.received.extend(received);
        registers.overrun = overrun;
        registers.update_irq();
        Ok(())
    }
}

impl<W> Serial<W> {
    fn lock(&self) -> MutexGuard<'_, Registers<W>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl<W> Drop for Serial<W> {
    fn drop(&mut self) {
        let input = self.lock().input.take();
        if let Some(input) = input {
            input.disconnect(&self.0);
        }
    }
}

impl<W: Write> Registers<W> {
    fn divisor_access(&self) -> bool {
        self.line_control & LCR_DIVISOR_ACCESS != 0
    }

    fn read(&mut self, register: u64) -> u8 {
        match register {
            0 | 1 if self.divisor_access() => self.divisor[register as usize],
            0 => self.read_received(),
            1 => self.interrupt_enable,
            2 => self.identify_interrupt(),
            3 => self.line_control,
            4 => self.modem_control,
            5 => self.line_status(),
            6 => self.modem_status(),
            7 => self.scratch,
            _ => 0xff,
        }
    }

    /// Each read ends the interrupt, and any cause that is left, also the transmitter, makes the
    /// next one. Some drivers take only what one interrupt promises, and do not look at the IIR
    /// again. Without a new edge they would never handle the rest. The host can fill the FIFO at any
    /// time, so the number of bytes does not tell what the driver knows about.
    fn read_received(&mut self) -> u8 {
        let was_cause = matches!(self.cause(), IIR_RECEIVED | IIR_TIMEOUT);
        let byte = self.received.pop_front().unwrap_or(0);
        if was_cause && let Some(irq) = &mut self.irq {
            // The end of this access makes it active again if a cause is left.
            irq.set(false);
        }
        byte
    }

    fn write(&mut self, register: u64, value: u8) {
        match register {
            0 | 1 if self.divisor_access() => self.divisor[register as usize] = value,
            0 => {
                if self.is_loopback() {
                    self.receive_loopback(value);
                } else {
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
            2 => self.control_fifos(value),
            3 => self.line_control = value,
            4 => self.modem_control = value & MCR_BITS,
            7 => self.scratch = value,
            // The status registers are read-only.
            _ => {}
        }
    }

    fn is_loopback(&self) -> bool {
        self.modem_control & MCR_LOOPBACK != 0
    }

    /// The other bits have no effect without the first one.
    fn control_fifos(&mut self, value: u8) {
        let enable = value & FCR_ENABLE != 0;
        // A change of the mode clears the FIFOs too.
        if enable != self.fifo_enabled || enable && value & FCR_CLEAR_RECEIVER != 0 {
            self.received.clear();
        }
        self.fifo_enabled = enable;
        self.trigger = if enable {
            value >> FCR_TRIGGER_SHIFT
        } else {
            0
        };
    }

    /// The transmitter sends to the receiver, which can be full.
    fn receive_loopback(&mut self, value: u8) {
        if self.received.len() < capacity(self.fifo_enabled) {
            self.received.push_back(value);
            return;
        }
        self.overrun = true;
        // With FIFOs, the new byte is lost. Without, the old one.
        if !self.fifo_enabled {
            self.received[0] = value;
        }
    }

    /// Reading this register acknowledges the overrun.
    fn line_status(&mut self) -> u8 {
        let mut status = LSR_TRANSMITTER_EMPTY;
        if !self.received.is_empty() {
            status |= LSR_DATA_READY;
        }
        if std::mem::take(&mut self.overrun) {
            status |= LSR_OVERRUN;
        }
        status
    }

    /// The enabled cause with the highest priority, as in the IIR.
    fn cause(&self) -> u8 {
        let enabled = |bit| self.interrupt_enable & bit != 0;
        if self.overrun && enabled(IER_LINE_STATUS) {
            IIR_LINE_STATUS
        } else if !self.received.is_empty() && enabled(IER_RECEIVED) {
            if self.received.len() >= TRIGGER_LEVELS[usize::from(self.trigger)] {
                IIR_RECEIVED
            } else {
                IIR_TIMEOUT
            }
        } else if self.transmitter_event && enabled(IER_TRANSMITTER_EMPTY) {
            IIR_TRANSMITTER_EMPTY
        } else {
            IIR_NONE
        }
    }

    fn update_irq(&mut self) {
        let connected = self.modem_control & (MCR_OUT2 | MCR_LOOPBACK) == MCR_OUT2;
        let active = connected && self.cause() != IIR_NONE;
        if let Some(irq) = &mut self.irq {
            irq.set(active);
        }
    }

    /// Ends the interrupt if an access has changed what it was about, for example by reading the
    /// LSR after an overrun, or by disabling one of the interrupts. `before` is the cause before
    /// the access. As with [`Self::read_received`], any cause that is left then makes the next
    /// interrupt, because the driver may only handle the one that it has seen in the IIR.
    fn end_other_cause(&mut self, before: u8) {
        if (self.cause() ^ before) & IIR_KIND != 0
            && let Some(irq) = &mut self.irq
        {
            // The end of this access makes it active again.
            irq.set(false);
        }
    }

    /// Reading this register acknowledges that the transmitter is empty, if it reports that.
    fn identify_interrupt(&mut self) -> u8 {
        let cause = self.cause();
        if cause == IIR_TRANSMITTER_EMPTY {
            self.transmitter_event = false;
        }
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

impl<W> Registers<W> {
    /// Whether at least one byte of the input has a place. In the loopback mode, the receiver is
    /// not connected to the line. The bytes wait instead of being lost.
    fn accepts(&self) -> bool {
        self.stops == 0
            && self.modem_control & MCR_LOOPBACK == 0
            && self.received.len() < capacity(self.fifo_enabled)
    }

    /// The input that has to be told that it can go on. The caller releases the lock first,
    /// because the input takes both locks in the other order.
    fn waiting_input(&mut self) -> Option<SerialInput> {
        if self.input_waits && self.accepts() {
            self.input_waits = false;
            return self.input.clone();
        }
        None
    }
}

fn wake(input: Option<SerialInput>) {
    if let Some(input) = input {
        input.wake();
    }
}

impl<W: Write + Send> Receiver for Mutex<Registers<W>> {
    fn receive(&self, data: &[u8]) -> usize {
        let mut registers = self.lock().unwrap_or_else(PoisonError::into_inner);
        if !registers.accepts() {
            return 0;
        }
        let free = capacity(registers.fifo_enabled) - registers.received.len();
        let len = data.len().min(free);
        registers.received.extend(&data[..len]);
        registers.update_irq();
        len
    }

    fn accepts_or_wakes(&self) -> bool {
        let mut registers = self.lock().unwrap_or_else(PoisonError::into_inner);
        let accepts = registers.accepts();
        registers.input_waits = !accepts;
        accepts
    }

    fn continue_input(&self) {
        let mut registers = self.lock().unwrap_or_else(PoisonError::into_inner);
        registers.stops -= 1;
        let input = registers.waiting_input();
        drop(registers);
        wake(input);
    }
}

/// A UART accepts no input until this is dropped.
#[must_use = "the input continues when this is dropped"]
pub(crate) struct StoppedInput {
    receiver: Arc<dyn Receiver>,
    is_abandoned: AtomicBool,
}

impl StoppedInput {
    /// The VM ends, so its UART never accepts input again. The bytes would be lost.
    pub(crate) fn abandon(&self) {
        self.is_abandoned.store(true, Ordering::Relaxed);
    }
}

impl fmt::Debug for StoppedInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoppedInput").finish_non_exhaustive()
    }
}

impl Drop for StoppedInput {
    fn drop(&mut self) {
        if !self.is_abandoned.load(Ordering::Relaxed) {
            self.receiver.continue_input();
        }
    }
}

impl<W: Write + Send> Device for Serial<W> {
    // The registers are 8 bits wide, so wider accesses reach several of them.
    fn read(&self, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        let mut registers = self.lock();
        for (register, byte) in (offset..).zip(data) {
            let before = registers.cause();
            *byte = registers.read(register);
            registers.end_other_cause(before);
        }
        registers.update_irq();
        let input = registers.waiting_input();
        drop(registers);
        wake(input);
        None
    }

    fn write(&self, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        let mut registers = self.lock();
        for (register, &byte) in (offset..).zip(data) {
            let before = registers.cause();
            registers.write(register, byte);
            registers.end_other_cause(before);
            registers.update_irq();
        }
        let input = registers.waiting_input();
        drop(registers);
        wake(input);
        None
    }
}

#[cfg(test)]
mod tests;
