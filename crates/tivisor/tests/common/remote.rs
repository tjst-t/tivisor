//! A guest that does one thing at a time, as the test tells it.
//!
//! It boots like Linux, through the 64-bit entry point of a bzImage, and all of it runs
//! again after a reset.

#![allow(dead_code, reason = "no test file uses everything")]

use std::collections::BTreeSet;
use std::io::{self, Write};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tivisor::address_map::AddressMap;
use tivisor::bus::{BusEditor, ConfigChange, Device};
use tivisor::control::Event;
use tivisor::host::Host;
use tivisor::linux::Kernel;
use tivisor::machine::{
    BootSource, Config, DeviceError, End, Machine, MachineError, MachineHandle,
};
use tivisor::pci::PciRoot;
use tivisor::topology::Topology;
use tivisor::vm::Vm;

pub const TIMEOUT: Duration = Duration::from_secs(60);
pub const RAM: u64 = 64 << 20;

/// The ports of the test, for 4 bytes each. Reading the first gives the next command, and
/// the others give its operands. Writing the first returns the result, and writing the
/// second tells that the guest has started.
const PORTS: u16 = 0xf0;

// The guest has no state besides these registers and the RAM.
machine_code!(
    guest,
    "mov esp, 0x7000",
    "xor eax, eax",
    "mov dx, 0xf4",
    "out dx, eax",
    "1: mov dx, 0xf0",
    "in eax, dx",
    "mov ebx, eax",
    "mov dx, 0xf4",
    "in eax, dx",
    "mov esi, eax",
    "mov dx, 0xf8",
    "in eax, dx",
    "mov edi, eax",
    "mov edx, esi",
    "xor eax, eax",
    "cmp ebx, 1",
    "je 21f",
    "cmp ebx, 2",
    "je 22f",
    "cmp ebx, 3",
    "je 23f",
    "cmp ebx, 4",
    "je 24f",
    "cmp ebx, 5",
    "je 25f",
    "cmp ebx, 6",
    "je 26f",
    "cmp ebx, 7",
    "je 27f",
    "cmp ebx, 8",
    "je 28f",
    "cmp ebx, 9",
    "je 29f",
    "cmp ebx, 10",
    "je 30f",
    "cmp ebx, 11",
    "je 31f",
    // No command yet.
    "pause",
    "jmp 1b",
    "21: mov eax, edi",
    "out dx, al",
    "jmp 3f",
    "22: mov eax, edi",
    "out dx, eax",
    "jmp 3f",
    "23: in al, dx",
    "jmp 3f",
    "24: in eax, dx",
    "jmp 3f",
    "25: mov [rsi], edi",
    "jmp 3f",
    "26: mov eax, [rsi]",
    "jmp 3f",
    "27: mov ecx, esi",
    "rdmsr",
    "jmp 3f",
    "28: mov ecx, esi",
    "mov eax, edi",
    "xor edx, edx",
    "wrmsr",
    "jmp 3f",
    // There is no table for exceptions.
    "29: ud2",
    "30: mov ecx, esi",
    "rdmsr",
    "mov eax, edx",
    "jmp 3f",
    "31: mov ecx, esi",
    "mov edx, edi",
    "wrmsr",
    "jmp 3f",
    "3: mov dx, 0xf0",
    "out dx, eax",
    "jmp 1b",
);

#[derive(Debug, Clone, Copy)]
enum Command {
    Out8 = 1,
    Out32,
    In8,
    In32,
    Write,
    Read,
    ReadMsr,
    WriteMsr,
    TripleFault,
    ReadMsrHigh,
    WriteMsrHigh,
}

type Request = (Command, u32, u32);

#[derive(Debug, PartialEq, Eq)]
pub enum Answer {
    Started(Instant),
    Result(u32),
}

/// The part that is not in the VM.
pub struct Link {
    /// The longest wait for a start until now.
    longest_start: Mutex<Duration>,
    request: Mutex<Option<Request>>,
    answers: Mutex<mpsc::Sender<Answer>>,
}

/// The part that belongs to one VM.
struct Ports {
    link: Arc<Link>,
    operands: Mutex<[u32; 2]>,
}

impl Device for Ports {
    fn read(&self, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        let mut operands = self.operands.lock().unwrap();
        let value = match offset {
            0 => match self.link.request.lock().unwrap().take() {
                Some((command, a, b)) => {
                    *operands = [a, b];
                    command as u32
                }
                None => 0,
            },
            4 => operands[0],
            _ => operands[1],
        };
        data.copy_from_slice(&value.to_le_bytes());
        None
    }

    fn write(&self, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        let answer = match offset {
            0 => Answer::Result(u32::from_le_bytes(data.try_into().unwrap())),
            _ => Answer::Started(Instant::now()),
        };
        // The test may have ended.
        let _ = self.link.answers.lock().unwrap().send(answer);
        None
    }
}

/// A bzImage that contains nothing but the guest.
pub fn image() -> Vec<u8> {
    super::boot::bzimage(guest())
}

/// What the guest has written to its serial port.
#[derive(Clone, Default)]
pub struct Output(pub Arc<Mutex<Vec<u8>>>, Arc<Mutex<BTreeSet<libc::pid_t>>>);

impl Output {
    /// The threads that have written. These are vCPUs, also of VMs that have ended.
    pub fn writers(&self) -> BTreeSet<libc::pid_t> {
        self.1.lock().unwrap().clone()
    }

    /// Forgets the text and the writers. Otherwise, a test with many resets would use more and
    /// more memory, because each VM has new threads.
    pub fn clear(&self) {
        self.0.lock().unwrap().clear();
        self.1.lock().unwrap().clear();
    }
}

impl Write for Output {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        // SAFETY: this call has no preconditions.
        self.1.lock().unwrap().insert(unsafe { libc::gettid() });
        self.0.lock().unwrap().extend(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Adds devices for a test, or checks the new VM.
pub type Extra =
    Box<dyn FnMut(&Vm, &mut PciRoot, &mut BusEditor) -> Result<(), DeviceError> + Send>;

pub fn nothing() -> Extra {
    Box::new(|_, _, _| Ok(()))
}

/// Everything around the machine that runs the guest.
pub struct Remote {
    link: Arc<Link>,
    answers: mpsc::Receiver<Answer>,
    pub events: mpsc::Receiver<(Event, Instant)>,
    pub output: Output,
    pub handle: MachineHandle,
    machine: JoinHandle<(Machine, Result<End, MachineError>)>,
}

impl Remote {
    /// The machine and the other parts, which [`Self::start`] needs.
    pub fn create(vcpus: u32, clock_offset: i32, extra: Extra) -> (Machine, Parts) {
        Self::create_with(vcpus, extra, |config| config.clock_offset = clock_offset)
    }

    /// As `create`, after a change of the configuration.
    pub fn create_with(
        vcpus: u32,
        extra: Extra,
        change: impl FnOnce(&mut Config),
    ) -> (Machine, Parts) {
        let host = Host::open().expect("these tests need a host that passes `tivisor check`");
        Self::create_on(host, vcpus, extra, change)
    }

    /// As `create_with`, on a host that is open already.
    pub fn create_on(
        host: Host,
        vcpus: u32,
        extra: Extra,
        change: impl FnOnce(&mut Config),
    ) -> (Machine, Parts) {
        let (mut config, parts) = Self::config(vcpus, extra);
        change(&mut config);
        let machine = Machine::new(host, config).unwrap_or_else(|e| panic!("{e}"));
        (machine, parts)
    }

    /// Everything that a machine needs. A restored one can have it too.
    pub fn config(vcpus: u32, mut extra: Extra) -> (Config, Parts) {
        let (sender, answers) = mpsc::channel();
        let link = Arc::new(Link {
            longest_start: Mutex::default(),
            request: Mutex::new(None),
            answers: Mutex::new(sender),
        });
        let (sender, events) = mpsc::channel();
        let output = Output::default();
        let for_devices = Arc::clone(&link);
        let boot = BootSource::Kernel(Kernel::new(image()));
        let mut config = Config::new(Topology::one_package(vcpus), RAM, boot, Duration::ZERO);
        config.serial = Box::new(output.clone());
        config.add_devices = Box::new(move |vm, root, editor| {
            let ports = Ports {
                link: Arc::clone(&for_devices),
                operands: Mutex::default(),
            };
            editor.add_ports(PORTS, 12, Arc::new(ports))?;
            extra(vm, root, editor)
        });
        config.on_event = Box::new(move |_, event| {
            let _ = sender.send((event, Instant::now()));
        });
        (config, (link, answers, events, output))
    }

    /// Runs the machine on a thread of its own.
    pub fn start((mut machine, parts): (Machine, Parts)) -> Self {
        let (link, answers, events, output) = parts;
        Self {
            link,
            answers,
            events,
            output,
            handle: machine.handle(),
            machine: std::thread::spawn(move || {
                let result = machine.run();
                (machine, result)
            }),
        }
    }

    pub fn new(vcpus: u32) -> Self {
        let mut remote = Self::start(Self::create(vcpus, 0, nothing()));
        remote.wait_for_start();
        remote
    }

    /// Waits until the guest runs its first instructions. Returns when that was.
    pub fn wait_for_start(&mut self) -> Instant {
        let start = Instant::now();
        match self.answers.recv_timeout(TIMEOUT) {
            Ok(Answer::Started(time)) => {
                let mut longest = self.link.longest_start.lock().unwrap();
                *longest = start.elapsed().max(*longest);
                time
            }
            other => panic!("the guest did not start: {other:?}"),
        }
    }

    /// Fails if the guest starts although it must not. This takes longer than the starts of
    /// this machine until now, so that it also finds errors on a busy host. It is still much
    /// shorter than the 30 seconds after which a reset fails, also if a test does it twice.
    #[track_caller]
    pub fn assert_no_start(&mut self) {
        let longest = *self.link.longest_start.lock().unwrap();
        let time = (longest * 3).clamp(Duration::from_millis(200), Duration::from_secs(4));
        let answer = self.answers.recv_timeout(time);
        assert_eq!(answer, Err(mpsc::RecvTimeoutError::Timeout));
    }

    fn send(&self, request: Request) {
        *self.link.request.lock().unwrap() = Some(request);
    }

    fn call(&mut self, command: Command, a: u32, b: u32) -> u32 {
        self.send((command, a, b));
        match self.answers.recv_timeout(TIMEOUT) {
            Ok(Answer::Result(value)) => value,
            other => panic!("no result of {command:?}: {other:?}"),
        }
    }

    pub fn out8(&mut self, port: u16, value: u8) {
        self.call(Command::Out8, port.into(), value.into());
    }
    pub fn out32(&mut self, port: u16, value: u32) {
        self.call(Command::Out32, port.into(), value);
    }
    pub fn in8(&mut self, port: u16) -> u8 {
        self.call(Command::In8, port.into(), 0) as u8
    }
    pub fn in32(&mut self, port: u16) -> u32 {
        self.call(Command::In32, port.into(), 0)
    }
    pub fn write(&mut self, address: u32, value: u32) {
        self.call(Command::Write, address, value);
    }
    pub fn read(&mut self, address: u32) -> u32 {
        self.call(Command::Read, address, 0)
    }
    pub fn read_msr(&mut self, msr: u32) -> u32 {
        self.call(Command::ReadMsr, msr, 0)
    }
    pub fn write_msr(&mut self, msr: u32, value: u32) {
        self.call(Command::WriteMsr, msr, value);
    }

    /// The upper half.
    pub fn read_msr_high(&mut self, msr: u32) -> u32 {
        self.call(Command::ReadMsrHigh, msr, 0)
    }
    /// The lower half becomes 0.
    pub fn write_msr_high(&mut self, msr: u32, value: u32) {
        self.call(Command::WriteMsrHigh, msr, value);
    }

    /// A write that the guest does not survive.
    pub fn last_out8(&self, port: u16, value: u8) {
        self.send((Command::Out8, port.into(), value.into()));
    }
    pub fn last_out32(&self, port: u16, value: u32) {
        self.send((Command::Out32, port.into(), value));
    }
    pub fn last_in8(&self, port: u16) {
        self.send((Command::In8, port.into(), 0));
    }
    pub fn last_write(&self, address: u32, value: u32) {
        self.send((Command::Write, address, value));
    }
    pub fn triple_fault(&self) {
        self.send((Command::TripleFault, 0, 0));
    }

    /// The next event, except for those that come with each start. Whether 2 MiB pages are
    /// missing depends on the host, so that event is only in `events` too.
    pub fn event(&mut self) -> (Event, Instant) {
        loop {
            match self.events.recv_timeout(TIMEOUT).expect("an event") {
                (
                    Event::Started { .. } | Event::NewGenerationId(_) | Event::HugePagesMissing(_),
                    _,
                ) => {}
                other => return other,
            }
        }
    }

    /// Waits until the machine has ended.
    pub fn join(self) -> (Machine, Result<End, MachineError>, Parts) {
        let start = Instant::now();
        while !self.machine.is_finished() {
            assert!(start.elapsed() < TIMEOUT, "the machine does not end");
            std::thread::sleep(Duration::from_millis(1));
        }
        let result = self.machine.join();
        let (machine, result) = result.unwrap_or_else(|e| std::panic::resume_unwind(e));
        let parts = (self.link, self.answers, self.events, self.output);
        (machine, result, parts)
    }
}

/// What a machine needs besides itself.
pub type Parts = (
    Arc<Link>,
    mpsc::Receiver<Answer>,
    mpsc::Receiver<(Event, Instant)>,
    Output,
);

/// All RAM of the layout, in the order of the addresses.
pub fn ram(map: &AddressMap) -> Vec<(u64, u64)> {
    use tivisor::address_map::RegionKind::{LegacyRam, Ram};
    map.regions()
        .filter(|r| matches!(r.kind, Ram | LegacyRam))
        .map(|r| (r.range.start(), r.range.len()))
        .collect()
}
