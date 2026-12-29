//! What to do with a request in the RAM of the guest (3.4 in `07-variable-interface.md`).

use tivisor_common::variables::{GuestRequest, MAX_REQUEST, MIN_REQUEST, Phase};

use crate::memory::{GuestMemory, Segments};

/// The GUID and the length of what follows.
const HEADER: usize = MIN_REQUEST;
/// The function and the result, at the start of a request for the variables.
const VARIABLE_HEADER: usize = 16;
/// Where the result is.
const RESULT: usize = HEADER + 8;
const POLICY_HEADER: usize = 20;

/// The functions of the variables that only tell the phase.
const READY_TO_BOOT: u64 = 5;
const EXIT_BOOT_SERVICES: u64 = 6;

/// A GUID in the order of the memory. The first three parts are little-endian.
const fn guid(a: u32, b: u16, c: u16, d: [u8; 8]) -> [u8; 16] {
    let ([a0, a1, a2, a3], [b0, b1], [c0, c1]) =
        (a.to_le_bytes(), b.to_le_bytes(), c.to_le_bytes());
    let [d0, d1, d2, d3, d4, d5, d6, d7] = d;
    [
        a0, a1, a2, a3, b0, b1, c0, c1, d0, d1, d2, d3, d4, d5, d6, d7,
    ]
}

const VARIABLE: [u8; 16] = guid(
    0xed32_d533,
    0x99e6,
    0x4209,
    [0x9c, 0xc0, 0x2d, 0x72, 0xcd, 0xd9, 0x98, 0xa7],
);
const POLICY: [u8; 16] = guid(
    0xda1b_0d11,
    0xd1a7,
    0x46c4,
    [0x9d, 0xc9, 0xf3, 0x71, 0x48, 0x75, 0xc6, 0xeb],
);
/// The groups of events that tell the phase.
const PHASES: [([u8; 16], Phase); 3] = [
    (
        guid(
            0x02ce_967a,
            0xdd7e,
            0x4ffc,
            [0x9e, 0xe7, 0x81, 0x0c, 0xf0, 0x47, 0x08, 0x80],
        ),
        Phase::EndOfDxe,
    ),
    (
        guid(
            0x7ce8_8fb3,
            0x4bd7,
            0x4679,
            [0x87, 0xa8, 0xa8, 0xd8, 0xde, 0xe5, 0x0d, 0x2b],
        ),
        Phase::ReadyToBoot,
    ),
    (
        guid(
            0x27ab_f055,
            0xb1b8,
            0x4c26,
            [0x80, 0x48, 0x74, 0x8f, 0x37, 0xba, 0xa2, 0xdf],
        ),
        Phase::Runtime,
    ),
];

/// What the register for the status says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub(super) enum Status {
    Success = 0x00,
    Busy = 0x01,
    UnknownError = 0x10,
    Unsupported = 0x11,
    WrongSize = 0x12,
}

impl Status {
    /// The status of a VM that was saved. Nobody waits for a reply then, so it is never
    /// [`Self::Busy`].
    pub(super) fn from_saved(value: u16) -> Option<Self> {
        let possible = [
            Self::Success,
            Self::UnknownError,
            Self::Unsupported,
            Self::WrongSize,
        ];
        possible.into_iter().find(|status| *status as u16 == value)
    }
}

/// What the guest wants.
#[derive(Debug)]
pub(super) enum Wanted {
    /// It is in this phase, or was before. The VMM answers this itself.
    Phase(Phase),
    /// The other process has to answer this.
    Request(GuestRequest),
}

/// Where the reply belongs. This does not change, whatever the guest writes to the registers or the RAM
/// meanwhile.
#[derive(Debug)]
pub(super) struct Place {
    /// Where the request was, as far as it was copied. All of it is RAM.
    segments: Segments,
    /// Whether the driver for the variables has sent it. This shows that the firmware uses this device,
    /// and only these requests have a place for a result that the VMM knows.
    pub(super) is_variable: bool,
}

impl Place {
    /// Writes the reply of the other process, which has the length of the request.
    pub(super) fn write_reply(&self, memory: &GuestMemory, reply: &[u8]) {
        debug_assert_eq!(self.segments.len(), reply.len() as u64);
        // The place was checked, and the RAM does not change while the VM exists.
        let _ = memory.write_at(&self.segments, 0, reply);
    }

    /// Writes that the phase is known now. The groups of events have no place for a result.
    pub(super) fn write_phase_result(&self, memory: &GuestMemory) {
        if self.is_variable {
            const SUCCESS: u64 = 0;
            let _ = memory.write_at(&self.segments, RESULT as u64, &SUCCESS.to_le_bytes());
        }
    }
}

#[cfg(test)]
thread_local! {
    /// What another vCPU does when the next request of this thread has its header copied.
    pub(super) static AFTER_HEADER: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

/// Copies the request from the buffer and checks the copy. The guest can change its RAM at any time, so
/// every byte is read at most once, and nothing is read after this.
///
/// With an error, only the status changes.
pub(super) fn read(
    memory: &GuestMemory,
    address: u64,
    size: u32,
) -> Result<(Wanted, Place), Status> {
    let size = size as usize;
    if !(MIN_REQUEST..=MAX_REQUEST).contains(&size) {
        return Err(Status::WrongSize);
    }
    // Also `None` if the end does not fit into 64 bits.
    let is_ram = memory.segments(address, size as u64);
    is_ram.ok_or(Status::UnknownError)?;
    let mut header = [0; HEADER];
    memory
        .read(address, &mut header)
        .ok_or(Status::UnknownError)?;
    #[cfg(test)]
    if let Some(act) = AFTER_HEADER.take() {
        act();
    }
    let (guid, len) = header.split_at(16);
    let len = u64::from_le_bytes(len.try_into().expect("the header has 24 bytes"));
    let len = usize::try_from(len).map_err(|_| Status::WrongSize)?;
    if len > size - HEADER {
        return Err(Status::WrongSize);
    }
    let phase = PHASES.iter().find(|(known, _)| known == guid);
    let is_variable = guid == VARIABLE;
    let least = match phase {
        Some(_) => 0,
        None if is_variable => VARIABLE_HEADER,
        None if guid == POLICY => POLICY_HEADER,
        None => return Err(Status::Unsupported),
    };
    if len < least {
        return Err(Status::WrongSize);
    }
    let total = HEADER + len;
    let segments = memory.segments(address, total as u64);
    let place = Place {
        segments: segments.ok_or(Status::UnknownError)?,
        is_variable,
    };
    if let Some(&(_, phase)) = phase {
        return Ok((Wanted::Phase(phase), place));
    }
    let mut request = vec![0; total];
    request[..HEADER].copy_from_slice(&header);
    let body = memory.read(address + HEADER as u64, &mut request[HEADER..]);
    body.ok_or(Status::UnknownError)?;
    if is_variable {
        let function = request[HEADER..RESULT].try_into();
        match u64::from_le_bytes(function.expect("the header has a function")) {
            READY_TO_BOOT => return Ok((Wanted::Phase(Phase::ReadyToBoot), place)),
            EXIT_BOOT_SERVICES => return Ok((Wanted::Phase(Phase::Runtime), place)),
            _ => {}
        }
    }
    let request = GuestRequest::new(request).ok_or(Status::WrongSize)?;
    Ok((Wanted::Request(request), place))
}
