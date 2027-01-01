//! The device and its thread with another process, which `variable_peer.rs` plays.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tivisor_common::generation::{Generation, GenerationNumber};
use tivisor_common::variables::restart::RestartClient;
use tivisor_common::variables::{
    Client, Fault, Hello, Image, Phase, Recorded, Reply, Request, Timeouts,
};

use super::device::{VariableDevice, Waited};
use super::{CallError, Notice, Variables, VariablesFault};
use crate::memory::GuestMemory;
use crate::range_map::AddressRange;
use peer::{Packet, Service, Step, Usual, generation, pair};

#[path = "../../../tivisor-common/tests/common/variable_peer.rs"]
#[allow(dead_code, reason = "other tests use the rest")]
pub(crate) mod peer;

mod calls;
mod faults;
mod registers;
mod renewal;
mod requests;

/// Nothing that works needs longer.
const LONG: Duration = Duration::from_secs(20);
/// Where the RAM is: two ranges with nothing between them.
const LOW_END: u64 = 0x4_0000;
const HIGH: u64 = 0x1_0000_0000;
const HIGH_END: u64 = HIGH + 0x4_0000;
const BUFFER: u64 = 0x1000;

const SUCCESS: u16 = 0x00;
const BUSY: u16 = 0x01;
const UNKNOWN_ERROR: u16 = 0x10;
const UNSUPPORTED: u16 = 0x11;
const WRONG_SIZE: u16 = 0x12;

// In the order of the memory, written independently of the product.
const VARIABLE: [u8; 16] = *b"\x33\xd5\x32\xed\xe6\x99\x09\x42\x9c\xc0\x2d\x72\xcd\xd9\x98\xa7";
const POLICY: [u8; 16] = *b"\x11\x0d\x1b\xda\xa7\xd1\xc4\x46\x9d\xc9\xf3\x71\x48\x75\xc6\xeb";
pub(crate) const END_OF_DXE: [u8; 16] =
    *b"\x7a\x96\xce\x02\x7e\xdd\xfc\x4f\x9e\xe7\x81\x0c\xf0\x47\x08\x80";
const READY_TO_BOOT: [u8; 16] =
    *b"\xb3\x8f\xe8\x7c\xd7\x4b\x79\x46\x87\xa8\xa8\xd8\xde\xe5\x0d\x2b";
const EXIT_BOOT_SERVICES: [u8; 16] =
    *b"\x55\xf0\xab\x27\xb8\xb1\x26\x4c\x80\x48\x74\x8f\x37\xba\xa2\xdf";

/// The outer header and what follows.
pub(crate) fn message(guid: [u8; 16], body: &[u8]) -> Vec<u8> {
    [&guid[..], &(body.len() as u64).to_le_bytes(), body].concat()
}

/// A request for the variables whose result the guest has set to something.
pub(crate) fn variable(function: u64, content: &[u8]) -> Vec<u8> {
    let body = [&function.to_le_bytes()[..], &[0xee; 8], content].concat();
    message(VARIABLE, &body)
}

struct Setup {
    memory: Arc<GuestMemory>,
    variables: Variables,
    device: Arc<VariableDevice>,
    notices: Receiver<Notice>,
}

/// Goes to the state before the guest runs, and returns the generation for it.
pub(crate) fn prepare(variables: &Variables) -> Generation {
    let call = |request| variables.call(request, None, || false).unwrap();
    call(Request::Hello(Hello::new(Image::Variables)));
    call(Request::Open(Recorded {
        owner: 1,
        generation: Some(generation(1)),
    }));
    let Reply::Prepared { generation, .. } = call(Request::Prepare { creates: true }) else {
        panic!("another reply");
    };
    assert_eq!(
        generation.number,
        GenerationNumber {
            owner: 1,
            sequence: 2
        }
    );
    generation
}

impl Setup {
    /// The guest runs. After that, `script` decides about each request, with its number.
    fn new(
        timeouts: Timeouts,
        script: impl FnMut(&Request, u64, Reply) -> Vec<Step> + Send + 'static,
    ) -> (Self, Service) {
        Self::with(timeouts, None, script)
    }

    /// The same with the connection to `keep`.
    fn with(
        timeouts: Timeouts,
        restarts: Option<RestartClient>,
        mut script: impl FnMut(&Request, u64, Reply) -> Vec<Step> + Send + 'static,
    ) -> (Self, Service) {
        let (ours, theirs) = pair();
        let mut usual = Usual::default();
        let service = Service::start(theirs, false, move |request, number| {
            let reply = usual.answer(request);
            match request {
                Request::Open(_) | Request::Prepare { .. } | Request::Activate(_) => {
                    vec![Step::Reply(reply)]
                }
                _ => script(request, number, reply),
            }
        });
        let client = Client::new(ours, timeouts).unwrap();
        let variables = Variables::start_with(client, restarts).unwrap();
        let generation = prepare(&variables);
        let activated = variables.call(Request::Activate(generation), None, || false);
        assert!(matches!(activated, Ok(Reply::Activated { .. })));
        let (sender, notices) = channel();
        variables.on_notice(move |notice| {
            let _ = sender.send(notice);
        });
        let ranges = [
            AddressRange::new(0, LOW_END).unwrap(),
            AddressRange::new(HIGH, HIGH_END - HIGH).unwrap(),
        ];
        let memory = Arc::new(GuestMemory::new(&ranges).unwrap());
        let device = VariableDevice::new(Arc::clone(&memory), variables.clone());
        let setup = Self {
            memory,
            variables,
            device: Arc::new(device),
            notices,
        };
        (setup, service)
    }

    /// The other process does everything right.
    fn usual() -> (Self, Service) {
        Self::new(Timeouts::USUAL, |_, _, reply| vec![Step::Reply(reply)])
    }

    fn status(&self) -> u16 {
        status(&self.device)
    }

    /// Sets the registers.
    fn set_buffer(&self, address: u64, size: u32) {
        write_u32(&self.device, 0x04, size);
        write_u32(&self.device, 0x08, address as u32);
        write_u32(&self.device, 0x0c, (address >> 32) as u32);
    }

    /// Writes the request to a buffer of its size, and the command. Returns whether to wait.
    fn begin(&self, request: &[u8]) -> bool {
        self.memory.guest_write(BUFFER, request);
        self.set_buffer(BUFFER, request.len() as u32);
        command(&self.device, 0x02)
    }

    /// The whole request.
    fn send(&self, request: &[u8]) -> Waited {
        match self.begin(request) {
            true => self.device.wait(|| false),
            false => Waited::Done,
        }
    }

    /// The device of the next VM, with the same buffer.
    fn next_device(&self, size: u32) -> VariableDevice {
        let next = VariableDevice::new(Arc::clone(&self.memory), self.variables.clone());
        write_u32(&next, 0x04, size);
        write_u32(&next, 0x08, BUFFER as u32);
        next
    }

    fn ram(&self, address: u64, len: usize) -> Vec<u8> {
        let mut data = vec![0; len];
        self.memory.read(address, &mut data).unwrap();
        data
    }

    fn fault(&self) -> Option<Fault> {
        self.variables.fault().map(|fault| match fault {
            VariablesFault::Connection(fault) => fault,
            fault => panic!("{fault}"),
        })
    }

    /// Drops everything, and returns what the other process has got after the start.
    fn end(self, service: Service) -> Vec<Request> {
        drop(self);
        service.end().1.split_off(3)
    }
}

fn status(device: &VariableDevice) -> u16 {
    let mut data = [0xff; 2];
    device.read(0x02, &mut data);
    u16::from_le_bytes(data)
}

fn write_u32(device: &VariableDevice, offset: u64, value: u32) {
    assert!(!device.write(offset, &value.to_le_bytes()));
}

fn command(device: &VariableDevice, command: u16) -> bool {
    device.write(0x02, &command.to_le_bytes())
}

/// Shorter ones, so that no test needs long.
pub(crate) fn timeouts(checking: u64, saving: u64) -> Timeouts {
    Timeouts {
        checking: Duration::from_millis(checking),
        saving: Duration::from_millis(saving),
        ..Timeouts::USUAL
    }
}
