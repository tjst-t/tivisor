//! The registers (2 in `07-variable-interface.md`).

use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tivisor_common::generation::Generation;
use tivisor_common::variables::{Phase, Reply, Request};

use super::request::{self, Place, Status, Wanted};
use super::thread::{LOOK_INTERVAL, Variables, VariablesFault};
use crate::address_map::UEFI_VARIABLES;
use crate::bus::{BusEditor, BusError, ConfigChange, Device};
use crate::memory::GuestMemory;

/// What the firmware reads to find out whether the device exists.
const MAGIC: u16 = 0x0ef1;

const RESET: u16 = 0x01;
const REQUEST: u16 = 0x02;

/// A request whose reply is not in the RAM yet.
#[derive(Debug)]
struct Current {
    place: Place,
    /// Disconnected if there will be no reply.
    reply: Receiver<Reply>,
}

#[derive(Debug)]
struct Registers {
    /// Any values. They are only looked at when a request begins.
    size: u32,
    address: u64,
    status: Status,
    /// It only goes forward. The other process learns it after this.
    phase: Phase,
    was_used: bool,
    /// Until the vCPU takes it to wait for it. The status is [`Status::Busy`] for longer.
    current: Option<Current>,
}

/// How the wait for a reply has ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "the guest must not continue without a reply"]
pub(crate) enum Waited {
    /// The guest has the reply.
    Done,
    /// The VM ends, so nobody needs the reply.
    Ended,
    /// There will be no reply. The guest must never continue.
    Failed,
}

/// The device of one VM.
#[derive(Debug)]
pub(crate) struct VariableDevice {
    memory: Arc<GuestMemory>,
    variables: Variables,
    registers: Mutex<Registers>,
}

impl VariableDevice {
    /// The number of bytes from the first register.
    pub(crate) const LEN: u64 = 0x20;

    /// A device as after a reset. The other process has to be at the start too.
    pub(crate) fn new(memory: Arc<GuestMemory>, variables: Variables) -> Self {
        Self {
            memory,
            variables,
            registers: Mutex::new(Registers {
                size: 0,
                address: 0,
                status: Status::Success,
                phase: Phase::Start,
                was_used: false,
                current: None,
            }),
        }
    }

    /// Adds the device to a new VM. It stays there.
    pub(crate) fn attach(
        editor: &mut BusEditor,
        memory: Arc<GuestMemory>,
        variables: Variables,
    ) -> Result<(), BusError> {
        let device = Arc::new(Self::new(memory, variables));
        let registers: Arc<dyn Device> = Arc::<Self>::clone(&device);
        editor.add_mmio(UEFI_VARIABLES.start(), Self::LEN, registers)?;
        editor.variables = Some(device);
        Ok(())
    }

    fn registers(&self) -> MutexGuard<'_, Registers> {
        self.registers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// See [`Variables::activate`].
    pub(crate) fn activate(&self, generation: Generation) -> Result<(), VariablesFault> {
        self.variables.activate(generation)
    }

    /// Whether the firmware has sent a request for the variables since the start of this VM. Another
    /// firmware than the right one does not.
    pub(crate) fn was_used(&self) -> bool {
        self.registers().was_used
    }

    /// Reads a register. `data` has only ones, which stay for everything that is no register.
    pub(crate) fn read(&self, offset: u64, data: &mut [u8]) {
        let registers = self.registers();
        let value = match (offset, data.len()) {
            (0x00, 2) => MAGIC.into(),
            (0x02, 2) => registers.status as u64,
            (0x04, 4) => registers.size.into(),
            (0x08, 4) => registers.address & u64::from(u32::MAX),
            (0x0c, 4) => registers.address >> 32,
            // The transfer without DMA is not offered: no data, no checksum and no such bit.
            (0x10, 1 | 2 | 4 | 8) | (0x18 | 0x1c, 4) => 0,
            _ => return,
        };
        let len = data.len();
        data.copy_from_slice(&value.to_le_bytes()[..len]);
    }

    /// Writes a register. If this returns true, the vCPU has to call [`Self::wait`] before the guest
    /// continues, and without any lock.
    #[must_use = "the guest must not continue without a reply"]
    pub(crate) fn write(&self, offset: u64, data: &[u8]) -> bool {
        let mut registers = self.registers();
        // Waiting for the other vCPU would let the time grow with the number of vCPUs.
        if registers.status == Status::Busy {
            return false;
        }
        match (offset, data) {
            (0x02, &[a, b]) => return self.command(&mut registers, u16::from_le_bytes([a, b])),
            (0x04, &[a, b, c, d]) => registers.size = u32::from_le_bytes([a, b, c, d]),
            (0x08, &[a, b, c, d]) => {
                let low = u32::from_le_bytes([a, b, c, d]);
                registers.address = registers.address >> 32 << 32 | u64::from(low);
            }
            (0x0c, &[a, b, c, d]) => {
                let high = u32::from_le_bytes([a, b, c, d]);
                let low = registers.address & u64::from(u32::MAX);
                registers.address = u64::from(high) << 32 | low;
            }
            _ => {}
        }
        false
    }

    fn command(&self, registers: &mut Registers, command: u16) -> bool {
        match command {
            RESET => {
                registers.size = 0;
                registers.address = 0;
                registers.status = Status::Success;
            }
            REQUEST => return self.request(registers),
            _ => registers.status = Status::Unsupported,
        }
        false
    }

    fn request(&self, registers: &mut Registers) -> bool {
        let read = request::read(&self.memory, registers.address, registers.size);
        let (wanted, place) = match read {
            Ok(request) => request,
            Err(status) => {
                registers.status = status;
                return false;
            }
        };
        registers.was_used |= place.is_variable;
        let request = match wanted {
            Wanted::Phase(phase) if phase <= registers.phase => {
                place.write_phase_result(&self.memory);
                registers.status = Status::Success;
                return false;
            }
            Wanted::Phase(phase) => {
                registers.phase = phase;
                Request::Phase(phase)
            }
            Wanted::Request(request) => Request::Guest(request),
        };
        registers.status = Status::Busy;
        registers.current = Some(Current {
            place,
            reply: self.variables.ask(request),
        });
        true
    }

    /// Waits for the reply and gives it to the guest. `is_over` tells whether the VM has to end.
    ///
    /// A reply that has arrived counts, also if the connection fails at the same time: the change is
    /// stored then. Without one, the status stays [`Status::Busy`].
    pub(crate) fn wait(&self, is_over: impl Fn() -> bool) -> Waited {
        let Some(Current { place, reply }) = self.registers().current.take() else {
            // Only one vCPU gets a reason to wait for each request.
            return Waited::Failed;
        };
        let reply = loop {
            match reply.recv_timeout(LOOK_INTERVAL) {
                Ok(reply) => break reply,
                Err(RecvTimeoutError::Timeout) if is_over() => return Waited::Ended,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) if self.variables.fault().is_some() => {
                    return Waited::Failed;
                }
                Err(RecvTimeoutError::Disconnected) if is_over() => return Waited::Ended,
                Err(RecvTimeoutError::Disconnected) => return Waited::Failed,
            }
        };
        match reply {
            Reply::Guest(reply) => place.write_reply(&self.memory, &reply),
            Reply::Phase => place.write_phase_result(&self.memory),
            // The connection refuses these.
            _ => return Waited::Failed,
        }
        // Another vCPU that sees this also sees the reply.
        self.registers().status = Status::Success;
        Waited::Done
    }
}

impl Device for VariableDevice {
    fn read(&self, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        Self::read(self, offset, data);
        None
    }

    fn write(&self, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        Self::write(self, offset, data).then_some(ConfigChange::WaitForVariables)
    }
}
