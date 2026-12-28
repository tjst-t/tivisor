//! Simulated devices and a simulated IOMMU, for tests without hardware.
//!
//! They implement the same traits as the real ones, where each method is one system call. So the
//! code that checks the answers is tested too. The tests can look at the order of the calls, let
//! each of them fail or wait, and give wrong answers.
//!
//! **A success here does not show that something works with the kernel or a real device.** Nobody has
//! compared the two. Where a refusal has a reason, a comment says so: "Header" means that the
//! comments in `linux/vfio.h` or `linux/iommufd.h` say it, and "Assumed" that it was decided here.
//! All numbers of errors are assumed, except for `ENOSPC` of the hot reset.
//!
//! A test ends with an error if one of its faults did not happen, or if it uses a device whose reset
//! has not returned (S-D5, S-D6). A real device could stop the thread then.
//!
//! KVM does not know these devices, so they cannot be registered there. The eventfds are real.

#![allow(dead_code, reason = "no test file uses everything")]

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Write};
use std::mem::offset_of;
use std::ops::Range;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use tivisor::vfio::calls::{Answer, DeviceCalls, IommufdCalls, Triggers};
use tivisor::vfio::uapi::{self, *};

/// How long a test waits for another thread.
const TIMEOUT: Duration = Duration::from_secs(60);

/// The distance between two regions in the descriptor. Assumed: the header promises no numbers.
const REGION_DISTANCE: u64 = 1 << 40;

/// `PCI_COMMAND` and `PCI_COMMAND_MASTER`
const COMMAND: usize = 4;
const BUS_MASTER: u8 = 1 << 2;

/// A system call with its arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    Bind,
    Info,
    RegionInfo {
        index: u32,
    },
    InterruptInfo {
        index: u32,
    },
    /// Whether each vector from `start` gets an eventfd.
    SetInterrupts {
        index: u32,
        start: u32,
        eventfds: Vec<bool>,
    },
    Reset,
    HotResetInfo,
    HotReset,
    Attach,
    Detach,
    Read {
        region: u32,
        offset: u64,
        len: usize,
    },
    Write {
        region: u32,
        offset: u64,
        data: Vec<u8>,
    },
    CreateIoas,
    /// The first and the last address of each range.
    Allow {
        ranges: Vec<(u64, u64)>,
    },
    Map {
        address: u64,
        len: u64,
    },
    Unmap {
        address: u64,
        len: u64,
    },
}

/// A [`Call`] without its arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Bind,
    Info,
    RegionInfo,
    InterruptInfo,
    SetInterrupts,
    Reset,
    HotResetInfo,
    HotReset,
    Attach,
    Detach,
    Read,
    Write,
    CreateIoas,
    Allow,
    Map,
    Unmap,
}

impl Call {
    pub fn kind(&self) -> Kind {
        match self {
            Self::Bind => Kind::Bind,
            Self::Info => Kind::Info,
            Self::RegionInfo { .. } => Kind::RegionInfo,
            Self::InterruptInfo { .. } => Kind::InterruptInfo,
            Self::SetInterrupts { .. } => Kind::SetInterrupts,
            Self::Reset => Kind::Reset,
            Self::HotResetInfo => Kind::HotResetInfo,
            Self::HotReset => Kind::HotReset,
            Self::Attach => Kind::Attach,
            Self::Detach => Kind::Detach,
            Self::Read { .. } => Kind::Read,
            Self::Write { .. } => Kind::Write,
            Self::CreateIoas => Kind::CreateIoas,
            Self::Allow { .. } => Kind::Allow,
            Self::Map { .. } => Kind::Map,
            Self::Unmap { .. } => Kind::Unmap,
        }
    }
}

/// What happens to one call instead of its normal effect.
#[derive(Debug, Clone)]
pub enum Fault {
    /// The call fails with this error, and has no effect.
    Fail(i32),
    /// The call has its effect, but fails with this error.
    FailAfter(i32),
    /// The call waits for [`MockHost::release`]. Then this fault happens, or its normal effect.
    Hold(Option<Box<Fault>>),
    /// The call has its effect, but the number in the answer is another one: the one of the device
    /// or the IOAS, the address of the memory, or how many bytes were unmapped or transferred.
    Number(u64),
    /// The answer begins with these bytes.
    Bytes(Vec<u8>),
}

/// The properties of a device.
#[derive(Debug, Clone)]
pub struct DeviceOptions {
    pub flags: u32,
    pub num_regions: u32,
    pub num_irqs: u32,
    /// Flags and size of each region, without the capabilities.
    pub regions: [(u32, u64); 9],
    /// The areas of these regions that can be mapped, in the capability for that.
    pub areas: BTreeMap<u32, Vec<(u64, u64)>>,
    /// Flags and count of each kind of interrupt.
    pub interrupts: [(u32, u32); 5],
    /// The first bytes of the configuration space.
    pub config: Vec<u8>,
    /// The command register after a reset. The header does not say what it is.
    pub command_after_reset: u16,
    /// The other devices that a hot reset affects. The number of a device is its position here
    /// plus 1.
    pub reset_with: Vec<PciDependentDevice>,
    /// Addresses that the device cannot use, with the last one.
    pub reserved: Vec<(u64, u64)>,
}

impl Default for DeviceOptions {
    /// A device with a BAR of 64 bits and MSI-X.
    fn default() -> Self {
        let access = REGION_INFO_FLAG_READ | REGION_INFO_FLAG_WRITE;
        let mut regions = [(0, 0); 9];
        regions[0] = (access | REGION_INFO_FLAG_MMAP, 0x1_0000);
        regions[PCI_CONFIG_REGION_INDEX as usize] = (access, 0x1000);
        let mut interrupts = [(0, 0); 5];
        interrupts[PCI_MSIX_IRQ_INDEX as usize] = (IRQ_INFO_EVENTFD | IRQ_INFO_NORESIZE, 4);
        interrupts[PCI_ERR_IRQ_INDEX as usize] = (IRQ_INFO_EVENTFD, 1);
        interrupts[PCI_REQ_IRQ_INDEX as usize] = (IRQ_INFO_EVENTFD, 1);
        Self {
            flags: DEVICE_FLAGS_PCI | DEVICE_FLAGS_RESET,
            num_regions: 9,
            num_irqs: 5,
            regions,
            areas: BTreeMap::new(),
            interrupts,
            config: vec![0x86, 0x80, 0x34, 0x12],
            command_after_reset: 0,
            reset_with: Vec::new(),
            reserved: Vec::new(),
        }
    }
}

#[derive(Debug)]
struct DeviceState {
    options: DeviceOptions,
    is_bound: bool,
    is_attached: bool,
    config: Vec<u8>,
    eventfds: BTreeMap<(u32, u32), OwnedFd>,
    /// The vectors that the first call for a kind has enabled, if it cannot add others later.
    fixed: BTreeMap<u32, Range<u32>>,
}

impl DeviceState {
    fn reset(&mut self) {
        self.config = self.options.config.clone();
        self.config.resize(0x1000, 0);
        let command = self.options.command_after_reset.to_le_bytes();
        self.config[COMMAND..][..2].copy_from_slice(&command);
    }
}

#[derive(Debug, Default)]
struct State {
    /// Every call, with the number of the device.
    calls: Vec<(Option<usize>, Call)>,
    /// How many calls of the kind to let pass, and what happens to the next one.
    faults: Vec<(Kind, usize, Fault)>,
    /// The calls that wait, with a number for each and that of the device.
    held: Vec<(usize, Option<usize>, Kind)>,
    /// The number for the next one that waits.
    next: usize,
    devices: Vec<DeviceState>,
    iommufd: Option<RawFd>,
    ioas: Option<u32>,
    allowed: Vec<(u64, u64)>,
    /// The length and the host address of the memory at each address.
    mapped: BTreeMap<u64, (u64, u64)>,
}

/// A host with devices and one IOMMU for them.
#[derive(Debug, Default)]
pub struct MockHost {
    state: Mutex<State>,
    changed: Condvar,
}

type Guard<'a> = MutexGuard<'a, State>;

fn error<T>(number: i32) -> io::Result<T> {
    Err(io::Error::from_raw_os_error(number))
}

impl MockHost {
    pub fn new() -> Arc<Self> {
        Arc::default()
    }

    /// Adds a device. The first one is number 0.
    pub fn add_device(self: &Arc<Self>, options: DeviceOptions) -> Arc<MockDevice> {
        let mut state = self.state();
        let mut device = DeviceState {
            options,
            is_bound: false,
            is_attached: false,
            config: Vec::new(),
            eventfds: BTreeMap::new(),
            fixed: BTreeMap::new(),
        };
        device.reset();
        state.devices.push(device);
        Arc::new(MockDevice {
            host: Arc::clone(self),
            number: state.devices.len() - 1,
        })
    }

    pub fn open_iommufd(self: &Arc<Self>) -> Arc<MockIommufd> {
        // Any file, because only its number matters.
        let file = File::open("/dev/null").unwrap();
        self.state().iommufd = Some(file.as_raw_fd());
        Arc::new(MockIommufd {
            host: Arc::clone(self),
            file,
        })
    }

    /// Changes what happens to the call of this kind after the next `passing` ones.
    pub fn add_fault(&self, kind: Kind, passing: usize, fault: Fault) {
        self.state().faults.push((kind, passing, fault));
    }

    /// Returns all calls since the last time, in the order in which they began.
    pub fn take_calls(&self) -> Vec<(Option<usize>, Call)> {
        std::mem::take(&mut self.state().calls)
    }

    /// The same without their arguments and devices.
    pub fn take_kinds(&self) -> Vec<Kind> {
        self.take_calls().iter().map(|(_, c)| c.kind()).collect()
    }

    /// Waits until a call of this kind waits because of [`Fault::Hold`].
    pub fn wait_until_held(&self, kind: Kind) {
        let is_missing = |state: &mut State| !state.held.iter().any(|held| held.2 == kind);
        let result = self
            .changed
            .wait_timeout_while(self.state(), TIMEOUT, is_missing);
        assert!(!result.unwrap().1.timed_out(), "{kind:?} was not called");
    }

    /// Lets the first call of this kind that waits continue.
    pub fn release(&self, kind: Kind) {
        let mut state = self.state();
        let found = state.held.iter().position(|held| held.2 == kind);
        state.held.remove(found.expect("no such call waits"));
        self.changed.notify_all();
    }

    /// The host address that the device would change now with DMA to this address of the guest, or
    /// nothing if the IOMMU or the device itself prevents it.
    pub fn dma_target(&self, device: usize, address: u64) -> Option<u64> {
        let state = self.state();
        let device = &state.devices[device];
        let is_master = device.config[COMMAND] & BUS_MASTER != 0;
        if !device.is_attached || !is_master {
            return None;
        }
        let (start, (len, host)) = state.mapped.range(..=address).next_back()?;
        let offset = address - start;
        (offset < *len).then(|| host + offset)
    }

    /// How many bytes are pinned.
    pub fn mapped_bytes(&self) -> u64 {
        self.state().mapped.values().map(|(len, _)| len).sum()
    }

    /// Lets the device send an interrupt. Returns whether it has an eventfd for that.
    pub fn interrupt(&self, device: usize, index: u32, vector: u32) -> bool {
        let state = self.state();
        let Some(eventfd) = state.devices[device].eventfds.get(&(index, vector)) else {
            return false;
        };
        let mut eventfd = File::from(eventfd.try_clone().unwrap());
        eventfd.write_all(&1_u64.to_ne_bytes()).unwrap();
        true
    }

    fn state(&self) -> Guard<'_> {
        // A failed assertion in another thread is reported there.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Records the call, and waits if a test wants that. Returns the fault for the rest.
    fn begin(&self, device: Option<usize>, call: Call) -> io::Result<(Guard<'_>, Option<Fault>)> {
        let kind = call.kind();
        let mut state = self.state();
        let is_reset = |held: Kind| matches!(held, Kind::Reset | Kind::HotReset);
        let mut held = state.held.iter();
        let is_in_reset = held.any(|&(_, of, held)| of == device && is_reset(held));
        assert!(!is_in_reset, "{kind:?} during a reset of the device");
        state.calls.push((device, call));
        let mut found = None;
        for (index, (of, passing, _)) in state.faults.iter_mut().enumerate() {
            if *of != kind {
                continue;
            }
            match passing {
                0 if found.is_none() => found = Some(index),
                0 => {}
                _ => *passing -= 1,
            }
        }
        let fault = found.map(|index| state.faults.remove(index).2);
        match fault {
            Some(Fault::Fail(number)) => error(number),
            Some(Fault::Hold(then)) => {
                let number = state.next;
                state.next += 1;
                state.held.push((number, device, kind));
                self.changed.notify_all();
                let is_held = |state: &mut State| state.held.iter().any(|held| held.0 == number);
                let waited = self.changed.wait_timeout_while(state, TIMEOUT, is_held);
                let (state, result) = waited.unwrap_or_else(|e| e.into_inner());
                // Otherwise, a failure of the test itself would never end.
                assert!(!result.timed_out(), "{kind:?} was not released");
                match then.map(|fault| *fault) {
                    Some(Fault::Fail(number)) => error(number),
                    then => Ok((state, then)),
                }
            }
            fault => Ok((state, fault)),
        }
    }
}

impl Drop for MockHost {
    fn drop(&mut self) {
        let faults = &self.state().faults;
        let is_right = faults.is_empty() || thread::panicking();
        assert!(is_right, "these did not happen: {faults:?}");
    }
}

/// The result of a call that has had its effect. `number` is the one of the answer.
fn finish(fault: Option<Fault>, number: Option<&mut u64>) -> io::Result<()> {
    match (fault, number) {
        (None, _) => Ok(()),
        (Some(Fault::FailAfter(errno)), _) => error(errno),
        (Some(Fault::Number(other)), Some(number)) => {
            *number = other;
            Ok(())
        }
        (Some(fault), _) => panic!("this call cannot have {fault:?}"),
    }
}

/// One device of a [`MockHost`], like a descriptor of `/dev/vfio/devices/vfioN`.
#[derive(Debug)]
pub struct MockDevice {
    host: Arc<MockHost>,
    number: usize,
}

impl Drop for MockDevice {
    fn drop(&mut self) {
        // Header: closing the last descriptor ends the binding, and so the attachment.
        let mut state = self.host.state();
        let device = &mut state.devices[self.number];
        (device.is_bound, device.is_attached) = (false, false);
    }
}

impl MockDevice {
    fn begin(&self, call: Call) -> io::Result<(Guard<'_>, Option<Fault>)> {
        let is_bind = call == Call::Bind;
        let (state, fault) = self.host.begin(Some(self.number), call)?;
        // Header: nothing else works before that. Assumed: a second time fails.
        if state.devices[self.number].is_bound == is_bind {
            return error(libc::EINVAL);
        }
        Ok((state, fault))
    }

    /// The region at an offset of the descriptor, and the offset in it.
    fn place(offset: u64) -> (u32, u64) {
        let region = (offset / REGION_DISTANCE) as u32;
        (region, offset % REGION_DISTANCE)
    }
}

/// Writes an answer like the kernel: what does not fit is missing.
fn answer_with(answer: &mut Answer, bytes: &[u8]) {
    let to = answer.bytes_mut();
    let len = to.len().min(bytes.len());
    to[..len].copy_from_slice(&bytes[..len]);
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_ne_bytes(bytes[offset..][..4].try_into().unwrap())
}

/// The answer about a region, with a capability if there are areas.
pub fn region_answer(info: RegionInfo, areas: Option<&[(u64, u64)]>) -> Vec<u8> {
    let mut rest = Vec::new();
    let mut info = info;
    if let Some(areas) = areas {
        info.flags |= REGION_INFO_FLAG_CAPS;
        info.cap_offset = size_of::<RegionInfo>() as u32;
        rest.extend(REGION_INFO_CAP_SPARSE_MMAP.to_ne_bytes());
        rest.extend(1_u16.to_ne_bytes());
        let numbers = [0, areas.len() as u32, 0];
        rest.extend(numbers.iter().flat_map(|n| n.to_ne_bytes()));
        let areas = areas.iter().flat_map(|&(offset, size)| [offset, size]);
        rest.extend(areas.flat_map(u64::to_ne_bytes));
    }
    info.argsz = (size_of::<RegionInfo>() + rest.len()) as u32;
    let fields = [info.argsz, info.flags, info.index, info.cap_offset];
    let mut bytes: Vec<u8> = fields.iter().flat_map(|n| n.to_ne_bytes()).collect();
    bytes.extend(
        [info.size, info.offset]
            .iter()
            .flat_map(|n| n.to_ne_bytes()),
    );
    bytes.extend(rest);
    bytes
}

/// The answer about a hot reset.
pub fn hot_reset_answer(flags: u32, devices: &[PciDependentDevice]) -> Vec<u8> {
    let size = size_of::<PciHotResetInfo>() + size_of_val(devices);
    let fields = [size as u32, flags, devices.len() as u32];
    let mut bytes: Vec<u8> = fields.iter().flat_map(|n| n.to_ne_bytes()).collect();
    for device in devices {
        bytes.extend(device.devid.to_ne_bytes());
        bytes.extend(device.segment.to_ne_bytes());
        bytes.extend([device.bus, device.devfn]);
    }
    bytes
}

impl DeviceCalls for MockDevice {
    fn bind(&self, iommufd: BorrowedFd, request: &mut DeviceBindIommufd) -> io::Result<()> {
        let (mut state, fault) = self.begin(Call::Bind)?;
        // Header.
        if request.flags != 0 {
            return error(libc::EINVAL);
        }
        // Assumed: it is the only one that can be open.
        if state.iommufd != Some(iommufd.as_raw_fd()) {
            return error(libc::EBADF);
        }
        state.devices[self.number].is_bound = true;
        // Header: this is more than 0.
        let mut id = self.number as u64 + 1;
        finish(fault, Some(&mut id))?;
        request.out_devid = id as u32;
        Ok(())
    }

    fn info(&self, answer: &mut DeviceInfo) -> io::Result<()> {
        let (state, fault) = self.begin(Call::Info)?;
        let options = &state.devices[self.number].options;
        *answer = DeviceInfo {
            argsz: size_of::<DeviceInfo>() as u32,
            flags: options.flags,
            num_regions: options.num_regions,
            num_irqs: options.num_irqs,
            ..DeviceInfo::default()
        };
        finish(fault, None)
    }

    fn region_info(&self, answer: &mut Answer) -> io::Result<()> {
        let index = read_u32(answer.bytes(), offset_of!(RegionInfo, index));
        let (state, fault) = self.begin(Call::RegionInfo { index })?;
        if let Some(Fault::Bytes(bytes)) = &fault {
            answer_with(answer, bytes);
            return Ok(());
        }
        let options = &state.devices[self.number].options;
        // Assumed.
        let Some(&(flags, size)) = options.regions.get(index as usize) else {
            return error(libc::EINVAL);
        };
        let info = RegionInfo {
            flags,
            index,
            size,
            offset: u64::from(index) * REGION_DISTANCE,
            ..RegionInfo::default()
        };
        let areas = options.areas.get(&index).map(Vec::as_slice);
        let mut bytes = region_answer(info, areas);
        if bytes.len() > answer.bytes().len() {
            // Header: the length says what is necessary, and there are no capabilities.
            bytes.truncate(size_of::<RegionInfo>());
            bytes[offset_of!(RegionInfo, cap_offset)..][..4].fill(0);
        }
        answer_with(answer, &bytes);
        finish(fault, None)
    }

    fn irq_info(&self, answer: &mut IrqInfo) -> io::Result<()> {
        let index = answer.index;
        let (state, fault) = self.begin(Call::InterruptInfo { index })?;
        let interrupts = &state.devices[self.number].options.interrupts;
        // Assumed.
        let Some(&(flags, count)) = interrupts.get(index as usize) else {
            return error(libc::EINVAL);
        };
        (answer.flags, answer.count) = (flags, count);
        finish(fault, None)
    }

    fn set_irqs(&self, request: &Triggers) -> io::Result<()> {
        let &Triggers {
            index,
            start,
            eventfds,
        } = request;
        let (mut state, fault) = self.begin(Call::SetInterrupts {
            index,
            start,
            eventfds: eventfds.iter().map(Option::is_some).collect(),
        })?;
        let device = &mut state.devices[self.number];
        // Assumed.
        let Some(&(flags, count)) = device.options.interrupts.get(index as usize) else {
            return error(libc::EINVAL);
        };
        // Header: without data, the whole kind is disabled.
        if eventfds.is_empty() {
            device.eventfds.retain(|&(i, _), _| i != index);
            device.fixed.remove(&index);
            return finish(fault, None);
        }
        // Assumed.
        if u64::from(start) + eventfds.len() as u64 > u64::from(count) {
            return error(libc::EINVAL);
        }
        // Header: such a kind has to be disabled before new vectors. Assumed: those of the first
        // call are the old ones.
        let vectors = start..start + eventfds.len() as u32;
        let enabled = device.fixed.entry(index).or_insert(vectors.clone());
        let is_inside = enabled.start <= vectors.start && vectors.end <= enabled.end;
        if flags & IRQ_INFO_NORESIZE != 0 && !is_inside {
            return error(libc::EINVAL);
        }
        for (vector, eventfd) in (start..).zip(eventfds) {
            match eventfd {
                Some(fd) => {
                    let fd = fd.try_clone_to_owned()?;
                    device.eventfds.insert((index, vector), fd)
                }
                None => device.eventfds.remove(&(index, vector)),
            };
        }
        finish(fault, None)
    }

    fn reset(&self) -> io::Result<()> {
        let (mut state, fault) = self.begin(Call::Reset)?;
        let device = &mut state.devices[self.number];
        // Header: the flag says whether there is one. Assumed: the bindings and the eventfds stay.
        if device.options.flags & DEVICE_FLAGS_RESET == 0 {
            return error(libc::EINVAL);
        }
        device.reset();
        finish(fault, None)
    }

    fn hot_reset_info(&self, answer: &mut Answer) -> io::Result<()> {
        let (state, fault) = self.begin(Call::HotResetInfo)?;
        if let Some(Fault::Bytes(bytes)) = &fault {
            answer_with(answer, bytes);
            return Ok(());
        }
        let own = PciDependentDevice {
            devid: self.number as u32 + 1,
            devfn: (self.number as u8) << 3,
            ..PciDependentDevice::default()
        };
        let others = &state.devices[self.number].options.reset_with;
        let devices: Vec<_> = std::iter::once(&own).chain(others).copied().collect();
        // Header, for both flags.
        let is_owned = devices.iter().all(|d| d.devid != PCI_DEVID_NOT_OWNED);
        let flags = match is_owned {
            true => PCI_HOT_RESET_FLAG_DEV_ID | PCI_HOT_RESET_FLAG_DEV_ID_OWNED,
            false => PCI_HOT_RESET_FLAG_DEV_ID,
        };
        let bytes = hot_reset_answer(flags, &devices);
        // Header.
        if bytes.len() > answer.bytes().len() {
            return error(libc::ENOSPC);
        }
        answer_with(answer, &bytes);
        finish(fault, None)
    }

    fn hot_reset(&self, request: &PciHotReset) -> io::Result<()> {
        let (mut state, fault) = self.begin(Call::HotReset)?;
        let others = &state.devices[self.number].options.reset_with;
        let others: Vec<u32> = others.iter().map(|d| d.devid).collect();
        // Header: no descriptors of groups, and only if all devices are owned.
        if request.count != 0 || others.contains(&PCI_DEVID_NOT_OWNED) {
            return error(libc::EINVAL);
        }
        state.devices[self.number].reset();
        for number in others.iter().filter(|&&number| number > 0) {
            state.devices[*number as usize - 1].reset();
        }
        finish(fault, None)
    }

    fn attach(&self, request: &mut DeviceAttachIommufdPt) -> io::Result<()> {
        let (mut state, fault) = self.begin(Call::Attach)?;
        // Header.
        if request.flags != 0 {
            return error(libc::EINVAL);
        }
        // Assumed.
        if state.ioas != Some(request.pt_id) {
            return error(libc::ENOENT);
        }
        // Header: a device cannot narrow what is allowed. Assumed: nor what is mapped.
        let reserved = &state.devices[self.number].options.reserved;
        let mapped = state
            .mapped
            .iter()
            .map(|(&start, &(len, _))| (start, start + (len - 1)));
        let mut used = state.allowed.iter().copied().chain(mapped);
        if used.any(|range| reserved.iter().any(|&other| overlap(range, other))) {
            return error(libc::EADDRINUSE);
        }
        state.devices[self.number].is_attached = true;
        finish(fault, None)
    }

    fn detach(&self, request: &DeviceDetachIommufdPt) -> io::Result<()> {
        let (mut state, fault) = self.begin(Call::Detach)?;
        // Header.
        if request.flags != 0 {
            return error(libc::EINVAL);
        }
        // Header: the kernel blocks DMA then. Assumed: this also works if it is not attached.
        state.devices[self.number].is_attached = false;
        finish(fault, None)
    }

    fn read(&self, offset: u64, to: &mut [u8]) -> io::Result<usize> {
        let (region, offset) = Self::place(offset);
        let len = to.len();
        let (state, fault) = self.begin(Call::Read {
            region,
            offset,
            len,
        })?;
        let device = &state.devices[self.number];
        // Assumed: the BARs contain zeros, and nothing outside of a region can be read.
        let size = device
            .options
            .regions
            .get(region as usize)
            .map_or(0, |r| r.1);
        if offset + len as u64 > size {
            return error(libc::EINVAL);
        }
        to.fill(0);
        if region == PCI_CONFIG_REGION_INDEX {
            to.copy_from_slice(&device.config[offset as usize..][..len]);
        }
        let mut count = len as u64;
        finish(fault, Some(&mut count))?;
        Ok(count as usize)
    }

    fn write(&self, offset: u64, from: &[u8]) -> io::Result<usize> {
        let (region, offset) = Self::place(offset);
        let (mut state, fault) = self.begin(Call::Write {
            region,
            offset,
            data: from.to_vec(),
        })?;
        let device = &mut state.devices[self.number];
        // Assumed: as for reading. Every bit of the configuration space can be changed.
        let size = device
            .options
            .regions
            .get(region as usize)
            .map_or(0, |r| r.1);
        if offset + from.len() as u64 > size {
            return error(libc::EINVAL);
        }
        if region == PCI_CONFIG_REGION_INDEX {
            device.config[offset as usize..][..from.len()].copy_from_slice(from);
        }
        let mut count = from.len() as u64;
        finish(fault, Some(&mut count))?;
        Ok(count as usize)
    }
}

/// Whether two ranges, each with its last address, have a common one.
fn overlap(one: (u64, u64), other: (u64, u64)) -> bool {
    one.0 <= other.1 && other.0 <= one.1
}

/// The IOMMU of a [`MockHost`], like a descriptor of `/dev/iommu`.
#[derive(Debug)]
pub struct MockIommufd {
    host: Arc<MockHost>,
    file: File,
}

impl IommufdCalls for MockIommufd {
    fn descriptor(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }

    fn create_ioas(&self, request: &mut IoasAlloc) -> io::Result<()> {
        const NUMBER: u32 = 7;
        let (mut state, fault) = self.host.begin(None, Call::CreateIoas)?;
        // Header. Assumed: TiVisor needs only one (D-49).
        if request.flags != 0 || state.ioas.is_some() {
            return error(libc::EINVAL);
        }
        state.ioas = Some(NUMBER);
        let mut number = NUMBER.into();
        finish(fault, Some(&mut number))?;
        request.out_ioas_id = number as u32;
        Ok(())
    }

    fn allow_iovas(&self, ioas: u32, ranges: &[IovaRange]) -> io::Result<()> {
        let ranges: Vec<_> = ranges.iter().map(|r| (r.start, r.last)).collect();
        let call = Call::Allow {
            ranges: ranges.clone(),
        };
        let (mut state, fault) = self.host.begin(None, call)?;
        // Assumed.
        if state.ioas != Some(ioas) {
            return error(libc::ENOENT);
        }
        // Header: this fails if an attached device cannot use all of them.
        let attached = state.devices.iter().filter(|d| d.is_attached);
        let mut reserved = attached.flat_map(|d| &d.options.reserved);
        if reserved.any(|&other| ranges.iter().any(|&range| overlap(range, other))) {
            return error(libc::EADDRINUSE);
        }
        // Header: this replaces the old list.
        state.allowed = ranges;
        finish(fault, None)
    }

    unsafe fn map(&self, request: &mut IoasMap) -> io::Result<()> {
        let IoasMap {
            iova: address,
            length: len,
            ..
        } = *request;
        let (mut state, fault) = self.host.begin(None, Call::Map { address, len })?;
        let flags = IOAS_MAP_FIXED_IOVA | uapi::IOAS_MAP_READABLE | IOAS_MAP_WRITEABLE;
        // Assumed: only what TiVisor needs. Pages are the smallest unit of an IOMMU.
        let is_aligned = [address, len, request.user_va]
            .iter()
            .all(|n| n % 0x1000 == 0);
        let last = len.checked_sub(1).and_then(|n| address.checked_add(n));
        let (Some(last), true, true) = (last, is_aligned, request.flags == flags) else {
            return error(libc::EINVAL);
        };
        // Assumed.
        if state.ioas != Some(request.ioas_id) {
            return error(libc::ENOENT);
        }
        // Header: the range must not be in use, and an attached device must be able to use it.
        let mut mapped = state
            .mapped
            .iter()
            .map(|(&start, &(len, _))| (start, start + (len - 1)));
        let attached = state.devices.iter().filter(|d| d.is_attached);
        let mut reserved = attached.flat_map(|d| &d.options.reserved);
        if mapped.any(|other| overlap((address, last), other))
            || reserved.any(|&other| overlap((address, last), other))
        {
            return error(libc::EADDRINUSE);
        }
        state.mapped.insert(address, (len, request.user_va));
        finish(fault, Some(&mut request.iova))
    }

    fn unmap(&self, request: &mut IoasUnmap) -> io::Result<()> {
        let IoasUnmap {
            iova: address,
            length: len,
            ..
        } = *request;
        let (mut state, fault) = self.host.begin(None, Call::Unmap { address, len })?;
        let last = len.checked_sub(1).and_then(|n| address.checked_add(n));
        // Assumed.
        let (Some(last), true) = (last, state.ioas == Some(request.ioas_id)) else {
            return error(libc::EINVAL);
        };
        // Header: the whole length means everything.
        let range = (address, if len == u64::MAX { u64::MAX } else { last });
        let mut inside = Vec::new();
        for (&start, &(len, _)) in &state.mapped {
            let mapping = (start, start + (len - 1));
            if !overlap(range, mapping) {
                continue;
            }
            // Header: a mapping cannot be divided.
            if mapping.0 < range.0 || mapping.1 > range.1 {
                return error(libc::ENOENT);
            }
            inside.push((start, len));
        }
        // Assumed.
        if inside.is_empty() {
            return error(libc::ENOENT);
        }
        // Header: the answer is the number of bytes.
        request.length = inside.iter().map(|(_, len)| len).sum();
        for (start, _) in inside {
            state.mapped.remove(&start);
        }
        finish(fault, Some(&mut request.length))
    }
}
