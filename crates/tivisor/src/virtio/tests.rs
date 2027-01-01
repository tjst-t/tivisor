//! Tests with the PCI bus, the control thread and the device thread, but without a VM. The
//! test takes the place of the vCPUs and the driver.

mod bugs;
pub(crate) mod disk;
mod faults;
mod input;
mod machine;
mod moves;
pub(crate) mod net;
mod random;
mod registers;
mod requests;
mod stops;
mod waits;

use std::fs::File;
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, Weak, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use self::disk::removal::Removals;
use super::in_flight::IoInFlight;
use super::pci::{Host, SetIoeventfd};
use super::registers::{
    ACKNOWLEDGE, DRIVER, DRIVER_OK, FAILED, FEATURES_OK, NEEDS_RESET, NO_VECTOR, common,
};
use super::rng::Rng;
use super::*;
use crate::address_map::AddressMap;
use crate::bus::{Bus, ConfigChange, DeviceBus};
use crate::control::{Control, ControlEnd, ControlHandle, Event, Outcome};
use crate::devices::{Devices, RestoredDevices};
use crate::host_work::{PausingDisks, UnfinishedIo};
use crate::ioapic::Msi;
use crate::memory::GuestMemory;
use crate::pci::PciSlot;
use crate::pci::{PartlyRecorded, PciNotRestored, PciRoot, PciState};
use crate::saved::format::{Item as _, memory_for, read_all};
use crate::virtqueue::Written;

/// Limit for everything that must happen.
const TIMEOUT: Duration = Duration::from_secs(60);
/// How long to watch something that must not happen.
const WATCH: Duration = Duration::from_millis(50);

const SLOT: u8 = 1;
const PCI_SLOT: PciSlot = PciSlot::on_bus_0(SLOT);
const COMMAND: u16 = 0x04;
const MEMORY: u32 = 1 << 1;
const BUS_MASTER: u32 = 1 << 2;

/// RAM for the rings and buffers of a queue.
const QUEUE_RAM: u64 = 0x1_0000;
/// Where those of the first two devices are, with 4 queues each.
const QUEUES: u64 = 0x10_0000;

#[track_caller]
pub(super) fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < TIMEOUT, "timeout: {what}");
        std::thread::sleep(Duration::from_micros(100));
    }
}

/// Calls a function at the end, also after a panic.
pub struct OnDrop<F: Fn()>(pub F);

impl<F: Fn()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}

/// What the fake host has seen.
#[derive(Default)]
struct Log {
    messages: Mutex<Vec<Msi>>,
    /// Addresses that KVM would watch for this device.
    ioeventfds: Mutex<Vec<u64>>,
    /// Those of all devices of the VM.
    all_ioeventfds: Arc<Mutex<Vec<u64>>>,
    /// How often an address was added that KVM watches already, which it refuses.
    duplicates: AtomicUsize,
    /// How many more can be added before the host refuses.
    ioeventfds_left: AtomicUsize,
    /// Whether sending a message panics.
    panic_in_send: AtomicBool,
    /// How often it has.
    panics_in_send: AtomicUsize,
    /// Whether the host refuses to remove one.
    keep_ioeventfds: AtomicBool,
}

impl Log {
    fn host(self: &Arc<Self>, memory: &Arc<GuestMemory>) -> Host {
        let messages = Arc::clone(self);
        let ioeventfds = Arc::clone(self);
        let set_ioeventfd: SetIoeventfd = Box::new(move |address, _, add| {
            let refused = || io::Error::from_raw_os_error(libc::ENOSPC);
            let log = &ioeventfds;
            let mut list = log.ioeventfds.lock().unwrap();
            let mut all = log.all_ioeventfds.lock().unwrap();
            if add {
                let left = log.ioeventfds_left.load(Ordering::SeqCst);
                let left = left.checked_sub(1).ok_or_else(refused)?;
                if all.contains(&address) {
                    log.duplicates.fetch_add(1, Ordering::SeqCst);
                    return Err(io::Error::from_raw_os_error(libc::EEXIST));
                }
                log.ioeventfds_left.store(left, Ordering::SeqCst);
                list.push(address);
                all.push(address);
            } else {
                if log.keep_ioeventfds.load(Ordering::SeqCst) {
                    return Err(refused());
                }
                let index = list.iter().position(|&a| a == address);
                list.remove(index.expect("only what was added is removed"));
                all.retain(|&a| a != address);
            }
            Ok(())
        });
        Host {
            memory: Arc::clone(memory),
            send_message: Box::new(move |msi| {
                if messages.panic_in_send.load(Ordering::SeqCst) {
                    messages.panics_in_send.fetch_add(1, Ordering::SeqCst);
                    panic!("asked to panic");
                }
                messages.messages.lock().unwrap().push(msi);
                true
            }),
            set_ioeventfd,
            keep_vm: Arc::clone(self) as _,
            vm: None,
            behind_port: false,
        }
    }
}

/// Where the devices of a [`Machine`] are.
enum Place {
    /// In the slots from [`SLOT`].
    Bus0,
    /// Behind a root port in [`SLOT`].
    BehindPort,
    /// The same, but the device can be removed.
    BehindHotplugPort(Removals),
}

/// A machine without vCPUs. The devices are in the slots from [`SLOT`].
struct Machine {
    bus: Option<DeviceBus>,
    handle: ControlHandle,
    /// Also returns the I/O that the next VM would wait for.
    control: Option<JoinHandle<(ControlEnd, Vec<UnfinishedIo>)>>,
    /// In the order of the slots.
    functions: Vec<Arc<VirtioPci>>,
    events: Mutex<mpsc::Receiver<Event>>,
    memory: Arc<GuestMemory>,
    logs: Vec<Arc<Log>>,
    pausing: PausingDisks,
    /// Only for a restored one.
    partly_compared: Vec<PartlyRecorded>,
    /// The same devices as `with_devices` returns, for another thread that stops them.
    others: Mutex<Devices>,
    /// Whether the devices are the functions of one device behind a root port in [`SLOT`].
    behind_port: bool,
}

/// What is left of a machine whose devices are stopped.
#[derive(Clone, PartialEq)]
struct Saved {
    pci: PciState,
    /// Only the part that the tests use.
    ram: Vec<u8>,
}

impl Saved {
    fn of(machine: &Machine) -> Self {
        let mut ram = vec![0; 8 * QUEUE_RAM as usize];
        machine.memory.read(QUEUES, &mut ram).unwrap();
        // Every state of these tests can be in a file, and the next machine gets it from there.
        let pci = machine.handle.pci_state().unwrap();
        let mut data = Vec::new();
        pci.write(&mut data).unwrap();
        let read = read_all(&data, memory_for(data.len()));
        assert_eq!(read.as_ref(), Ok(&pci));
        Self { pci, ram }
    }
}

/// Builds the backend of one device.
type Create = Box<dyn FnOnce(Signal, IoTracker) -> io::Result<Box<dyn Backend>>>;

/// Builds one device.
type Build = Box<dyn FnOnce(Host) -> io::Result<Arc<VirtioPci>>>;

fn rng() -> (Description, Create) {
    let create = |signal, _| Ok(Box::new(Rng::new(signal)?) as _);
    (Rng::description(), Box::new(create))
}

impl Machine {
    fn new(devices: impl IntoIterator<Item = (Description, Create)>) -> Self {
        Self::with_devices(devices).0
    }

    /// Also returns what stops the devices.
    fn with_devices(devices: impl IntoIterator<Item = (Description, Create)>) -> (Self, Devices) {
        Self::build(devices.into_iter().map(|(description, create)| -> Build {
            Box::new(move |host| VirtioPci::new(host, &description, create))
        }))
    }

    fn build(devices: impl IntoIterator<Item = Build>) -> (Self, Devices) {
        let (machine, devices, _) = Self::build_from(devices, None).unwrap();
        (machine, devices)
    }

    /// Continues with a saved machine, if there is one. The devices then wait.
    fn build_from(
        devices: impl IntoIterator<Item = Build>,
        saved: Option<&Saved>,
    ) -> Result<(Self, Devices, Option<RestoredDevices>), PciNotRestored> {
        Self::build_at(devices, saved, Place::Bus0)
    }

    /// The devices are functions behind a root port, whose memory and bus master are on.
    fn behind_port(devices: impl IntoIterator<Item = (Description, Create)>) -> Self {
        let devices = devices.into_iter().map(|(description, create)| -> Build {
            Box::new(move |host| {
                let behind_port = true;
                let host = Host {
                    behind_port,
                    ..host
                };
                VirtioPci::new(host, &description, create)
            })
        });
        let (machine, ..) = Self::build_at(devices, None, Place::BehindPort).unwrap();
        machine.set_port(MEMORY | BUS_MASTER);
        machine
    }

    /// The device behind a port for hotplug can be removed.
    fn with_hotplug(device: Build, removals: Removals) -> Self {
        let place = Place::BehindHotplugPort(removals);
        let (machine, ..) = Self::build_at([device], None, place).unwrap();
        machine.set_port(MEMORY | BUS_MASTER);
        machine
    }

    /// Writes the command register of the root port.
    fn set_port(&self, command: u32) {
        let address = 0xe000_0000 | u64::from(SLOT) << 15 | u64::from(COMMAND);
        self.finish(self.bus().mmio_write(address, &command.to_le_bytes()));
    }

    fn build_at(
        devices: impl IntoIterator<Item = Build>,
        saved: Option<&Saved>,
        place: Place,
    ) -> Result<(Self, Devices, Option<RestoredDevices>), PciNotRestored> {
        // Only what a test uses needs memory of the host.
        let map = AddressMap::direct_boot(64 << 20, 46).unwrap();
        let memory = Arc::new(GuestMemory::new(&map.ram_ranges()).unwrap());
        let mut root = PciRoot::new();
        let mut logs = Vec::new();
        let mut functions = Vec::new();
        let all_ioeventfds = Arc::default();
        for (slot, build) in (SLOT..).zip(devices) {
            let log = Arc::new(Log {
                all_ioeventfds: Arc::clone(&all_ioeventfds),
                ..Log::default()
            });
            log.ioeventfds_left.store(usize::MAX, Ordering::SeqCst);
            let device = build(log.host(&memory)).unwrap();
            if matches!(place, Place::Bus0) {
                root.add(slot, Arc::<VirtioPci>::clone(&device)).unwrap();
            }
            functions.push(device);
            logs.push(log);
        }
        let behind_port = !matches!(place, Place::Bus0);
        let all = functions.iter().map(|f| Arc::clone(f) as _).collect();
        let mut changes = None;
        match place {
            Place::Bus0 => {}
            Place::BehindPort => root.add_behind_port(SLOT, all).unwrap(),
            Place::BehindHotplugPort(own) => {
                root.add_hotplug_port(SLOT, all).unwrap();
                changes = Some(own);
            }
        }
        let mut partly_compared = Vec::new();
        let (bus, mut editor) = DeviceBus::new(map.clone());
        let (handle, mut control, restored) = if let Some(Saved { pci, ram }) = saved {
            memory.write(QUEUES, ram).unwrap();
            let restored = root.restore(&map, pci)?;
            partly_compared = restored.check_content()?;
            let bus = restored.attach(editor)?;
            let (handle, control, restored) = Control::restored(bus);
            (handle, control, Some(restored))
        } else {
            root.configure(&map).unwrap();
            root.attach(&mut editor).unwrap();
            let (handle, control) = Control::new(editor);
            (handle, control, None)
        };
        let (sender, events) = mpsc::channel();
        control.on_event(move |event| {
            let _ = sender.send(event);
        });
        if let Some(changes) = changes {
            control.change_devices_for(changes);
        }
        let pausing = control.pausing_disks();
        let devices = control.devices();
        let others = Mutex::new(control.devices());
        let machine = Self {
            others,
            bus: Some(bus),
            handle,
            functions,
            control: Some(std::thread::spawn(move || {
                let (end, mut limits, io) = control.run_and_keep_limits();
                limits.report_last_failures();
                (end, io)
            })),
            events: Mutex::new(events),
            memory,
            logs,
            pausing,
            partly_compared,
            behind_port,
        };
        Ok((machine, devices, restored))
    }

    fn with_rng() -> Self {
        Self::new([rng()])
    }

    fn device(&self, slot: u8) -> Device<'_> {
        let mut device = Device {
            machine: self,
            slot,
            bar: 0,
        };
        let [low, high] = [0x10, 0x14].map(|register| device.config_read(register));
        assert_eq!(low & 0xf, 0b1100, "64 bits and prefetchable");
        device.bar = u64::from(high) << 32 | u64::from(low & !0xf);
        device
    }

    fn first(&self) -> Device<'_> {
        self.device(SLOT)
    }

    fn bus(&self) -> &DeviceBus {
        self.bus.as_ref().unwrap()
    }

    /// Continues like a vCPU after an access.
    #[track_caller]
    fn finish(&self, change: Option<ConfigChange>) {
        let Some(change) = change else {
            return;
        };
        // On another thread, because the request has no limit if the device loses I/O.
        let (sender, answer) = mpsc::channel();
        let handle = self.handle.clone();
        std::thread::spawn(move || sender.send(handle.request(change)));
        match answer.recv_timeout(TIMEOUT) {
            Ok(outcome) => assert_eq!(outcome, Outcome::Done),
            Err(e) => panic!("the control thread has not finished {change:?}: {e}"),
        }
    }

    /// Returns when the control thread has done everything that is visible in the registers
    /// now, except for what waits for I/O.
    fn update(&self) {
        // Whatever the slot is, all devices are updated. But the answer waits only for the I/O
        // of this one, which does not exist.
        self.finish(Some(ConfigChange::UpdatePci(Some(0.into()))));
    }

    /// Ends the VM. Returns after all devices are gone.
    fn end(self) -> (ControlEnd, Arc<GuestMemory>) {
        let (end, memory, _) = self.end_with_io();
        (end, memory)
    }

    /// As `end`, and returns the I/O that has to finish before there can be another VM.
    fn end_with_io(mut self) -> (ControlEnd, Arc<GuestMemory>, Vec<UnfinishedIo>) {
        let control = self.control.take().unwrap();
        let Self {
            handle,
            bus,
            functions,
            ..
        } = self;
        drop((handle, bus, functions));
        wait_until("the end of the control thread", || control.is_finished());
        let (end, io) = control.join().unwrap();
        (end, self.memory, io)
    }
}

/// The view of a driver.
#[derive(Clone, Copy)]
struct Device<'a> {
    machine: &'a Machine,
    slot: u8,
    bar: u64,
}

impl Device<'_> {
    fn config_address(&self, register: u16) -> u64 {
        let place = if self.machine.behind_port {
            // Bus 1, and the slots are the functions.
            1 << 20 | u64::from(self.slot - SLOT) << 12
        } else {
            u64::from(self.slot) << 15
        };
        0xe000_0000 | place | u64::from(register)
    }

    fn config_read_bytes<const N: usize>(&self, register: u16) -> [u8; N] {
        let mut data = [0xff; N];
        let bus = self.machine.bus();
        self.machine
            .finish(bus.mmio_read(self.config_address(register), &mut data));
        data
    }

    fn config_read(&self, register: u16) -> u32 {
        u32::from_le_bytes(self.config_read_bytes(register))
    }

    fn config_write_bytes(&self, register: u16, data: &[u8]) {
        let bus = self.machine.bus();
        self.machine
            .finish(bus.mmio_write(self.config_address(register), data));
    }

    fn config_write(&self, register: u16, value: u32) {
        self.config_write_bytes(register, &value.to_le_bytes());
    }

    fn read_bytes<const N: usize>(&self, offset: u64) -> [u8; N] {
        let mut data = [0xff; N];
        let bus = self.machine.bus();
        self.machine
            .finish(bus.mmio_read(self.bar + offset, &mut data));
        data
    }

    fn write_bytes(&self, offset: u64, data: &[u8]) {
        let bus = self.machine.bus();
        self.machine.finish(bus.mmio_write(self.bar + offset, data));
    }

    fn read8(&self, offset: u64) -> u8 {
        self.read_bytes::<1>(offset)[0]
    }
    fn read16(&self, offset: u64) -> u16 {
        u16::from_le_bytes(self.read_bytes(offset))
    }
    fn read32(&self, offset: u64) -> u32 {
        u32::from_le_bytes(self.read_bytes(offset))
    }
    fn write8(&self, offset: u64, value: u8) {
        self.write_bytes(offset, &[value]);
    }
    fn write16(&self, offset: u64, value: u16) {
        self.write_bytes(offset, &value.to_le_bytes());
    }
    fn write32(&self, offset: u64, value: u32) {
        self.write_bytes(offset, &value.to_le_bytes());
    }

    fn status(&self) -> u8 {
        self.read8(common::STATUS)
    }
    fn set_status(&self, value: u8) {
        self.write8(common::STATUS, value);
    }

    fn enable_pci(&self) {
        self.config_write(COMMAND, MEMORY | BUS_MASTER);
    }

    /// Moves the BAR to `self.bar`, and leaves the device disabled.
    fn move_bar(&self) {
        self.config_write(COMMAND, 0);
        self.config_write(0x10, self.bar as u32);
        self.config_write(0x14, (self.bar >> 32) as u32);
    }

    /// Offset of the MSI-X capability.
    fn msix(&self) -> u16 {
        *self.capabilities(0x11).first().unwrap()
    }

    /// Offsets of the capabilities with this ID.
    fn capabilities(&self, id: u8) -> Vec<u16> {
        let mut found = Vec::new();
        let [mut next] = self.config_read_bytes(0x34);
        while next != 0 {
            let [this, pointer] = self.config_read_bytes(next.into());
            if this == id {
                found.push(next.into());
            }
            next = pointer;
        }
        found
    }

    /// Enables MSI-X. The data of vector n is 0x40 + n.
    fn enable_msix(&self) {
        let control = self.config_read(self.msix());
        for vector in 0..u64::from(control >> 16 & 0x7ff) + 1 {
            let entry = pci::VECTOR_TABLE + vector * 16;
            for (i, value) in (0..).zip([0xfee0_0000, 0, 0x40 + vector as u32, 0]) {
                self.write32(entry + i * 4, value);
            }
        }
        self.config_write(self.msix(), control | 1 << 31);
    }

    /// The data of the messages since the last call.
    fn messages(&self) -> Vec<u32> {
        let log = &self.machine.logs[usize::from(self.slot - SLOT)];
        let messages = std::mem::take(&mut *log.messages.lock().unwrap());
        messages.iter().map(|m| m.data).collect()
    }

    /// Selects features in both halves.
    fn choose_features(&self, features: u64) {
        for (half, value) in [(0, features as u32), (1, (features >> 32) as u32)] {
            self.write32(common::DRIVER_FEATURE_SELECT, half);
            self.write32(common::DRIVER_FEATURE, value);
        }
    }

    /// The steps before the queues.
    fn negotiate(&self, features: u64) {
        self.set_status(ACKNOWLEDGE);
        self.set_status(ACKNOWLEDGE | DRIVER);
        self.choose_features(features);
        self.set_status(ACKNOWLEDGE | DRIVER | FEATURES_OK);
        assert_eq!(self.status(), ACKNOWLEDGE | DRIVER | FEATURES_OK);
    }

    /// The place of a queue that the device has not used yet.
    fn queue(&self, index: u16, size: u16) -> DriverQueue {
        let device = u64::from(self.slot - SLOT) * 4;
        DriverQueue {
            memory: Arc::clone(&self.machine.memory),
            size,
            ram: QUEUES + (device + u64::from(index)) * QUEUE_RAM,
            next_available: 0,
            next_used: 0,
        }
    }

    /// Prepares a queue with new rings, and enables it. The vector is `index + 1`.
    fn enable_queue(&self, index: u16, size: u16) -> DriverQueue {
        let queue = self.queue(index, size);
        self.machine
            .memory
            .guest_write(queue.ram, &[0; QUEUE_RAM as usize]);
        self.write16(common::QUEUE_SELECT, index);
        self.write16(common::QUEUE_SIZE, size);
        self.write16(common::QUEUE_VECTOR, index + 1);
        for (field, address) in [
            (common::QUEUE_DESCRIPTORS, queue.descriptors()),
            (common::QUEUE_AVAILABLE, queue.available()),
            (common::QUEUE_USED, queue.used()),
        ] {
            self.write32(field, address as u32);
            self.write32(field + 4, (address >> 32) as u32);
        }
        self.write16(common::QUEUE_ENABLE, 1);
        queue
    }

    /// Does everything until DRIVER_OK for a device with one queue.
    fn start(&self) -> DriverQueue {
        self.start_with(VERSION_1, 8)
    }

    fn start_with(&self, features: u64, size: u16) -> DriverQueue {
        self.enable_pci();
        self.enable_msix();
        self.write16(common::CONFIG_VECTOR, 0);
        self.negotiate(features);
        let queue = self.enable_queue(0, size);
        self.set_status(ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK);
        queue
    }

    fn reset(&self) {
        self.set_status(0);
        assert_eq!(self.status(), 0);
    }

    /// Waits until another thread has reset the device, as far as that is possible before the
    /// end of its I/O. The device does not use its queues any more.
    fn wait_for_reset_during_io(&self) {
        // From then on, the vector does not change any more.
        wait_until("the reset", || {
            let new = self.read16(common::CONFIG_VECTOR) ^ 1;
            self.write16(common::CONFIG_VECTOR, new);
            self.read16(common::CONFIG_VECTOR) != new
        });
        self.machine.update();
    }

    /// Waits until another thread has turned the bus master bit off, as far as that is
    /// possible before the end of the I/O. The device does not use its queues any more.
    fn wait_for_stop_during_io(&self) {
        wait_until("the write", || self.config_read(COMMAND) & BUS_MASTER == 0);
        self.machine.update();
    }

    fn notify(&self, queue: u16) {
        let offset = pci::NOTIFY + u64::from(queue) * pci::NOTIFY_MULTIPLIER;
        self.write16(offset, queue);
    }

    /// Lets the entropy device fill a buffer of 64 bytes, and checks the interrupt.
    fn read_random(&self, queue: &mut DriverQueue) -> [u8; 64] {
        queue.offer_buffer(0, 64);
        self.notify(0);
        assert_eq!(queue.wait_for_used(), (0, 64));
        wait_until("an interrupt", || self.messages() == [0x41]);
        queue.read_buffer(0)
    }
}

/// The driver's side of a queue. Descriptor n has a buffer of its own.
struct DriverQueue {
    memory: Arc<GuestMemory>,
    size: u16,
    ram: u64,
    next_available: u16,
    next_used: u16,
}

impl DriverQueue {
    /// The same queue in another VM, which has a copy of the RAM.
    fn moved(self, machine: &Machine) -> Self {
        let memory = Arc::clone(&machine.memory);
        Self { memory, ..self }
    }

    const BUFFER: u64 = 0x40;

    fn descriptors(&self) -> u64 {
        self.ram
    }
    fn available(&self) -> u64 {
        self.ram + 0x4000
    }
    fn used(&self) -> u64 {
        self.ram + 0x6000
    }
    fn buffer(&self, head: u16) -> u64 {
        self.ram + 0x8000 + u64::from(head) * Self::BUFFER
    }

    fn descriptor(&self, head: u16, address: u64, len: u32, flags: u16) {
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(&address.to_le_bytes());
        bytes[8..12].copy_from_slice(&len.to_le_bytes());
        bytes[12..14].copy_from_slice(&flags.to_le_bytes());
        self.memory
            .guest_write(self.descriptors() + u64::from(head) * 16, &bytes);
    }

    fn offer(&mut self, head: u16) {
        let slot = u64::from(self.next_available % self.size);
        self.memory
            .guest_store_u16(self.available() + 4 + slot * 2, head);
        self.next_available = self.next_available.wrapping_add(1);
        self.memory
            .guest_store_u16(self.available() + 2, self.next_available);
    }

    /// Offers the buffer of a descriptor for writing.
    fn offer_buffer(&mut self, head: u16, len: u32) {
        const WRITE: u16 = 2;
        self.descriptor(head, self.buffer(head), len, WRITE);
        self.offer(head);
    }

    fn read_buffer<const N: usize>(&self, head: u16) -> [u8; N] {
        let mut data = [0; N];
        self.memory.read(self.buffer(head), &mut data).unwrap();
        data
    }

    fn used_index(&self) -> u16 {
        self.memory.guest_load_u16(self.used() + 2)
    }

    /// Waits for the next used entry. Returns its head and length.
    #[track_caller]
    fn wait_for_used(&mut self) -> (u32, u32) {
        wait_until("a used entry", || self.used_index() != self.next_used);
        let mut entry = [0; 8];
        let slot = u64::from(self.next_used % self.size);
        self.memory
            .read(self.used() + 4 + slot * 8, &mut entry)
            .unwrap();
        self.next_used = self.next_used.wrapping_add(1);
        let entry = u64::from_le_bytes(entry);
        (entry as u32, (entry >> 32) as u32)
    }

    /// All bytes that the device could write.
    fn content(&self) -> Vec<u8> {
        let mut data = vec![0; QUEUE_RAM as usize];
        self.memory.read(self.ram, &mut data).unwrap();
        data
    }
}

/// Requests that a [`Disk`] has given to the kernel, as the test sees them.
#[derive(Default)]
struct DiskState {
    in_flight: Mutex<Vec<(usize, IoInFlight)>>,
    /// All that were ever in `in_flight`.
    begun: AtomicUsize,
    /// Requests are kept in `waiting` instead of beginning.
    limited: AtomicBool,
    /// No requests are taken, because one has failed.
    held: AtomicBool,
    waiting: Mutex<Vec<(usize, Request)>>,
    /// What the requests use.
    file: Mutex<Weak<DeviceFile>>,
    /// Features of the last start.
    features: Mutex<Option<u64>>,
    refuse_start: AtomicBool,
    /// The device does not support to be saved.
    has_no_state: AtomicBool,
    /// The method that panics.
    panic_in: Mutex<Option<&'static str>>,
    /// End all requests at once instead of waiting for the test.
    immediate: AtomicBool,
    /// How often [`Backend::process`] was called.
    turns: AtomicUsize,
    /// How often [`Backend::stop`] was called.
    stops: AtomicUsize,
    /// What the next [`Backend::set_state`] does.
    on_set_state: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl DiskState {
    fn panic_in(&self, method: impl Into<Option<&'static str>>) {
        *self.panic_in.lock().unwrap() = method.into();
    }

    /// Called at the beginning of each method.
    fn enter(&self, method: &'static str) {
        let panics = *self.panic_in.lock().unwrap() == Some(method);
        if panics {
            // What the hook of the program does.
            crate::on_panic::record();
        }
        assert!(!panics, "asked to panic");
    }

    fn in_flight(&self) -> usize {
        self.in_flight.lock().unwrap().len()
    }

    /// How many requests the kernel got, and how many of them have ended.
    fn progress(&self) -> (usize, usize) {
        let in_flight = self.in_flight.lock().unwrap();
        let begun = self.begun.load(Ordering::SeqCst);
        (begun, begun - in_flight.len())
    }

    /// Ends the oldest I/O. There must be one, so only one thread at a time may call this.
    fn finish_one(&self) {
        // Both locks, so that no request is missing for a moment.
        let mut in_flight = self.in_flight.lock().unwrap();
        let (_, io) = in_flight.remove(0);
        finish(io);
    }

    /// The oldest I/O fails, and its request has to be tried again later.
    fn fail_one(&self) {
        let mut in_flight = self.in_flight.lock().unwrap();
        let (_, mut io) = in_flight.remove(0);
        // The kernel got the whole buffer.
        let request = io.parts().0;
        let len = request.writable_len();
        assert!(request.kernel_writes(0, len, 1024).is_some());
        self.held.store(true, Ordering::SeqCst);
        io.put_back(Written::Unknown);
    }
}

/// Ends a request like a thread for I/O does.
fn finish(mut io: IoInFlight) {
    // The buffer can be too short in the test with random requests.
    let written = io.parts().0.write(0, b"done").map_or(0, |()| 4);
    io.finish(Written::Ranges(&[]), written);
}

/// A device with two queues, whose I/O ends only when the test says so.
struct Disk {
    state: Arc<DiskState>,
    budget: Arc<DataBudget>,
    io: IoTracker,
    file: Arc<DeviceFile>,
}

impl Disk {
    const QUEUE_SIZE: u16 = 256;
    /// The first feature needs the second one.
    const FEATURES: u64 = 0b11;

    fn device() -> ((Description, Create), Arc<DiskState>) {
        let state = Arc::new(DiskState::default());
        let description = Description {
            device_type: 2,
            class: [1, 0, 0],
            features: Self::FEATURES,
            accepts_features: |features| features & 0b11 != 0b01,
            queue_sizes: vec![Self::QUEUE_SIZE; 2],
            config: (0..64).collect(),
        };
        let for_backend = Arc::clone(&state);
        let create = move |signal: Signal, io| {
            let file = Arc::new(File::open("/dev/null")?.into());
            *for_backend.file.lock().unwrap() = Arc::downgrade(&file);
            let budget = DataBudget::new(1 << 30, move || signal.send());
            let state = for_backend;
            Ok(Box::new(Self {
                state,
                budget,
                io,
                file,
            }) as _)
        };
        ((description, Box::new(create)), state)
    }
}

impl Disk {
    fn begin(&self, index: usize, request: Request) {
        let io = self.io.begin(request, &self.file);
        let mut in_flight = self.state.in_flight.lock().unwrap();
        in_flight.push((index, io));
        self.state.begun.fetch_add(1, Ordering::SeqCst);
    }

    fn begin_waiting(&self) {
        let waiting = std::mem::take(&mut *self.state.waiting.lock().unwrap());
        for (index, request) in waiting {
            self.begin(index, request);
        }
    }
}

impl Backend for Disk {
    fn queue_limits(&self, _: usize) -> QueueLimits {
        self.state.enter("queue_limits");
        QueueLimits {
            max_request: 1 << 20,
            budget: Arc::clone(&self.budget),
        }
    }

    fn start(&mut self, features: u64, operations: &mut SlowOperations) -> io::Result<()> {
        operations.add(1);
        self.state.enter("start");
        if self.state.refuse_start.load(Ordering::SeqCst) {
            return Err(io::Error::from_raw_os_error(libc::EBUSY));
        }
        *self.state.features.lock().unwrap() = Some(features);
        Ok(())
    }

    fn process(&mut self, queues: &mut Queues, batch: &mut Batch) -> Result<Turn, Fault> {
        self.state.turns.fetch_add(1, Ordering::SeqCst);
        self.state.enter("process");
        if !self.state.limited.load(Ordering::SeqCst) {
            self.begin_waiting();
        }
        if self.state.held.load(Ordering::SeqCst) {
            return Ok(Turn::Finished);
        }
        let mut turn = Turn::Finished;
        for index in queues.order() {
            let Some(queue) = queues.get(index) else {
                continue;
            };
            let result = take_all(queue, batch, |queue, request, length| {
                assert_eq!(length, Length::Allowed);
                if self.state.immediate.load(Ordering::SeqCst) {
                    queue.complete([request.finish(Written::Ranges(&[]), 0)])?;
                } else if self.state.limited.load(Ordering::SeqCst) {
                    self.state.waiting.lock().unwrap().push((index, request));
                } else {
                    self.begin(index, request);
                }
                Ok(())
            })?;
            if result == Turn::Again {
                turn = result;
            }
        }
        Ok(turn)
    }

    fn stop(&mut self, queues: &mut Queues, may_begin: bool) -> Result<(), Fault> {
        self.state.stops.fetch_add(1, Ordering::SeqCst);
        self.state.enter("stop");
        if may_begin {
            self.begin_waiting();
        }
        if self.state.immediate.load(Ordering::SeqCst) {
            for (index, request) in self.state.waiting.lock().unwrap().drain(..) {
                let queue = queues.get(index).expect("a request came from it");
                queue.complete([request.finish(Written::Ranges(&[]), 0)])?;
            }
        }
        for (index, request) in self.state.waiting.lock().unwrap().drain(..) {
            let queue = queues.get(index).expect("a request came from it");
            queue.put_back(request)?;
        }
        Ok(())
    }

    fn state(&self) -> Option<BackendState> {
        self.state.enter("state");
        let supported = !self.state.has_no_state.load(Ordering::SeqCst);
        supported.then_some(BackendState::Empty)
    }

    fn set_state(
        &mut self,
        _: &RegistersState,
        state: &BackendState,
    ) -> Result<(), DeviceNotRestored> {
        self.state.enter("set_state");
        assert_eq!(*state, BackendState::Empty);
        let act = self.state.on_set_state.lock().unwrap().take();
        act.into_iter().for_each(|act| act());
        Ok(())
    }

    fn reset(&mut self) {
        self.state.enter("reset");
        assert_eq!(self.state.in_flight(), 0);
        self.state.waiting.lock().unwrap().clear();
        *self.state.features.lock().unwrap() = None;
    }
}
