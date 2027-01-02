//! A VM whose UEFI variables are kept by another process, which `variable_peer.rs` plays (4 and 5 in
//! `06-variable-service.md`).

use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::Weak;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::SeqCst};
use std::sync::mpsc::{Receiver, Sender, channel};

use tivisor_common::sha256::sha256;
use tivisor_common::variables::{Client, Hello, Image, Recorded, Timeouts};

use super::disk_pause::FakeDisk;
use super::hook::{self, Point};
use super::pause::{assert_requested, wait_until};
use super::restore::memory_file;
use super::*;
use crate::blockers::{Blocker, Code, IO_LIMIT, Remedy};
use crate::bus::{ConfigChange, Device};
use crate::clock::GuestTime;
use crate::config_space::{ConfigSpace, Decoding, Identity};
use crate::device_state::random_numbers;
use crate::pci::{
    DeviceNotRestored, DeviceNotSaved, DeviceState, IoCompletion, PciFunction, Saveable,
    SlowOperations, StopCompletion,
};
use crate::save::{SaveError, SaveFiles};
use crate::saved::{DeviceKind, SavedState};
use crate::uefi::{Running, image_with};
use crate::uefi_variables::tests::peer::{Service, Step, Usual, generation, pair};
use crate::uefi_variables::tests::{prepare, timeouts, variable};
use crate::vmgenid::OnRestore;
use std::fs::File;

mod activation;
mod renewal;
mod restore;

const TIMEOUT: Duration = Duration::from_secs(120);
/// Nothing that must not wait needs this long.
const SOON: Duration = Duration::from_secs(4);

/// Where the vCPU reads what to do next, and tells what it has done.
const PORT: u16 = 0x320;
const IDLE: u8 = 0;
const SEND: u8 = 1;
/// Selects all files of the firmware configuration, and with them the one for the ACPI tables.
const SELECT_FILES: u8 = 2;
/// Starts a timer that needs [`TIMER_COUNT`], and tells when it has ended. Only for the first vCPU.
const START_TIMER: u8 = 3;
const AWAIT_TIMER: u8 = 4;
const BEGUN: u8 = 1;
const DONE: u8 = 2;
const WAS_BUSY: u8 = 3;
const WRONG: u8 = 4;
const SELECTED: u8 = 5;
const ELSEWHERE: u8 = 6;
const TIMER_STARTED: u8 = 7;
const TIMER_ENDED: u8 = 8;

/// The request that each vCPU copies to a buffer of its own.
const TEMPLATE: u64 = 0x5000;
const TIMER_COUNT: u64 = 0x5100;
/// The code for the other vCPUs, and where it finds the descriptors.
const OTHERS: u64 = 0x8000;
const DESCRIPTORS: u64 = 0x1_6000;

// It starts in real mode. The first vCPU starts the others, which execute the same code.
machine_code!(
    uses_variables,
    ".code16",
    "cli",
    "mov bx, 0xe000",
    ".byte 0x2e, 0x66, 0x0f, 0x01, 0x17", // lgdt cs:[bx], with 32 bits
    "mov si, cs",
    "mov eax, cr0",
    "or al, 1",
    "mov cr0, eax",
    "mov ax, 8",
    "mov ds, ax",
    "mov es, ax",
    "cmp si, 0xf000",
    "jne 1f",
    "mov ecx, 0x1b",
    "rdmsr",
    "or eax, 0x400", // x2APIC mode
    "wrmsr",
    "xor edx, edx",
    "mov ecx, 0x80f",
    "mov eax, 0x1ff",
    "wrmsr",
    "mov ecx, 0x830", // INIT and SIPI to all others
    "mov eax, 0xc4500",
    "wrmsr",
    "mov eax, 0xc4608",
    "wrmsr",
    // The buffer of this vCPU.
    "1: mov eax, 1",
    "cpuid",
    "shr ebx, 24",
    "shl ebx, 6",
    "lea edi, [ebx + 0x60000]",
    "2: mov dx, 0x320",
    "in al, dx",
    "cmp al, 1",
    "je 3f",
    "cmp al, 2",
    "je 7f",
    "cmp al, 3",
    "je 9f",
    "cmp al, 4",
    "je 20f",
    "pause",
    "jmp 2b",
    // A request.
    "3: xor ecx, ecx",
    "4: mov eax, [ecx + 0x5000]",
    "mov [edi + ecx], eax",
    "add ecx, 4",
    "cmp ecx, 40",
    "jne 4b",
    "mov al, 1",
    "out dx, al",
    "mov ebx, 0xfef10000",
    "mov dword ptr [ebx + 4], 40",
    "mov [ebx + 8], edi",
    "mov dword ptr [ebx + 12], 0",
    "mov word ptr [ebx + 2], 2",
    "mov cx, [ebx + 2]",
    "mov al, 3",
    "cmp cx, 1",
    "je 5f",
    "mov al, 4",
    "test cx, cx",
    "jne 5f",
    // The result is the one of the reply. With several vCPUs, another one can have changed the address
    // before the command, and has the reply then.
    "mov al, 6",
    "cmp dword ptr [edi + 32], 0xeeeeeeee",
    "je 5f",
    "mov al, 2",
    "5: out dx, al",
    "jmp 2b",
    // The files of the firmware configuration.
    "7: mov dx, 0x510",
    "mov ax, 0x20",
    "8: out dx, ax",
    "inc ax",
    "cmp ax, 0x40",
    "jne 8b",
    "mov dx, 0x320",
    "mov al, 5",
    "out dx, al",
    "jmp 2b",
    // The timer of the APIC sends an interrupt once, in units of 128 ns.
    "9: xor edx, edx",
    "mov ecx, 0x83e",
    "mov eax, 10",
    "wrmsr",
    "mov ecx, 0x832",
    "mov eax, 0x40",
    "wrmsr",
    "mov ecx, 0x838",
    "mov eax, [0x5100]",
    "wrmsr",
    "mov dx, 0x320",
    "mov al, 7",
    "out dx, al",
    "jmp 2b",
    // Whether that interrupt waits. The vCPU never accepts it.
    "20: mov ecx, 0x822",
    "rdmsr",
    "test al, 1",
    "je 2b",
    "mov dx, 0x320",
    "mov al, 8",
    "out dx, al",
    "jmp 2b",
);

/// What the vCPUs do next, and what they have done. All VMs of a machine share it.
#[derive(Default)]
struct Orders {
    order: AtomicU8,
    /// The next read turns the power off or resets the VM.
    power_off: AtomicBool,
    reset: AtomicBool,
    /// How often a vCPU was told to send a request.
    sent: AtomicU64,
    begun: AtomicU64,
    /// How many requests of the guest the other process has got.
    arrived: AtomicU64,
    done: AtomicU64,
    /// The reply was for the buffer of another vCPU.
    elsewhere: AtomicU64,
    was_busy: AtomicU64,
    wrong: AtomicU64,
    selected: AtomicU64,
    timer_started: AtomicU64,
    timer_ended: AtomicU64,
    /// The other process has said that the guest may run.
    is_active: AtomicBool,
    /// How often the guest did something, how often a device of a restored VM continued, and how often
    /// one of both was before `is_active`.
    reads: AtomicU64,
    resumes: AtomicU64,
    too_early: AtomicU64,
    /// No other VM can be built.
    cannot_be_built: AtomicBool,
    /// The next read keeps its vCPU until somebody ends this, and whether one is there.
    block: Mutex<Option<Receiver<()>>>,
    is_blocked: AtomicBool,
}

impl Orders {
    /// Something of the VM runs.
    fn count(&self, counter: &AtomicU64) {
        counter.fetch_add(1, SeqCst);
        if !self.is_active.load(SeqCst) {
            self.too_early.fetch_add(1, SeqCst);
        }
    }
}

impl Device for Orders {
    fn read(&self, _: u64, data: &mut [u8]) -> Option<ConfigChange> {
        self.count(&self.reads);
        let order = self.order.load(SeqCst);
        self.sent.fetch_add(u64::from(order == SEND), SeqCst);
        data.fill(order);
        let block = self.block.lock().unwrap().take();
        if let Some(block) = block {
            self.is_blocked.store(true, SeqCst);
            let _ = block.recv();
        }
        if self.power_off.swap(false, SeqCst) {
            return Some(ConfigChange::PowerOff);
        }
        self.reset
            .swap(false, SeqCst)
            .then_some(ConfigChange::Reset)
    }

    fn write(&self, _: u64, data: &[u8]) -> Option<ConfigChange> {
        let counter = match data[0] {
            BEGUN => &self.begun,
            DONE => &self.done,
            ELSEWHERE => &self.elsewhere,
            WAS_BUSY => &self.was_busy,
            WRONG => &self.wrong,
            SELECTED => &self.selected,
            TIMER_STARTED => &self.timer_started,
            TIMER_ENDED => &self.timer_ended,
            other => panic!("{other}"),
        };
        counter.fetch_add(1, SeqCst);
        None
    }
}

/// A device that only counts how often it continues.
struct Witness {
    space: Mutex<ConfigSpace>,
    orders: Arc<Orders>,
}

impl Witness {
    fn new(orders: &Arc<Orders>) -> Self {
        Self {
            space: Mutex::new(ConfigSpace::new(&Identity::default())),
            orders: Arc::clone(orders),
        }
    }
}

impl PciFunction for Witness {
    fn config_read(&self, offset: usize, data: &mut [u8]) {
        self.space.config_read(offset, data);
    }
    fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
        self.space.config_write(offset, data)
    }
    fn decoding(&self) -> Decoding {
        PciFunction::decoding(&self.space)
    }
    fn bus_master_disabled(&self, _: &mut SlowOperations, io: IoCompletion) {
        io.complete();
    }
    fn stop(&self, stopped: StopCompletion) {
        stopped.complete();
    }
    fn resume(&self, _: &mut SlowOperations) {
        self.orders.count(&self.orders.resumes);
    }
    fn oldest_io(&self) -> Option<Instant> {
        None
    }
    fn saveable(&self) -> Option<&dyn Saveable> {
        Some(self)
    }
}

impl Saveable for Witness {
    fn config_space(&self) -> &Mutex<ConfigSpace> {
        &self.space
    }
    // It has the state of no other device.
    fn kind(&self) -> Option<DeviceKind> {
        Some(DeviceKind::VirtioRng)
    }
    fn state(&self) -> Result<DeviceState, DeviceNotSaved> {
        Ok(DeviceState::Empty)
    }
    fn set_state(&self, _: &DeviceState) -> Result<(), DeviceNotRestored> {
        Ok(())
    }
}

/// How the other process answers the requests after the start.
type Script = Box<dyn FnMut(&Request, u64, Reply) -> Vec<Step> + Send>;

/// How it answers [`Request::Activate`], from the usual answer. It can wait first.
type Activate = Box<dyn FnOnce(Reply) -> Reply + Send>;

/// The result of the reply is different from the one that the guest has set.
fn answer(reply: Reply) -> Vec<Step> {
    let reply = match reply {
        Reply::Guest(mut bytes) => {
            bytes[32..40].fill(0);
            Reply::Guest(bytes)
        }
        other => other,
    };
    vec![Step::Reply(reply)]
}

fn usual() -> Script {
    Box::new(|_, _, reply| answer(reply))
}

/// Answers one request of the guest for each value that arrives, and the others at once.
fn stepwise() -> (Script, Sender<()>) {
    let (release, wait) = channel::<()>();
    let script = move |request: &Request, _, reply| {
        if let Request::Guest(_) = request {
            // The test has ended if there is an error.
            let _ = wait.recv();
        }
        answer(reply)
    };
    (Box::new(script), release)
}

/// What `scripts/build-firmware.sh` writes for an image that needs the device.
fn info_about(image: &[u8]) -> Vec<u8> {
    let hash: String = sha256(image).iter().map(|b| format!("{b:02x}")).collect();
    let source = "e1".repeat(20);
    let kind = "tivisor-firmware-info 1\nkind variables";
    format!("{kind}\nedk2 {source}\noptions -D A\nsha256 {hash}\n").into()
}

/// The saved data of a VM.
struct Snapshot {
    state: SavedState,
    ram: File,
    moment: crate::save::SavedMoment,
}

impl Snapshot {
    fn new(handle: &MachineHandle) -> Self {
        let [state, ram] = [(); 2].map(|()| memory_file());
        let files = SaveFiles {
            state: &state,
            ram: &ram,
        };
        let result = handle.save(&files, TIMEOUT, &|| false);
        let saved = result.unwrap_or_else(|e| panic!("{e:?}: {:?}", handle.status()));
        let state = SavedState::read_from_file(&state).unwrap();
        Self {
            state,
            ram,
            moment: saved.moment,
        }
    }

    /// Gives the variables to the process of the restored VM. Returns the generation for it.
    fn load_into(&self, variables: &Variables) -> Generation {
        let call = |request| variables.call(request, None, || false).unwrap();
        let saved = self.state.contents.variables.as_ref().unwrap();
        call(Request::Hello(Hello::new(Image::Variables)));
        call(Request::Open(Recorded {
            owner: 1,
            generation: Some(generation(1)),
        }));
        call(Request::Load(saved.to_load()));
        let Reply::Prepared { generation, .. } = call(Request::Prepare { creates: true }) else {
            panic!("another reply");
        };
        generation
    }
}

struct Guest {
    vcpus: u32,
    handle: MachineHandle,
    orders: Arc<Orders>,
    events: Receiver<Event>,
    result: Receiver<Result<End, MachineError>>,
    variables: Variables,
    /// The end of the connection that belongs to the other process.
    socket: OwnedFd,
    service: Service,
    is_restored: bool,
    /// See [`Options::has_keep`].
    keep: renewal::Keep,
}

struct Options {
    vcpus: u32,
    failure_timeout: Duration,
    timeouts: Timeouts,
    script: Script,
    activate: Activate,
    /// The guest does not run before a resume.
    is_paused: bool,
    /// The receiver of the events panics when the VM is paused.
    panics_at_pause: bool,
    /// The machine learns which generation to use.
    is_prepared: bool,
    /// Keeps the control thread at the event for the fault, or for a signal that was not sent, until
    /// the other end is gone.
    gate: Option<Receiver<()>>,
    /// How long the vCPUs have to end, if not as long as usual.
    end_timeout: Option<Duration>,
    /// Continues with this VM instead of a new one.
    saved: Option<Snapshot>,
    /// Another process for the variables can be started.
    has_keep: bool,
    /// Instead of an empty port in slot 6.
    hotplug: Option<HotplugConfig>,
    /// Gets a disk of each VM.
    disk: Option<Arc<Mutex<Weak<FakeDisk>>>>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            vcpus: 1,
            failure_timeout: Duration::ZERO,
            timeouts: Timeouts::USUAL,
            script: usual(),
            activate: Box::new(|reply| reply),
            is_paused: false,
            panics_at_pause: false,
            is_prepared: true,
            gate: None,
            end_timeout: None,
            saved: None,
            has_keep: false,
            hotplug: None,
            disk: None,
        }
    }
}

impl Options {
    fn with_script(script: Script) -> Self {
        Self {
            script,
            ..Self::default()
        }
    }

    /// Starts the machine.
    fn start(self) -> Guest {
        self.start_with(|mut machine, result| {
            thread::spawn(move || result.send(machine.run()));
        })
    }

    fn start_with(self, run: impl FnOnce(Machine, Sender<Result<End, MachineError>>)) -> Guest {
        let (ours, theirs) = pair();
        let socket = theirs.try_clone().unwrap();
        let (mut usual, mut script) = (Usual::default(), self.script);
        let orders = Arc::new(Orders::default());
        let (for_service, mut activate) = (Arc::clone(&orders), Some(self.activate));
        let is_restored = self.saved.is_some();
        let service = Service::start(theirs, is_restored, move |request, number| {
            let reply = usual.answer(request);
            match request {
                Request::Open(_) | Request::Load(_) | Request::Prepare { .. } => {
                    vec![Step::Reply(reply)]
                }
                Request::Activate(_) => {
                    let activate = activate.take().expect("there is only one");
                    let reply = activate(reply);
                    let is_active = matches!(reply, Reply::Activated { .. });
                    for_service.is_active.store(is_active, SeqCst);
                    vec![Step::Reply(reply)]
                }
                _ => {
                    if let Request::Guest(_) = request {
                        for_service.arrived.fetch_add(1, SeqCst);
                    }
                    script(request, number, reply)
                }
            }
        });
        let (keep, restarts) = renewal::Keep::new(self.has_keep);
        let client = Client::new(ours, self.timeouts).unwrap();
        let variables = Variables::start_with(client, restarts).unwrap();
        let generation = match &self.saved {
            None => prepare(&variables),
            Some(saved) => saved.load_into(&variables),
        };
        let boot = if is_restored {
            BootSource::SavedFirmware {
                variables: Some(variables.clone()),
            }
        } else {
            let image = image_with(uses_variables());
            BootSource::Firmware(Firmware {
                variables: Some(variables.clone()),
                info: info_about(&image).into(),
                ..Firmware::new(image)
            })
        };
        let topology = Topology::one_package(self.vcpus);
        let mut config = Config::new(topology, 256 << 20, boot, self.failure_timeout);
        let (sender, events) = channel();
        let gate = self.gate;
        config.on_event = Box::new(move |_, event| {
            assert!(event != Event::Paused || !self.panics_at_pause, "expected");
            let is_fault = matches!(
                event,
                Event::VariablesFailed { .. } | Event::SignalNotSent { .. }
            );
            let _ = sender.send(event);
            if let Some(gate) = gate.as_ref().filter(|_| is_fault) {
                let _ = gate.recv();
            }
        });
        let for_guest = Arc::clone(&orders);
        let mut has_ram = is_restored;
        let has_port = self.has_keep && self.hotplug.is_none();
        config.hotplug = self.hotplug.unwrap_or_default();
        config.add_devices = Box::new(move |vm, root, editor| {
            if for_guest.cannot_be_built.load(SeqCst) {
                vm.write_ram(u64::MAX, &[0])?;
            }
            // That of a restored VM is there already.
            if !std::mem::take(&mut has_ram) {
                vm.write_ram(TEMPLATE, &variable(3, &[]))?;
                vm.write_ram(OTHERS, uses_variables())?;
                vm.write_ram(DESCRIPTORS, &[0x0f, 0, 0x10, 0x60, 0x01, 0])?;
                vm.write_ram(DESCRIPTORS + 0x18, &0x00cf_9300_0000_ffffu64.to_le_bytes())?;
            }
            root.add(5, Arc::new(Witness::new(&for_guest)))?;
            editor.add_ports(PORT, 1, Arc::clone(&for_guest) as _)?;
            if let Some(newest) = &self.disk {
                let disk = FakeDisk::new(&Arc::default());
                *newest.lock().unwrap() = Arc::downgrade(&disk);
                root.add(7, disk)?;
            }
            if has_port {
                root.add_hotplug_port(6, vec![])?;
            }
            if let Some(timeout) = self.end_timeout {
                editor.ending.set_timeout_for_test(timeout);
            }
            Ok(())
        });
        let host = Host::open().unwrap();
        let mut machine = match &self.saved {
            None => Machine::new(host, config).unwrap(),
            Some(saved) => {
                let saved = SavedVm {
                    state: saved.state.clone(),
                    ram: &saved.ram,
                    generation_id: OnRestore::New,
                    waits: self.is_paused,
                    time: GuestTime::Saved,
                };
                Machine::restore(host, config, saved, &|| false).unwrap()
            }
        };
        if self.is_prepared {
            machine.use_variables(generation);
        }
        if self.has_keep {
            machine.renew_variables_with(Box::new(renewal::reopen));
        }
        if self.is_paused && !is_restored {
            machine.pause_at_start();
        }
        let handle = machine.handle();
        let (sender, result) = channel();
        run(machine, sender);
        Guest {
            vcpus: self.vcpus,
            handle,
            orders,
            events,
            result,
            variables,
            socket,
            service,
            is_restored,
            keep,
        }
    }
}

impl Guest {
    fn order(&self, order: u8) {
        self.orders.order.store(order, SeqCst);
    }

    /// How often a vCPU has got a reply.
    fn done(&self) -> u64 {
        let elsewhere = self.orders.elsewhere.load(SeqCst);
        if self.vcpus == 1 {
            assert_eq!(elsewhere, 0);
        }
        self.orders.done.load(SeqCst) + elsewhere
    }

    /// The guest gets another reply.
    fn assert_works(&self) {
        let before = self.done();
        self.order(SEND);
        wait_until("the guest has a reply", || self.done() > before);
    }

    /// The guest begins a request, and does nothing after that.
    fn begin(&self) {
        let before = self.orders.arrived.load(SeqCst);
        self.order(SEND);
        // `begun` is not enough. The guest changes it just before the request.
        wait_until("a request arrives", || {
            self.orders.arrived.load(SeqCst) > before
        });
        self.order(IDLE);
    }

    /// Keeps the vCPU in a device until the result is dropped.
    fn block(&self) -> Sender<()> {
        let (open, block) = channel();
        *self.orders.block.lock().unwrap() = Some(block);
        wait_until("a vCPU is blocked", || self.orders.is_blocked.load(SeqCst));
        open
    }

    /// The other process, or the connection to it, ends.
    fn cut(&self) {
        // SAFETY: this call only needs a descriptor.
        let result = unsafe { libc::shutdown(self.socket.as_raw_fd(), libc::SHUT_RDWR) };
        assert_eq!(result, 0, "{}", io::Error::last_os_error());
    }

    /// Cuts the connection, and waits until the machine knows it.
    fn cut_and_wait(&self) {
        self.cut();
        wait_until("the machine knows the fault", || {
            self.handle.0.lock().variables_fault.is_some()
        });
    }

    fn result(&self) -> Result<End, MachineError> {
        self.result.recv_timeout(TIMEOUT).expect("the machine ends")
    }

    /// The machine ends because of a fault, and only then. There is no other VM, whatever somebody asks
    /// for.
    #[track_caller]
    fn assert_failed(self) {
        let result = self.result();
        self.assert_failed_with(result);
    }

    /// The same, but the result is there already.
    #[track_caller]
    fn assert_failed_with(self, result: Result<End, MachineError>) {
        assert!(
            matches!(result, Err(MachineError::VariablesFailed(_))),
            "{result:?}"
        );
        let error = result.unwrap_err().to_string();
        assert_eq!(self.handle.result(), Some(Err(error)));
        let events = self.assert_no_other_vm();
        // Nobody is told that the VM waits for the operator.
        let failed = events.iter().find(|e| matches!(e, Event::Failed { .. }));
        assert!(failed.is_none(), "{failed:?}");
        assert!(!self.handle.has_powered_off());
        self.end();
    }

    /// The machine has ended after a fault. Returns the events that are left.
    #[track_caller]
    fn assert_no_other_vm(&self) -> Vec<Event> {
        let ended = OperationError::NotAllowed(VmState::Ended);
        assert_eq!(self.handle.reset(), Err(ended));
        let status = self.handle.status();
        assert!(
            matches!(status.variables, Some(Health::Failed(_))),
            "{status:?}"
        );
        let events: Vec<_> = self.events.try_iter().collect();
        let count = |is_it: fn(&Event) -> bool| events.iter().filter(|e| is_it(e)).count();
        let faults = count(|event| matches!(event, Event::VariablesFailed { .. }));
        assert_eq!(faults, 1, "{events:?}");
        assert_eq!(self.orders.wrong.load(SeqCst), 0);
        events
    }

    /// Everything of the machine is gone, so the connection ends. Returns what the other process has
    /// got after the start.
    fn end(self) -> Vec<Request> {
        let Self {
            variables,
            result,
            service,
            orders,
            is_restored,
            ..
        } = self;
        assert_eq!(orders.too_early.load(SeqCst), 0);
        drop(result);
        drop(variables);
        let start = Instant::now();
        let mut requests = service.end().1;
        assert!(matches!(requests.remove(0), Request::Open(_)));
        if is_restored {
            assert!(matches!(requests.remove(0), Request::Load(_)));
        }
        assert!(matches!(requests.remove(0), Request::Prepare { .. }));
        let is_activation = |request: &&Request| matches!(request, Request::Activate(_));
        assert!(requests.iter().filter(is_activation).count() <= 1);
        requests.retain(|request| !is_activation(&request));
        assert!(start.elapsed() < TIMEOUT);
        requests
    }
}

#[test]
fn the_guest_gets_its_replies_in_every_vm() {
    let guest = Options::default().start();
    let handle = guest.handle.clone();
    for resets in 1..5 {
        guest.assert_works();
        guest.order(SELECT_FILES);
        let before = guest.orders.selected.load(SeqCst);
        wait_until("the files are selected", || {
            guest.orders.selected.load(SeqCst) > before
        });
        assert_eq!(handle.status().variables, Some(Health::Works));
        guest.order(IDLE);
        if resets % 2 == 0 {
            handle.reset().unwrap();
        } else {
            guest.orders.reset.store(true, SeqCst);
        }
        wait_until("the VM is reset", || {
            handle.reset_statistics().count == resets
        });
    }
    guest.assert_works();
    handle.end();
    assert_requested(&guest.result);
    assert_eq!(guest.orders.wrong.load(SeqCst), 0);
    assert_eq!(guest.orders.was_busy.load(SeqCst), 0);
    assert!(
        !guest
            .events
            .try_iter()
            .any(|e| matches!(e, Event::VariablesFailed { .. }))
    );
    let requests = guest.end();
    let resets = requests.iter().filter(|r| **r == Request::Reset).count();
    assert_eq!(resets, 4);
}

/// The other process answers only one request at a time, and the other vCPUs do not wait for their
/// turn. So a pause needs one reply, however many vCPUs there are.
#[test]
fn the_wait_does_not_grow_with_the_vcpus() {
    for vcpus in [1, crate::saved::MAX_VCPUS.min(255) as u32] {
        let (script, release) = stepwise();
        let guest = Options {
            vcpus,
            ..Options::with_script(script)
        }
        .start();
        guest.order(SEND);
        // The guest tells that it begins just before that. A pause between them needs no reply.
        let arrived = || guest.orders.arrived.load(SeqCst);
        wait_until("the request arrives", || arrived() == 1);
        let others = u64::from(vcpus) * 2;
        wait_until("all vCPUs have asked", || {
            guest.orders.begun.load(SeqCst) >= if vcpus == 1 { 1 } else { others }
        });
        assert_eq!(guest.done(), 0);
        thread::scope(|scope| {
            let pause = scope.spawn(|| guest.handle.pause(TIMEOUT));
            // Before this, the vCPU that gets the reply, or one that waits for its turn, could send another
            // request.
            wait_until("only the vCPU with the request is not paused", || {
                let threads = guest.handle.0.lock().announced_vcpus().cloned().unwrap();
                let paused = threads.wait_until_paused(Some(Instant::now()));
                threads.has_to_pause()
                    && matches!(paused, Err(ThreadsError::NoAnswer(ids)) if ids.len() == 1)
            });
            thread::sleep(Duration::from_millis(300));
            assert!(!pause.is_finished(), "{vcpus}");
            release.send(()).unwrap();
            assert_eq!(pause.join().unwrap(), Ok(()));
        });
        // Only one had to be answered.
        assert_eq!(guest.done(), 0);
        assert_eq!(arrived(), 1, "{vcpus}");
        guest.order(IDLE);
        // The others can still send one. Without an answer, it would become a fault while the resume
        // takes its time.
        drop(release);
        let resumed = guest.handle.resume(TIMEOUT);
        let status = guest.handle.status();
        let reasons = (status.variables, status.error);
        assert_eq!(resumed, Ok(()), "{vcpus}: {reasons:?}");
        // With others, the vCPU can already see the status of the next request.
        if vcpus == 1 {
            wait_until("the guest has the reply", || guest.done() == 1);
        }
        assert_eq!(guest.orders.wrong.load(SeqCst), 0);
        guest.handle.end();
        assert_requested(&guest.result);
        // Each of the others can have sent one after the pause.
        assert!(guest.end().len() <= vcpus as usize);
    }
}

/// 4.3 in `06-variable-service.md`.
#[test]
fn a_pause_waits_for_the_reply_or_its_own_limit() {
    let (script, release) = stepwise();
    let guest = Options::with_script(script).start();
    let handle = guest.handle.clone();
    guest.begin();
    let start = Instant::now();
    let limit = Duration::from_millis(200);
    let paused = handle.pause(limit);
    assert!(
        matches!(paused, Err(OperationError::TimedOut(_))),
        "{paused:?}"
    );
    assert!(start.elapsed() >= limit && start.elapsed() < SOON);
    assert_eq!(handle.state(), VmState::Running);
    // The VM goes on.
    release.send(()).unwrap();
    wait_until("the guest has the reply", || guest.done() == 1);
    // A power button does not disturb a request either.
    guest.begin();
    handle.press_power_button().unwrap();
    release.send(()).unwrap();
    wait_until("the guest has the reply", || guest.done() == 2);
    handle.end();
    assert_requested(&guest.result);
    guest.end();
}

/// The vCPU does not wait any more, but the reset itself does.
#[test]
fn a_reset_waits_for_the_reply_until_somebody_ends_it() {
    for ends in [false, true] {
        let (script, release) = stepwise();
        let guest = Options::with_script(script).start();
        let handle = guest.handle.clone();
        guest.begin();
        handle.reset().unwrap();
        wait_until("the last VM is gone", || {
            matches!(handle.0.lock().phase, Phase::Starting)
        });
        thread::sleep(Duration::from_millis(200));
        assert!(matches!(handle.0.lock().phase, Phase::Starting));
        // Any number of them is one.
        for _ in 0..50 {
            handle.reset().unwrap();
        }
        if ends {
            let start = Instant::now();
            assert!(handle.end());
            assert_requested(&guest.result);
            assert!(start.elapsed() < SOON);
            drop(release);
            // The request for the reset was not sent.
            assert_eq!(guest.end().len(), 1);
            continue;
        }
        release.send(()).unwrap();
        drop(release);
        guest.assert_works();
        assert_eq!(handle.reset_statistics().count, 1);
        guest.order(IDLE);
        handle.end();
        assert_requested(&guest.result);
        let requests = guest.end();
        assert!(matches!(
            requests[..],
            [Request::Guest(_), Request::Reset, Request::Guest(_), ..]
        ));
    }
}

#[test]
fn an_end_does_not_wait_for_the_reply() {
    let (script, release) = stepwise();
    let guest = Options::with_script(script).start();
    guest.begin();
    let start = Instant::now();
    assert!(guest.handle.end());
    assert_requested(&guest.result);
    assert!(start.elapsed() < SOON, "{:?}", start.elapsed());
    assert_eq!(guest.done(), 0);
    drop(release);
    guest.end();
}

/// Every state of the VM in which the fault can come. The time for the operator does not count.
#[test]
fn a_fault_ends_the_vm_at_once() {
    type Prepare = fn(&Guest);
    let cases: [(&str, Prepare); 7] = [
        ("the guest runs", |_| ()),
        ("nothing is known", |guest| {
            guest.begin();
        }),
        ("paused", |guest| guest.handle.pause(TIMEOUT).unwrap()),
        ("a pause waits", |guest| {
            guest.begin();
            let handle = guest.handle.clone();
            thread::spawn(move || handle.pause(TIMEOUT));
            thread::sleep(Duration::from_millis(50));
        }),
        ("a reset waits", |guest| {
            guest.begin();
            guest.handle.reset().unwrap();
            wait_until("the last VM is gone", || {
                matches!(guest.handle.0.lock().phase, Phase::Starting)
            });
        }),
        ("the operator wants a reset", |guest| {
            guest.handle.reset().unwrap();
        }),
        ("the guest wants a reset", |guest| {
            guest.orders.reset.store(true, SeqCst);
        }),
    ];
    for (name, prepare) in cases {
        println!("{name}");
        let (script, release) = stepwise();
        let guest = Options {
            failure_timeout: Duration::MAX,
            ..Options::with_script(script)
        }
        .start();
        wait_until("the VM runs", || guest.handle.has_started());
        prepare(&guest);
        let start = Instant::now();
        guest.cut();
        let result = guest.result();
        assert!(start.elapsed() < SOON, "{name}");
        assert!(
            matches!(result, Err(MachineError::VariablesFailed(_))),
            "{name}: {result:?}"
        );
        assert_eq!(guest.done(), 0, "{name}");
        guest.assert_no_other_vm();
        drop(release);
        guest.end();
    }
}

/// The guest never continues, although the VM still exists when the fault comes.
#[test]
fn a_process_that_is_too_slow_or_wrong_ends_the_vm() {
    let scripts: [fn(u64) -> Vec<Step>; 4] = [
        |_| vec![],
        |_| vec![Step::Saving(false)],
        |_| vec![Step::End],
        |_| vec![Step::Packet(vec![1; 30])],
    ];
    for script in scripts {
        let guest = Options {
            timeouts: timeouts(200, 400),
            failure_timeout: Duration::MAX,
            ..Options::with_script(Box::new(move |_, number, _| script(number)))
        }
        .start();
        guest.order(SEND);
        let result = guest.result();
        assert!(matches!(result, Err(MachineError::VariablesFailed(_))));
        assert_eq!(guest.orders.begun.load(SeqCst), 1);
        assert_eq!(guest.done(), 0);
        guest.assert_no_other_vm();
        guest.end();
    }
}

/// The next VM must not begin, but the last one is not lost before that: the other process does not
/// answer the reset.
#[test]
fn a_reset_that_the_process_does_not_answer_ends_the_machine() {
    let script = |request: &Request, _, reply| match request {
        Request::Reset => vec![Step::End],
        _ => answer(reply),
    };
    let guest = Options {
        failure_timeout: Duration::MAX,
        ..Options::with_script(Box::new(script))
    }
    .start();
    guest.assert_works();
    guest.handle.reset().unwrap();
    guest.assert_failed();
}

/// No guest runs if the fault comes before it starts.
#[test]
fn a_fault_before_the_start_is_not_missed() {
    // Before the call.
    let (go, wait) = channel::<()>();
    let guest = Options::default().start_with(|mut machine, result| {
        thread::spawn(move || {
            wait.recv().unwrap();
            result.send(machine.run())
        });
    });
    guest.order(SEND);
    guest.cut_and_wait();
    go.send(()).unwrap();
    assert_eq!(guest.orders.begun.load(SeqCst), 0);
    guest.assert_failed();

    // At every moment of the start.
    for point in [
        Point::Begun,
        Point::Starting,
        Point::Announced,
        Point::Restored,
    ] {
        let (at_point, is_there) = channel();
        let (go, wait) = channel::<()>();
        let guest = Options::default().start_with(|mut machine, result| {
            thread::spawn(move || {
                hook::set(point, move || {
                    at_point.send(()).unwrap();
                    wait.recv().unwrap();
                });
                result.send(machine.run())
            });
        });
        guest.order(SEND);
        is_there.recv_timeout(TIMEOUT).unwrap();
        guest.cut_and_wait();
        go.send(()).unwrap();
        let result = guest.result();
        let failed = matches!(result, Err(MachineError::VariablesFailed(_)));
        assert!(failed, "{point:?}: {result:?}");
        assert_eq!(guest.orders.begun.load(SeqCst), 0, "{point:?}");
        guest.assert_no_other_vm();
        guest.end();
    }
}

/// The vCPUs learn the fault from the control thread, so an operation that ends before that must not let
/// them run again.
#[test]
fn nothing_lets_the_vcpus_run_after_a_fault() {
    let (open, gate) = channel();
    let guest = Options {
        gate: Some(gate),
        ..Options::default()
    }
    .start();
    guest.assert_works();
    guest.handle.pause(TIMEOUT).unwrap();
    guest.cut_and_wait();
    // The reason is known before anything of the VM has ended.
    let fault = guest.handle.0.lock().variables_fault.unwrap();
    let error = MachineError::VariablesFailed(fault).to_string();
    assert_eq!(guest.handle.status().error, Some(error.clone()));
    assert_eq!(guest.handle.result(), Some(Err(error.clone())));
    {
        let mut state = guest.handle.0.lock();
        let vcpus = state.announced_vcpus().unwrap().clone();
        assert!(!vcpus.is_ending());
        state.run_vcpus(&vcpus);
        assert!(vcpus.is_paused());
        // Nobody waits for the next VM.
        assert!(state.is_last());
    }
    let wait = guest.handle.0.wait_until_gone(|| false, TIMEOUT, true);
    assert_eq!(wait, Wait::Ended);
    assert!(!guest.handle.0.wait_for_start(None));
    // It would never be done.
    assert_eq!(guest.handle.reset(), Err(OperationError::Ended));
    assert!(!guest.handle.0.lock().reset);
    assert_eq!(
        try_to_save(&guest.handle),
        [Code::UefiVarsFault, Code::VmFailed]
    );
    drop(open);
    // The same is the result.
    wait_until("the machine has ended", || {
        guest.handle.state() == VmState::Ended
    });
    assert_eq!(guest.handle.status().error, Some(error));
    guest.assert_failed();
}

/// A vCPU does not end in time, so the error is another one. It still tells the fault, which was known
/// before.
#[test]
fn a_vcpu_that_does_not_end_does_not_hide_the_fault() {
    let guest = Options {
        end_timeout: Some(Duration::from_secs(1)),
        ..Options::default()
    }
    .start();
    guest.assert_works();
    guest.order(IDLE);
    let blocked = guest.block();
    guest.cut_and_wait();
    let before = guest.handle.status().error.unwrap();
    let result = guest.result();
    let Err(MachineError::NotEnded(e)) = &result else {
        panic!("{result:?}");
    };
    let fault = guest.handle.0.lock().variables_fault;
    assert!(fault.is_some() && e.variables == fault, "{e:?}");
    let error = result.unwrap_err().to_string();
    let expected = [&before, "cannot end the VM: ..."].join("\n");
    let expected = expected.trim_end_matches("...");
    assert!(error.starts_with(expected), "{error}");
    assert_eq!(guest.handle.status().error, Some(error));
    guest.assert_no_other_vm();
    drop(blocked);
    guest.end();
}

/// It is already decided that the vCPUs have not ended when the variables fail.
#[test]
fn a_fault_is_not_why_a_vcpu_has_not_ended_before() {
    for failure_timeout in [Duration::ZERO, Duration::MAX] {
        let (open, gate) = channel();
        let guest = Options {
            end_timeout: Some(Duration::from_secs(1)),
            failure_timeout,
            gate: Some(gate),
            ..Options::default()
        }
        .start();
        guest.assert_works();
        guest.order(IDLE);
        let blocked = guest.block();
        let vcpus = guest.handle.0.lock().announced_vcpus().cloned().unwrap();
        vcpus.set_signal_error_for_test(libc::EAGAIN);
        drop(vcpus);
        guest.handle.reset().unwrap();
        wait_until("the vCPU has not ended", || {
            guest.handle.0.lock().next_vm_failed
        });
        guest.cut_and_wait();
        // Nobody may tell another reason than the machine will.
        assert_eq!(guest.handle.result(), None);
        drop(open);
        let result = guest.result();
        let Err(MachineError::NotEnded(e)) = &result else {
            panic!("{result:?}");
        };
        assert_eq!(e.variables, None);
        assert_eq!(
            guest.handle.status().error,
            Some(result.unwrap_err().to_string())
        );
        guest.assert_no_other_vm();
        drop(blocked);
        guest.end();
    }
}

/// Somebody has asked for the end before the variables fail, so the fault is not the reason either.
#[test]
fn a_fault_after_the_end_was_asked_for_is_not_why_a_vcpu_has_not_ended() {
    let guest = Options {
        end_timeout: Some(Duration::from_secs(3)),
        ..Options::default()
    }
    .start();
    guest.assert_works();
    guest.order(IDLE);
    let blocked = guest.block();
    guest.handle.end();
    guest.cut_and_wait();
    // Otherwise, this would be the same as the test above.
    assert!(
        !guest.handle.0.lock().next_vm_failed,
        "the host is too slow"
    );
    let result = guest.result();
    let Err(MachineError::NotEnded(e)) = &result else {
        panic!("{result:?}");
    };
    assert_eq!(e.variables, None);
    let error = result.unwrap_err().to_string();
    assert!(error.starts_with("cannot end the VM: "), "{error}");
    assert_eq!(guest.handle.status().error, Some(error));
    guest.assert_no_other_vm();
    drop(blocked);
    guest.end();
}

/// The guest can still run for a moment. A power-off then is not why the machine ends.
#[test]
fn a_power_off_after_a_fault_does_not_hide_it() {
    let (open, gate) = channel();
    let guest = Options {
        gate: Some(gate),
        ..Options::default()
    }
    .start();
    guest.assert_works();
    guest.cut_and_wait();
    // The vCPU does this without a lock.
    let ending = {
        let state = guest.handle.0.lock();
        Arc::clone(&state.progress.as_ref().unwrap().ending)
    };
    ending.begin_for_guest(ControlEnd::PoweredOff);
    drop(ending);
    drop(open);
    guest.assert_failed();
}

/// What was decided first stays the result, but the fault is still told, and there is no other VM.
#[test]
fn a_fault_does_not_change_an_end_that_is_decided() {
    for powers_off in [true, false] {
        let (at_point, is_there) = channel();
        let (go, wait) = channel::<()>();
        let (again, begins_again) = channel::<()>();
        let guest = Options::default().start_with(|mut machine, result| {
            thread::spawn(move || {
                hook::set(Point::Over, move || {
                    at_point.send(()).unwrap();
                    wait.recv().unwrap();
                });
                result.send(machine.run()).unwrap();
                // Another call never begins a VM.
                if begins_again.recv().is_ok() {
                    result.send(machine.run()).unwrap();
                }
            });
        });
        guest.assert_works();
        guest.order(IDLE);
        if powers_off {
            guest.orders.power_off.store(true, SeqCst);
        } else {
            guest.handle.end();
        }
        is_there.recv_timeout(TIMEOUT).unwrap();
        guest.cut_and_wait();
        go.send(()).unwrap();
        let expected = match powers_off {
            true => End::PoweredOff,
            false => End::Requested,
        };
        assert_eq!(guest.result().unwrap(), expected);
        assert_eq!(guest.handle.has_powered_off(), powers_off);
        guest.assert_no_other_vm();
        let done = guest.done();
        again.send(()).unwrap();
        let result = guest.result();
        assert!(
            matches!(result, Err(MachineError::VariablesFailed(_))),
            "{result:?}"
        );
        assert!(!guest.handle.has_powered_off());
        assert_eq!(guest.done(), done);
        assert!(guest.events.try_iter().next().is_none());
        guest.end();
    }
}

/// The operator has asked for the end, but nothing else knows it yet.
#[test]
fn a_fault_does_not_change_an_end_that_was_asked_for() {
    let guest = Options::default().start();
    guest.assert_works();
    guest.handle.0.lock().end = true;
    guest.cut();
    assert_requested(&guest.result);
    guest.assert_no_other_vm();
    guest.end();
}

/// The next VM cannot be built. That stays the error, whether or not the machine waits for the
/// operator then.
#[test]
fn a_fault_does_not_hide_why_there_is_no_next_vm() {
    for failure_timeout in [Duration::ZERO, Duration::MAX] {
        let waits = !failure_timeout.is_zero();
        let (at_point, is_there) = channel();
        let (go, wait) = channel::<()>();
        let guest = Options {
            failure_timeout,
            ..Options::default()
        }
        .start_with(|mut machine, result| {
            thread::spawn(move || {
                hook::set(Point::Over, move || {
                    at_point.send(()).unwrap();
                    let _ = wait.recv();
                });
                result.send(machine.run())
            });
        });
        guest.assert_works();
        guest.order(IDLE);
        guest.orders.cannot_be_built.store(true, SeqCst);
        guest.handle.reset().unwrap();
        if waits {
            wait_until("the VM has failed", || {
                guest.handle.state() == VmState::Failed
            });
        } else {
            is_there.recv_timeout(TIMEOUT).unwrap();
        }
        guest.cut_and_wait();
        // Until the machine knows its result, it must not tell another one.
        let known = guest.handle.result();
        assert_eq!(known.is_some(), waits);
        drop(go);
        let result = guest.result();
        assert!(matches!(result, Err(MachineError::Device(_))), "{result:?}");
        let text = result.unwrap_err().to_string();
        assert!(known.is_none_or(|known| known == Err(text.clone())));
        assert_eq!(guest.handle.result(), Some(Err(text)));
        guest.assert_no_other_vm();
        guest.end();
    }
}

/// Without this, the machine would end as if the operator had wanted it.
#[test]
fn a_reset_after_the_end_of_the_connection_is_a_fault() {
    let guest = Options::default().start();
    guest.assert_works();
    guest.order(IDLE);
    let finished = guest.variables.call(Request::Finish, None, || false);
    assert!(matches!(finished, Ok(Reply::Finished(_))), "{finished:?}");
    guest.handle.reset().unwrap();
    guest.assert_failed();
}

/// The operator asks for a reset after the wrong firmware was noticed, but before anybody can know
/// that.
#[test]
fn a_reset_that_comes_with_a_failure_is_still_done() {
    let guest = Options {
        failure_timeout: Duration::MAX,
        ..Options::default()
    }
    .start();
    wait_until("the guest runs", || {
        let state = guest.handle.0.lock();
        // The thread of the variables needs this lock before the guest can run.
        state.progress.is_some() && state.started && !state.waits_for_variables()
    });
    {
        let mut state = guest.handle.0.lock();
        let ending = Arc::clone(&state.progress.as_ref().unwrap().ending);
        guest.order(SELECT_FILES);
        wait_until("the control thread has ended", || {
            ending.control().is_some()
        });
        guest.order(IDLE);
        state.reset = true;
    }
    wait_until("the next VM runs", || {
        guest.handle.reset_statistics().count == 1
    });
    guest.assert_works();
    guest.handle.end();
    assert_requested(&guest.result);
    guest.end();
}

/// The VM waits for the operator because of another failure. That stays the error.
#[test]
fn a_fault_ends_the_wait_for_the_operator() {
    let guest = Options {
        failure_timeout: Duration::MAX,
        ..Options::default()
    }
    .start();
    // The firmware has not used the device before.
    guest.order(SELECT_FILES);
    wait_until("the VM has failed", || {
        guest.handle.state() == VmState::Failed
    });
    guest.order(IDLE);
    let blockers = guest.handle.blockers(IO_LIMIT);
    let codes: Vec<_> = blockers.iter().map(|b| b.code).collect();
    assert_eq!(codes, [Code::VmFailed]);
    guest.cut();
    let result = guest.result();
    assert!(
        matches!(result, Err(MachineError::FirmwareWithoutVariables)),
        "{result:?}"
    );
    guest.assert_no_other_vm();
    guest.end();
}

/// Another image could keep the variables where the guest can change them, so it must not begin to
/// look for a boot loader.
#[test]
fn firmware_that_does_not_use_the_variables_is_stopped() {
    // The VM can be reset, but the same happens again.
    let guest = Options {
        failure_timeout: Duration::MAX,
        ..Options::default()
    }
    .start();
    let handle = guest.handle.clone();
    for count in 0..3 {
        wait_until("the next VM exists", || {
            handle.reset_statistics().count == count
        });
        guest.order(SELECT_FILES);
        wait_until("the VM has failed", || handle.state() == VmState::Failed);
        guest.order(IDLE);
        let error = MachineError::FirmwareWithoutVariables.to_string();
        assert_eq!(handle.result(), Some(Err(error)));
        // The vCPU did not continue.
        assert_eq!(guest.orders.selected.load(SeqCst), 0);
        assert_eq!(handle.status().variables, Some(Health::Works));
        handle.reset().unwrap();
    }
    // Any request for the variables shows that it is the right one.
    guest.assert_works();
    guest.order(SELECT_FILES);
    wait_until("the files are selected", || {
        guest.orders.selected.load(SeqCst) > 0
    });
    handle.end();
    assert_requested(&guest.result);
    guest.end();

    // Without a wait for the operator.
    let guest = Options::default().start();
    guest.order(SELECT_FILES);
    let result = guest.result();
    assert!(matches!(
        result,
        Err(MachineError::FirmwareWithoutVariables)
    ));
    guest.end();
}

/// Why that is refused. Nothing is written.
fn try_to_save(handle: &MachineHandle) -> Vec<Code> {
    let [state, ram] = [(); 2].map(|()| memory_file());
    let files = SaveFiles {
        state: &state,
        ram: &ram,
    };
    let result = handle.save(&files, TIMEOUT, &|| false);
    let Err(SaveError::Blocked(blockers)) = result else {
        panic!("{result:?}");
    };
    for file in [&state, &ram] {
        assert_eq!(file.metadata().unwrap().len(), 0);
    }
    blockers.iter().map(|b| b.code).collect()
}

/// A reset would be refused, so nothing says that it helps.
#[test]
fn nobody_hears_that_a_reset_helps_without_keep() {
    let (at_point, is_there) = channel();
    let (go, wait) = channel::<()>();
    let guest = Options {
        failure_timeout: Duration::MAX,
        ..Options::default()
    }
    .start_with(|mut machine, result| {
        thread::spawn(move || {
            hook::set(Point::Over, move || {
                at_point.send(()).unwrap();
                wait.recv().unwrap();
            });
            result.send(machine.run())
        });
    });
    guest.assert_works();
    guest.cut();
    is_there.recv_timeout(TIMEOUT).unwrap();
    let blockers = guest.handle.blockers(IO_LIMIT);
    assert_eq!(blockers[0].code, Code::UefiVarsFault, "{blockers:?}");
    let has_reset = |b: &Blocker| b.remedies.contains(&Remedy::Reset);
    assert!(!blockers.iter().any(has_reset), "{blockers:?}");
    assert!(!guest.handle.status().variables_can_restart);
    assert_eq!(guest.handle.reset(), Err(OperationError::Ended));
    go.send(()).unwrap();
    guest.assert_failed();
}

#[test]
fn a_delay_is_told_once_a_minute() {
    let script = |request: &Request, _, reply| {
        let mut steps = answer(reply);
        if let Request::Guest(_) = request {
            steps.insert(0, Step::Saving(true));
        }
        steps
    };
    let guest = Options::with_script(Box::new(script)).start();
    for _ in 0..5 {
        guest.assert_works();
    }
    guest.order(IDLE);
    guest.handle.reset().unwrap();
    wait_until("the VM is reset", || {
        guest.handle.reset_statistics().count == 1
    });
    guest.assert_works();
    guest.handle.end();
    assert_requested(&guest.result);
    let delays = guest
        .events
        .try_iter()
        .filter(|event| *event == Event::VariablesDelayed);
    assert_eq!(delays.count(), 1);
    guest.end();
}

/// Whatever comes first, nothing waits forever and there is at most one fault.
#[test]
fn a_fault_at_the_same_time_as_a_reset() {
    let mut random = random_numbers(343);
    for _ in 0..60 {
        let guest = Options {
            vcpus: 2,
            failure_timeout: Duration::MAX,
            ..Options::default()
        }
        .start();
        guest.assert_works();
        let handle = guest.handle.clone();
        let wait = Duration::from_micros(random() % 3000);
        let by_guest = random().is_multiple_of(2);
        let reset = {
            let orders = Arc::clone(&guest.orders);
            thread::spawn(move || match by_guest {
                true => orders.reset.store(true, SeqCst),
                false => drop(handle.reset()),
            })
        };
        let start = Instant::now();
        while start.elapsed() < wait {
            std::hint::spin_loop();
        }
        guest.cut();
        reset.join().unwrap();
        guest.assert_failed();
    }
}

/// Requests, and at the same time pauses, resets and in the end the end or a fault.
#[test]
fn random_operations_during_requests() {
    let rounds = std::env::var("TIVISOR_STRESS_ROUNDS").map_or(12, |n| n.parse().unwrap());
    let mut counts = [0u64; 5];
    for round in 0..rounds {
        let mut random = random_numbers(round + 1);
        let mut delays = random_numbers(round + 1000);
        let script = move |request: &Request, _, reply| {
            let mut steps = answer(reply);
            if let Request::Guest(_) = request {
                let wait = Duration::from_micros(delays() % 3000);
                steps.insert(0, Step::Saving(false));
                steps.insert(1, Step::Wait(wait));
            }
            steps
        };
        let guest = Options {
            vcpus: [1, 4][round as usize % 2],
            failure_timeout: Duration::MAX,
            ..Options::with_script(Box::new(script))
        }
        .start();
        let handle = guest.handle.clone();
        wait_until("the VM runs", || handle.has_started());
        guest.order(SEND);
        let mut resets = 0;
        for _ in 0..60 {
            match random() % 16 {
                0 if resets < 4 => {
                    resets += 1;
                    handle.reset().unwrap();
                    counts[0] += 1;
                }
                1..5 => {
                    let limit = Duration::from_micros(random() % 4000);
                    match handle.pause(limit) {
                        Ok(()) => counts[1] += 1,
                        Err(OperationError::TimedOut(_)) => counts[2] += 1,
                        // A reset has been faster.
                        Err(OperationError::Ended) => {}
                        Err(e) => panic!("{e}"),
                    }
                }
                _ => {}
            }
            let start = Instant::now();
            let wait = Duration::from_micros(random() % 1500);
            while start.elapsed() < wait {
                std::hint::spin_loop();
            }
            match handle.resume(TIMEOUT) {
                Ok(())
                | Err(
                    OperationError::NotAllowed(VmState::Running)
                    | OperationError::Ended
                    | OperationError::ResumeInterrupted,
                ) => {}
                Err(e) => panic!("{e}"),
            }
        }
        // Whatever happened, it still works.
        wait_until("the VM is there", || {
            handle.state() == VmState::Running || handle.resume(TIMEOUT).is_ok()
        });
        guest.assert_works();
        assert_eq!(guest.orders.wrong.load(SeqCst), 0);
        counts[3] += guest.done();
        if random().is_multiple_of(2) {
            handle.end();
            assert_requested(&guest.result);
            guest.end();
        } else {
            counts[4] += 1;
            guest.cut();
            guest.assert_failed();
        }
    }
    println!("resets, pauses, pauses that were too long, replies, faults: {counts:?}");
}

/// The usual firmware keeps its variables in its own RAM.
#[test]
fn the_other_image_is_stopped() {
    let mut config = Config::new(
        Topology::one_package(1),
        256 << 20,
        BootSource::Firmware(Firmware::new(crate::uefi::firmware())),
        Duration::ZERO,
    );
    let (ours, theirs) = pair();
    let service = Service::usual(theirs, false);
    let variables = Variables::start(Client::new(ours, Timeouts::USUAL).unwrap()).unwrap();
    let generation = prepare(&variables);
    if let BootSource::Firmware(firmware) = &mut config.boot {
        firmware.variables = Some(variables);
        // Somebody has changed the information.
        firmware.info = info_about(&firmware.image).into();
    }
    let mut machine = Machine::new(Host::open().unwrap(), config).unwrap();
    machine.use_variables(generation);
    let result = machine.run();
    drop(machine);
    assert!(
        matches!(result, Err(MachineError::FirmwareWithoutVariables)),
        "{result:?}"
    );
    assert_eq!(service.end().1.len(), 3);
}

/// The right image finds the device, and asks for variables before it asks for the ACPI tables. The
/// other process here has no variables, so the firmware does not get far.
#[test]
#[ignore = "needs the image of `scripts/build-firmware.sh variables`"]
fn the_right_image_uses_the_device() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../.tmp/firmware/OVMF-variables.fd"
    );
    let image = std::fs::read(path).unwrap_or_else(|e| {
        panic!("cannot read {path}: {e}\nRun scripts/build-firmware.sh variables first.")
    });
    let (ours, theirs) = pair();
    let (for_test, requests) = channel();
    let mut usual = Usual::default();
    let service = Service::start(theirs, false, move |request, _| {
        let mut reply = usual.answer(request);
        if let (Request::Guest(request), Reply::Guest(bytes)) = (request, &mut reply) {
            for_test.send(request.bytes().to_vec()).unwrap();
            // EFI_NOT_FOUND.
            bytes[32..40].copy_from_slice(&0x8000_0000_0000_000eu64.to_le_bytes());
        }
        vec![Step::Reply(reply)]
    });
    let variables = Variables::start(Client::new(ours, Timeouts::USUAL).unwrap()).unwrap();
    let generation = prepare(&variables);
    let boot = BootSource::Firmware(Firmware {
        variables: Some(variables.clone()),
        info: std::fs::read([path, ".info"].concat()).unwrap().into(),
        ..Firmware::new(image)
    });
    let config = Config::new(Topology::one_package(1), 256 << 20, boot, Duration::ZERO);
    let running = Running::new(config, move |config| {
        let machine = Machine::new(Host::open().unwrap(), config).unwrap();
        machine.use_variables(generation);
        machine
    });
    let first = requests.recv_timeout(TIMEOUT).unwrap();
    // It asks for the largest size, and more follow.
    let expected = variable(11, &[]);
    assert_eq!(first[..16], expected[..16]);
    assert_eq!(first[24..32], expected[24..32]);
    for _ in 0..8 {
        requests.recv_timeout(TIMEOUT).unwrap();
    }
    let result = running.handle.result();
    assert!(
        !matches!(&result, Some(Err(e)) if *e == MachineError::FirmwareWithoutVariables.to_string()),
        "{result:?}"
    );
    running.handle.end();
    drop(running);
    drop((variables, service));
}
