//! Restores saved VMs (S-L2, D-6): in another process, and with a mistake for each step.
//!
//! `cargo test` runs a short version. To run the long ones:
//!
//! ```text
//! cargo test --release --test restore -- --ignored --nocapture
//! ```

use std::cell::Cell;
use std::error::Error;
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tivisor::address_map::RegionKind;
use tivisor::bus::ConfigChange;
use tivisor::clock::{ClockError, ClockState, GuestTime};
use tivisor::config_space::Decoding;
use tivisor::control::{ControlEnd, Event};
use tivisor::host::Host;
use tivisor::linux::Kernel;
use tivisor::machine::{BootSource, Config, DeviceError, End, Machine, MachineError, SavedVm};
use tivisor::pci::{
    FailureReporter, IoCompletion, PciFunction, PciNotRestored, PciRoot, PciSlot, Saveable,
    SlowOperations, StopCompletion,
};
use tivisor::range_map::AddressRange;
use tivisor::restore::{CommittedVm, PreparedVm, RestoreConfig, RunningVm, VmNotRestored};
use tivisor::save::SaveFiles;
use tivisor::saved::{Contents, CpuidEntry, SavedId, SavedState};
use tivisor::topology::Topology;
use tivisor::vcpu_state::{LapicState, Msr, RestoreError, StateError, VcpuState};
use tivisor::vcpu_threads::VcpuThreads;
use tivisor::virtio::VirtioPci;
use tivisor::vm::{CpuidMismatch, RamAllocation, Vm, VmError};
use tivisor::vmgenid::OnRestore;

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/busy_linux.rs"]
mod busy_linux;
#[path = "common/linux_events.rs"]
mod linux_events;
#[path = "common/remote.rs"]
mod remote;
#[path = "common/stuck.rs"]
mod stuck;
#[path = "common/wait.rs"]
mod wait;
use busy_linux::{Files, Guest, SLOT, add_rng, assert_no_problems, text, wait_for_all_cpus};
use remote::{Output, TIMEOUT};

/// More than any VM here has.
/// The place of the device, and another one.
const PCI_SLOT: PciSlot = PciSlot::on_bus_0(SLOT);
const OTHER_SLOT: PciSlot = PciSlot::on_bus_0(2);

const MAX_RAM: u64 = 1 << 30;
const SMALL_RAM: u64 = 32 << 20;
/// The page of kvmclock.
const CLOCK_PAGE: u64 = 0x8000;

// Starts kvmclock, and allows the device to use its BAR and the RAM. Then it counts, and sends the
// low byte of each number to the serial port.
machine_code!(
    counts,
    "mov ecx, 0x4b564d01",
    "mov eax, 0x8001",
    "xor edx, edx",
    "wrmsr",
    "mov edx, 0xcf8",
    "mov eax, 0x80001804", // the command register in slot 3
    "out dx, eax",
    "mov edx, 0xcfc",
    "mov eax, 6",
    "out dx, eax",
    "1: inc dword ptr [0x9000]",
    "mov eax, [0x9000]",
    "mov edx, 0x3f8",
    "out dx, al",
    "mov ecx, 1000",
    "2: pause",
    "dec ecx",
    "jnz 2b",
    "jmp 1b",
);

fn host() -> Host {
    Host::open().expect("these tests need a host that passes `tivisor check`")
}

fn output_of(output: &Output) -> Vec<u8> {
    output.0.lock().unwrap().clone()
}

/// Returns when the guest has sent this much.
fn wait_for_output(output: &Output, len: usize) {
    let start = Instant::now();
    while output.0.lock().unwrap().len() < len {
        assert!(start.elapsed() < TIMEOUT, "the guest does not run");
        thread::sleep(Duration::from_millis(1));
    }
}

/// Fails if the guest has missed or repeated an instruction. The first number is `next`. Returns the
/// number after the last one.
fn check_numbers(output: &[u8], next: u8) -> u8 {
    output.iter().fold(next, |expected, &found| {
        assert_eq!(found, expected);
        expected.wrapping_add(1)
    })
}

/// Saves a small guest while it counts. Returns the next number too.
fn save_small(vcpus: u32, files: &Files) -> (SavedState, u8) {
    let output = Output::default();
    let topology = Topology::one_package(vcpus);
    let boot = BootSource::Kernel(Kernel::new(boot::bzimage(counts())));
    let mut config = Config::new(topology, SMALL_RAM, boot, Duration::ZERO);
    config.serial = Box::new(output.clone());
    config.add_devices = Box::new(|vm, root, _| add_rng(vm, root));
    let mut machine = Machine::new(host(), config).unwrap();
    let handle = machine.handle();
    let thread = thread::spawn(move || machine.run());
    wait_for_output(&output, 300);
    let borrowed = SaveFiles {
        state: &files.state,
        ram: &files.ram,
    };
    handle.save(&borrowed, TIMEOUT, &|| false).unwrap();
    let next = check_numbers(&output_of(&output), 1);
    assert!(handle.end());
    assert_eq!(wait::join(thread, TIMEOUT).unwrap(), End::Requested);
    (read_state(&files.state), next)
}

fn read_state(file: &File) -> SavedState {
    let mut data = vec![0; file.metadata().unwrap().len() as usize];
    file.read_exact_at(&mut data, 0).unwrap();
    SavedState::read_from(&data[..]).unwrap()
}

fn prepare(state: SavedState, ram: &File, output: &Output) -> Result<PreparedVm, VmNotRestored> {
    let config = RestoreConfig {
        variables: None,
        ram,
        ram_allocation: RamAllocation::OnDemand,
        max_ram: MAX_RAM,
        generation_id: OnRestore::New,
        time: GuestTime::Saved,
        serial: Box::new(output.clone()),
        add_devices: &mut |vm, root, _| add_rng(vm, root),
    };
    PreparedVm::new(&host(), state, config, &|| false)
}

/// A restored VM with a control thread.
struct Running {
    vcpus: VcpuThreads,
    vm: Arc<Vm>,
    events: Receiver<Event>,
    control: JoinHandle<ControlEnd>,
}

impl Running {
    fn new(vm: RunningVm) -> Self {
        let (sender, events) = channel();
        let mut control = vm.control;
        control.on_event(move |event| {
            let _ = sender.send(event);
        });
        Self {
            vcpus: vm.vcpus,
            vm: vm.vm,
            events,
            control: thread::spawn(move || control.run()),
        }
    }

    /// Returns the events until now.
    fn end(self) -> Vec<Event> {
        let ended = self.vcpus.end(TIMEOUT).unwrap();
        assert!(ended.failures.is_empty(), "{:?}", ended.failures);
        assert_eq!(wait::join(self.control, TIMEOUT), ControlEnd::Unused);
        self.events.try_iter().collect()
    }
}

/// The place of the files for [`in_another_process`], and what the VM is.
const DIRECTORY: &str = "TIVISOR_TEST_RESTORE_DIRECTORY";
const NEXT_NUMBER: &str = "TIVISOR_TEST_RESTORE_NEXT_NUMBER";

/// Restores the VM in these files in a new process. `next` is for the small guest.
fn restore_elsewhere(files: &Files, next: Option<u8>) {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "in_another_process", "--ignored", "--nocapture"]);
    command.env(DIRECTORY, files.directory.as_ref().unwrap());
    if let Some(next) = next {
        command.env(NEXT_NUMBER, next.to_string());
    }
    let output = command.output().unwrap();
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let (out, err) = (text(&output.stdout), text(&output.stderr));
    assert!(output.status.success(), "{out}\n{err}");
    // The other process has really done something.
    assert!(out.contains("restored and ended"), "{out}\n{err}");
}

/// The new process of [`restore_elsewhere`].
#[test]
#[ignore = "only for other tests"]
fn in_another_process() {
    let Some(directory) = std::env::var_os(DIRECTORY) else {
        return;
    };
    let open = |name| File::open(Path::new(&directory).join(name)).unwrap();
    let (state, ram) = (read_state(&open("state")), open("ram"));
    let output = Output::default();
    let vm = prepare(state, &ram, &output).unwrap();
    let vm = Running::new(vm.commit().unwrap().start().unwrap());
    if let Ok(next) = std::env::var(NEXT_NUMBER) {
        wait_for_output(&output, 300);
        let events = vm.end();
        assert_eq!(events, []);
        check_numbers(&output_of(&output), next.parse().unwrap());
    } else {
        // Long enough for Linux to complain about its clocks.
        let start = Instant::now();
        let mut rounds = 0;
        while rounds < 5 || start.elapsed() < Duration::from_secs(3) {
            let before = output.0.lock().unwrap().len();
            wait_for_all_cpus(&output, before, || "after a restore".into());
            rounds += 1;
        }
        let events = vm.end();
        let is_other = |event: &Event| !matches!(event, Event::ClockNotShared(_));
        assert!(!events.iter().any(is_other), "{events:?}");
        // The first line can be the end of one that began before.
        assert_no_problems(&text(&output, 0));
    }
    println!("restored and ended");
}

#[test]
fn a_small_guest_continues_in_another_process() {
    let files = Files::on_disk();
    let (_, next) = save_small(1, &files);
    // The files stay as they are.
    restore_elsewhere(&files, Some(next));
    restore_elsewhere(&files, Some(next));
}

fn linux_continues(rounds: u32) {
    for _ in 0..rounds {
        let files = Files::on_disk();
        save_linux(&files);
        restore_elsewhere(&files, None);
    }
}

fn save_linux(files: &Files) -> SavedState {
    let guest = Guest::new(256 << 20, false);
    let borrowed = SaveFiles {
        state: &files.state,
        ram: &files.ram,
    };
    guest.handle.save(&borrowed, TIMEOUT, &|| false).unwrap();
    assert!(guest.handle.end());
    assert_eq!(wait::join(guest.thread, TIMEOUT).unwrap(), End::Requested);
    read_state(&files.state)
}

#[test]
fn linux_continues_in_another_process() {
    linux_continues(1);
}

#[test]
#[ignore = "takes minutes"]
fn linux_continues_in_another_process_long() {
    linux_continues(50);
}

/// The areas that KVM may write when an MSR is set or the vCPU runs. Linux uses all of them.
fn kvm_areas(vcpu: &VcpuState) -> Vec<AddressRange> {
    let area = |msr: &Msr| {
        let (mask, len) = match msr.index {
            // The clock of KVM.
            0x4b56_4d01 => (!0b11, 32),
            // Asynchronous page faults, steal time.
            0x4b56_4d02 | 0x4b56_4d03 => (!0b11_1111, 64),
            // EOIs without an exit.
            0x4b56_4d04 => (!0b11, 4),
            _ => return None,
        };
        (msr.value & 1 != 0).then(|| AddressRange::new(msr.value & mask, len).unwrap())
    };
    vcpu.msrs.iter().filter_map(area).collect()
}

/// Fails if a VM has another state than the saved one, except for the time since then.
fn assert_same_state(saved: &Contents, now: &Contents, time: Duration) {
    // Names all fields, so that none can be forgotten.
    let Contents {
        saved_by,
        configuration,
        vcpus,
        clocks,
        ioapic,
        rtc,
        power,
        serial,
        pci,
        firmware,
        variables,
    } = now;
    assert_eq!(*saved_by, saved.saved_by);
    assert_eq!(*configuration, saved.configuration);
    assert_eq!(*ioapic, saved.ioapic);
    assert_eq!(*power, saved.power);
    assert_eq!(*serial, saved.serial);
    assert_eq!(*pci, saved.pci);
    assert_eq!(*firmware, saved.firmware);
    assert_eq!(*variables, saved.variables);
    let mut rtc = rtc.clone();
    assert!(rtc.host_time >= saved.rtc.host_time);
    rtc.host_time = saved.rtc.host_time;
    assert_eq!(rtc, saved.rtc);
    assert_clocks_went_on(&saved.clocks, clocks, time);
    assert_eq!(vcpus.len(), saved.vcpus.len());
    for ((now, saved), tsc) in vcpus.iter().zip(&saved.vcpus).zip(&clocks.tsc) {
        let mut now = now.clone();
        // The timer goes on too, and its interrupt can have come.
        let timer = saved.lapic.timer();
        let mut bytes = *now.lapic.as_bytes();
        let request =
            0x200 + usize::from(timer.vector / 32) * 0x10 + usize::from(timer.vector / 8 % 4);
        let bit = 1 << (timer.vector % 8);
        if bytes[request] & bit != 0 && saved.lapic.as_bytes()[request] & bit == 0 {
            assert!(!timer.masked);
            // Either it was due, or the saved state does not tell whether the guest had it.
            assert!(saved.tsc_deadline <= *tsc);
            bytes[request] &= !bit;
            now.lapic = LapicState::from_bytes(bytes);
            now.tsc_deadline = saved.tsc_deadline;
        }
        // The restore adds an interrupt of the timer with a deadline in the past, which KVM may
        // not have noticed yet.
        if (saved.tsc_deadline, now.tsc_deadline) == (0, 1) {
            now.tsc_deadline = 0;
        }
        now.lapic.set_timer_remaining(timer.remaining);
        assert!(now == *saved, "{now:#x?}\n{saved:#x?}");
    }
}

/// `time` is an upper limit for the time since the clocks were restored.
fn assert_clocks_went_on(saved: &ClockState, now: &ClockState, time: Duration) {
    // The error of reading the clocks twice.
    let limit = time.as_nanos() as f64 * 1.001 + 100_000.0;
    let check = |what: &str, passed: f64| {
        assert!(
            (-100_000.0..limit).contains(&passed),
            "{what}: {passed}, {limit}"
        );
    };
    check("kvmclock", now.kvmclock as f64 - saved.kvmclock as f64);
    check("PM timer", now.pm_timer as f64 - saved.pm_timer as f64);
    for (now, before) in now.tsc.iter().zip(&saved.tsc) {
        let cycles = now.wrapping_sub(*before).cast_signed();
        check("TSC", cycles as f64 * 1e6 / f64::from(saved.tsc_khz));
    }
    assert_eq!(now.tsc_khz, saved.tsc_khz);
}

/// Restores a VM up to the point where it could start, with a pause before the clocks are set.
/// Everything is the same then.
fn check_committed(state: &SavedState, ram: &File, pause: Duration) {
    let output = Output::default();
    let before = Mutex::new(Vec::new());
    let ranges = state.contents.configuration.addresses.regions();
    let ranges: Vec<_> = ranges
        .filter(|r| matches!(r.kind, RegionKind::Ram | RegionKind::LegacyRam))
        .map(|r| r.range)
        .collect();
    let read = |vm: &Vm| -> Vec<Vec<u8>> {
        let read = |range: &AddressRange| {
            let mut data = vec![0; range.len() as usize];
            vm.read_ram(range.start(), &mut data).unwrap();
            data
        };
        ranges.iter().map(read).collect()
    };
    let config = RestoreConfig {
        variables: None,
        ram,
        ram_allocation: RamAllocation::OnDemand,
        max_ram: MAX_RAM,
        generation_id: OnRestore::New,
        time: GuestTime::Saved,
        serial: Box::new(output.clone()),
        add_devices: &mut |vm, root, _| {
            // The content of the file, before anything else could change it.
            *before.lock().unwrap() = read(vm);
            add_rng(vm, root)
        },
    };
    let vm = PreparedVm::new(&host(), state.clone(), config, &|| false).unwrap();
    thread::sleep(pause);
    let start = Instant::now();
    let vm = vm.commit().unwrap();
    let now = vm.contents().unwrap();
    assert_same_state(&state.contents, &now, start.elapsed());

    let areas: Vec<_> = state.contents.vcpus.iter().flat_map(kvm_areas).collect();
    let is_known = |address: u64| {
        areas
            .iter()
            .any(|a| (a.start()..a.end()).contains(&address))
    };
    let after = read(vm.vm());
    for ((range, before), after) in ranges.iter().zip(&*before.lock().unwrap()).zip(&after) {
        if before == after {
            continue;
        }
        let bytes = (range.start()..).zip(before.iter().zip(after));
        for (address, _) in bytes.filter(|(_, (before, after))| before != after) {
            assert!(
                is_known(address),
                "{address:#x} has changed, but not {areas:#x?}"
            );
        }
    }
    assert_eq!(output_of(&output), []);
}

#[test]
fn everything_is_the_same_before_the_start() {
    let files = Files::in_memory();
    let (state, _) = save_small(2, &files);
    check_committed(&state, &files.ram, Duration::ZERO);
    check_committed(&state, &files.ram, Duration::from_secs(2));
    let mut state = save_linux(&files);
    check_committed(&state, &files.ram, Duration::ZERO);

    // Only in this mode, the guest cannot change its ID.
    const X2APIC: u64 = 1 << 10;
    let vcpu = &mut state.contents.vcpus[1];
    if vcpu.special.apic_base & X2APIC == 0 {
        println!("NOT TESTED, Linux does not use x2APIC mode here");
        return;
    }
    let mut lapic = *vcpu.lapic.as_bytes();
    lapic[0x20] ^= 1;
    vcpu.lapic = LapicState::from_bytes(lapic);
    let vm = prepare(state, &files.ram, &Output::default()).unwrap();
    let error = vm.commit().unwrap_err();
    let is_expected = matches!(
        error,
        VmNotRestored::Vcpus(RestoreError::Vcpu {
            id: 1,
            error: StateError::Kvm { .. }
        })
    );
    assert!(is_expected, "{error}");
}

#[test]
#[ignore = "waits for a minute"]
fn a_minute_before_the_clocks_are_set_does_not_count_long() {
    let files = Files::in_memory();
    let state = save_linux(&files);
    check_committed(&state, &files.ram, Duration::from_secs(60));
}

/// A guest that has seen fewer features than this host has.
#[test]
fn a_guest_can_have_fewer_features() {
    let files = Files::in_memory();
    let (mut state, next) = save_small(1, &files);
    let cpuid = &mut state.contents.configuration.vcpus[0].cpuid;
    let mut cleared = 0;
    // No MSR and no register belongs to these.
    let mut clear = |leaf, index, register: fn(&mut CpuidEntry) -> &mut u32, bits: u32| {
        let mut entries = cpuid.iter_mut();
        if let Some(entry) = entries.find(|e| (e.function, e.index) == (leaf, index)) {
            cleared += (*register(entry) & bits).count_ones();
            *register(entry) &= !bits;
        }
    };
    // AES, RDRAND. RDSEED, ADX, SHA. GFNI, VAES.
    clear(0x1, 0, |e| &mut e.ecx, 1 << 25 | 1 << 30);
    clear(0x7, 0, |e| &mut e.ebx, 1 << 18 | 1 << 19 | 1 << 29);
    clear(0x7, 0, |e| &mut e.ecx, 1 << 8 | 1 << 9);
    assert!(cleared >= 2, "NOT TESTED");
    // The same after another trip through a file.
    let state = SavedState::from_bytes(&state.to_bytes().unwrap()).unwrap();
    check_committed(&state, &files.ram, Duration::ZERO);
    let output = Output::default();
    let vm = prepare(state, &files.ram, &output).unwrap();
    let vm = Running::new(vm.commit().unwrap().start().unwrap());
    wait_for_output(&output, 10);
    vm.end();
    check_numbers(&output_of(&output), next);
}

/// Linux would otherwise report a CPU that hangs (S-T4).
#[test]
fn the_guest_learns_that_it_was_stopped() {
    let files = Files::in_memory();
    let (state, _) = save_small(1, &files);
    let output = Output::default();
    let vm = prepare(state, &files.ram, &output).unwrap();
    let vm = Running::new(vm.commit().unwrap().start().unwrap());
    let start = Instant::now();
    loop {
        // The byte with the flags, of which bit 1 says it.
        let mut flags = [0];
        vm.vm.read_ram(CLOCK_PAGE + 29, &mut flags).unwrap();
        if flags[0] & 0b10 != 0 {
            break;
        }
        assert!(start.elapsed() < TIMEOUT, "the guest was not told");
        thread::sleep(Duration::from_millis(1));
    }
    vm.end();
}

/// KVM tells it only when the vCPUs run.
#[test]
fn different_clocks_are_reported_after_the_start() {
    let files = Files::in_memory();
    let (mut state, _) = save_small(2, &files);
    state.contents.clocks.tsc[1] += 1_000_000_000;
    let vm = prepare(state, &files.ram, &Output::default()).unwrap();
    let vm = vm.commit().unwrap().start().unwrap();
    assert!(!vm.restored.clock.is_common());
    let vm = Running::new(vm);
    match vm.events.recv_timeout(TIMEOUT) {
        Ok(Event::ClockNotShared(status)) => assert!(!status.same_tsc_offset),
        event => panic!("{event:?}"),
    }
    assert_eq!(vm.end(), []);
}

#[test]
fn one_clock_stays_one_clock() {
    let files = Files::in_memory();
    let (state, _) = save_small(2, &files);
    let vm = prepare(state, &files.ram, &Output::default()).unwrap();
    let vm = vm.commit().unwrap().start().unwrap();
    if !vm.restored.clock.is_common() {
        println!("NOT TESTED, this host has no common clock");
        return;
    }
    let vm = Running::new(vm);
    // The check comes after a second.
    let event = vm.events.recv_timeout(Duration::from_secs(2));
    assert!(event.is_err(), "{event:?}");
    assert_eq!(vm.end(), []);
}

#[test]
fn msrs_that_were_not_saved_are_reported() {
    let files = Files::in_memory();
    let (state, next) = save_small(1, &files);
    let id = state.id;
    let msrs = state.contents.vcpus[0].msrs.len();
    let mut tested = 0;
    // Most of them have to be there.
    for index in 0..msrs {
        let mut state = state.clone();
        let msr = state.contents.vcpus[0].msrs.remove(index).index;
        let output = Output::default();
        let vm = match prepare(state, &files.ram, &output) {
            Ok(vm) => vm.commit().unwrap().start().unwrap(),
            Err(VmNotRestored::Vcpus(RestoreError::Vcpu {
                error: StateError::MissingMsr(missing),
                ..
            })) => {
                assert_eq!(missing, msr);
                continue;
            }
            Err(e) => panic!("{e}"),
        };
        let msrs = vec![(0, msr)];
        assert_eq!(vm.restored.missing_msrs, msrs);
        assert_eq!(vm.restored.id, id);
        let vm = Running::new(vm);
        wait_for_output(&output, 1);
        let events = vm.end();
        assert!(events.contains(&Event::MsrsNotSaved { msrs }), "{events:?}");
        check_numbers(&output_of(&output), next);
        tested += 1;
        if tested == 3 {
            return;
        }
    }
    println!("only {tested} of the {msrs} MSRs of this host can be missing");
}

/// Whether KVM lists an MSR depends on the version of the kernel. These have only 0 on a CPU of
/// Intel, and no guest of TiVisor can use them.
fn unusable_msrs() -> impl Iterator<Item = u32> {
    let msrs = (0x1db..=0x1de).chain([0x3f1, 0x600]);
    msrs.chain(0xc001_0000..=0xc001_0007).chain([0xc001_0117])
}

#[test]
fn msrs_that_no_guest_can_use_need_not_exist_here() {
    let files = Files::in_memory();
    let (mut state, next) = save_small(2, &files);
    let is_intel = leaf(&mut state, 0).ebx == u32::from_le_bytes(*b"Genu");
    // In the order of the event. All are in the state then, and this host lacks some.
    let mut left_out = Vec::new();
    for vcpu in &mut state.contents.vcpus {
        for index in unusable_msrs() {
            if !vcpu.msrs.iter().any(|msr| msr.index == index) {
                vcpu.msrs.push(Msr { index, value: 0 });
                left_out.push((vcpu.id, index));
            }
        }
    }
    println!("this host lacks {left_out:x?}");
    let Some(&first) = left_out.first() else {
        println!("NOT TESTED, this host has all of them");
        return;
    };
    let output = Output::default();
    let prepared = prepare(state.clone(), &files.ram, &output);
    if is_intel {
        let vm = prepared.unwrap().commit().unwrap().start().unwrap();
        assert_eq!(vm.restored.msrs_left_out, left_out);
        assert_eq!(vm.restored.missing_msrs, []);
        let vm = Running::new(vm);
        wait_for_output(&output, 10);
        let mut events = vm.end();
        events.retain(|event| matches!(event, Event::MsrsLeftOut { .. }));
        assert_eq!(events, [Event::MsrsLeftOut { msrs: left_out }]);
        check_numbers(&output_of(&output), next);
    } else {
        // Guests can use some of them on CPUs of AMD.
        assert_unknown_msr(prepared, first);
    }
    *msr(&mut state, first.1) = 1;
    let output = Output::default();
    assert_unknown_msr(prepare(state, &files.ram, &output), first);
    assert_eq!(output_of(&output), []);
}

/// `msr` is the ID of the vCPU and the number of the MSR.
fn assert_unknown_msr(result: Result<PreparedVm, VmNotRestored>, msr: (u32, u32)) {
    match result {
        Err(VmNotRestored::Vcpus(RestoreError::Vcpu {
            id,
            error: StateError::UnknownMsr(unknown),
        })) => assert_eq!((id, unknown), msr),
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("no error"),
    }
}

/// Only one vCPU has the MSR in the state. The other one must not hide a mistake, and must not be
/// in the event.
#[test]
fn one_vcpu_can_have_an_msr_that_no_guest_can_use() {
    let files = Files::in_memory();
    let (mut state, next) = save_small(2, &files);
    if leaf(&mut state, 0).ebx != u32::from_le_bytes(*b"Genu") {
        println!("NOT TESTED, guests can use these MSRs on this CPU");
        return;
    }
    let known = &state.contents.vcpus[0].msrs;
    let lacks = |index: &u32| known.iter().all(|msr| msr.index != *index);
    let Some(index) = unusable_msrs().find(lacks) else {
        println!("NOT TESTED, this host has all of them");
        return;
    };
    for holder in 0..2 {
        let mut state = state.clone();
        let vcpu = &mut state.contents.vcpus[holder];
        vcpu.msrs.push(Msr { index, value: 0 });
        let id = vcpu.id;

        let mut changed = state.clone();
        let msrs = &mut changed.contents.vcpus[holder].msrs;
        msrs.last_mut().unwrap().value = 1;
        let output = Output::default();
        assert_unknown_msr(prepare(changed, &files.ram, &output), (id, index));

        let mut repeated = state.clone();
        let msrs = &mut repeated.contents.vcpus[holder].msrs;
        msrs.push(Msr { index, value: 0 });
        match prepare(repeated, &files.ram, &output) {
            Err(VmNotRestored::Vcpus(RestoreError::Vcpu {
                id: found,
                error: StateError::RepeatedMsr(twice),
            })) => assert_eq!((found, twice), (id, index)),
            Err(e) => panic!("{e}"),
            Ok(_) => panic!("no error"),
        }

        let vm = prepare(state, &files.ram, &output).unwrap();
        let vm = vm.commit().unwrap().start().unwrap();
        let left_out = vec![(id, index)];
        assert_eq!(vm.restored.msrs_left_out, left_out);
        assert_eq!(vm.restored.missing_msrs, []);
        let vm = Running::new(vm);
        wait_for_output(&output, 10);
        let mut events = vm.end();
        events.retain(|event| matches!(event, Event::MsrsLeftOut { .. }));
        assert_eq!(events, [Event::MsrsLeftOut { msrs: left_out }]);
        check_numbers(&output_of(&output), next);
    }
}

/// The deadline of the second vCPU was over before the save, and nobody knows whether the guest got
/// its interrupt (TIME-07d).
#[test]
fn the_vcpus_that_get_an_interrupt_of_their_timer_are_reported() {
    const TSC_DEADLINE_MODE: u32 = 2 << 17;
    let files = Files::in_memory();
    let (mut state, _) = save_small(2, &files);
    let vcpu = &mut state.contents.vcpus[1];
    let mut lapic = *vcpu.lapic.as_bytes();
    let mut set = |register: usize, value: u32| {
        lapic[register..register + 4].copy_from_slice(&value.to_le_bytes());
    };
    // The LAPIC is on, and its timer has vector 0x41.
    set(0xf0, 0x1ff);
    set(0x320, TSC_DEADLINE_MODE | 0x41);
    vcpu.lapic = LapicState::from_bytes(lapic);
    vcpu.tsc_deadline = 0;
    let vm = prepare(state, &files.ram, &Output::default()).unwrap();
    let vm = vm.commit().unwrap();
    let vm = vm.start().unwrap();
    assert_eq!(vm.restored.timer_interrupts_added, [1]);
    Running::new(vm).end();
}

/// A small pseudo-random generator.
fn random_numbers(seed: u64) -> impl FnMut() -> u64 {
    let mut state = 0x9e37_79b9_7f4a_7c15 ^ seed;
    move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    }
}

/// The step that has failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Prepare,
    Clocks,
    Vcpus,
    FixedDevices,
    Interrupts,
    Pci,
}

fn restore_in_steps(
    vm: Result<PreparedVm, VmNotRestored>,
) -> Result<CommittedVm, (Step, VmNotRestored)> {
    let at = |step| move |error| (step, error);
    let vm = vm.map_err(at(Step::Prepare))?;
    let vm = vm.set_clocks().map_err(at(Step::Clocks))?;
    let vm = vm.restore_vcpus().map_err(at(Step::Vcpus))?;
    let vm = vm.restore_fixed_devices().map_err(at(Step::FixedDevices))?;
    let vm = vm.restore_interrupts().map_err(at(Step::Interrupts))?;
    vm.attach_pci().map_err(at(Step::Pci))
}

/// The random number generator, but the host refuses its BARs, and it notes whether it may work.
struct Refusing {
    device: Arc<VirtioPci>,
    refuses: bool,
    works: Arc<Mutex<bool>>,
}

impl PciFunction for Refusing {
    fn config_read(&self, offset: usize, data: &mut [u8]) {
        self.device.config_read(offset, data);
    }
    fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
        self.device.config_write(offset, data)
    }
    fn decoding(&self) -> Decoding {
        self.device.decoding()
    }
    fn attach_bar(
        &self,
        bar: u8,
        range: AddressRange,
        operations: &mut SlowOperations,
    ) -> io::Result<()> {
        if self.refuses {
            return Err(io::ErrorKind::StorageFull.into());
        }
        self.device.attach_bar(bar, range, operations)
    }
    fn detach_bar(
        &self,
        bar: u8,
        range: AddressRange,
        operations: &mut SlowOperations,
    ) -> io::Result<()> {
        self.device.detach_bar(bar, range, operations)
    }
    fn bars_attached(&self) {
        self.device.bars_attached();
    }
    fn bus_master_enabled(&self, operations: &mut SlowOperations) {
        self.device.bus_master_enabled(operations);
    }
    fn bus_master_disabled(&self, operations: &mut SlowOperations, io: IoCompletion) {
        self.device.bus_master_disabled(operations, io);
    }
    fn apply_registers(
        &self,
        operations: &mut SlowOperations,
        wait_for_io: &mut dyn FnMut() -> IoCompletion,
    ) {
        self.device.apply_registers(operations, wait_for_io);
    }
    fn connect(&self, failures: FailureReporter) {
        self.device.connect(failures);
    }
    fn stop(&self, stopped: StopCompletion) {
        self.device.stop(stopped);
    }
    fn resume(&self, operations: &mut SlowOperations) {
        *self.works.lock().unwrap() = true;
        self.device.resume(operations);
    }
    fn oldest_io(&self) -> Option<Instant> {
        self.device.oldest_io()
    }
    fn saveable(&self) -> Option<&dyn Saveable> {
        self.device.saveable()
    }
}

/// What surrounds a VM that cannot be restored.
struct Around {
    max_ram: u64,
    /// How often the restore can ask before it is canceled.
    patience: Option<u32>,
    device: Device,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Device {
    Works,
    Missing,
    InSlot(u8),
    Fails,
    Refused,
}

type Change = fn(&mut SavedState, &mut Around);
type IsExpected = fn(&VmNotRestored) -> bool;

/// Tries to restore a changed state. Nothing of the guest may run, whatever fails.
fn try_changed(
    state: &SavedState,
    ram: &File,
    change: Change,
) -> Result<CommittedVm, (Step, VmNotRestored)> {
    let mut state = state.clone();
    let mut around = Around {
        max_ram: MAX_RAM,
        patience: None,
        device: Device::Works,
    };
    change(&mut state, &mut around);
    let output = Output::default();
    let works = Arc::new(Mutex::new(false));
    let asked = Cell::new(0);
    let canceled = || {
        asked.set(asked.get() + 1);
        around
            .patience
            .is_some_and(|patience| asked.get() > patience)
    };
    let mut add_devices = |vm: &Vm, root: &mut PciRoot, _: &mut _| -> Result<(), DeviceError> {
        let slot = match around.device {
            Device::Fails => return Err("there is no such device".into()),
            Device::Missing => return Ok(()),
            Device::InSlot(slot) => slot,
            Device::Works | Device::Refused => SLOT,
        };
        let device = Refusing {
            device: VirtioPci::rng(vm)?,
            refuses: around.device == Device::Refused,
            works: Arc::clone(&works),
        };
        Ok(root.add(slot, Arc::new(device))?)
    };
    let config = RestoreConfig {
        variables: None,
        ram,
        ram_allocation: RamAllocation::OnDemand,
        max_ram: around.max_ram,
        generation_id: OnRestore::New,
        time: GuestTime::Saved,
        serial: Box::new(output.clone()),
        add_devices: &mut add_devices,
    };
    let result = restore_in_steps(PreparedVm::new(&host(), state.clone(), config, &canceled));
    if let Err((step, _)) = &result {
        check_machine(state, ram, around, *step);
    }
    assert!(!*works.lock().unwrap());
    assert_eq!(output_of(&output), []);
    result
}

/// Fails unless a whole machine finds the same mistake, which a single step has found, and ends
/// without any effect.
fn check_machine(state: SavedState, ram: &File, around: Around, step: Step) {
    let Around {
        max_ram,
        patience,
        device,
    } = around;
    let output = Output::default();
    let works = Arc::new(Mutex::new(false));
    let configuration = &state.contents.configuration;
    let boot = BootSource::Kernel(Kernel::new(boot::bzimage(counts())));
    let size = configuration.ram().min(max_ram);
    // The machine would wait for the operator after any other error.
    let mut config = Config::new(configuration.topology, size, boot, Duration::MAX);
    config.serial = Box::new(output.clone());
    let for_devices = Arc::clone(&works);
    config.add_devices = Box::new(move |vm, root, _| {
        let slot = match device {
            Device::Fails => return Err("there is no such device".into()),
            Device::Missing => return Ok(()),
            Device::InSlot(slot) => slot,
            Device::Works | Device::Refused => SLOT,
        };
        let device = Refusing {
            device: VirtioPci::rng(vm)?,
            refuses: device == Device::Refused,
            works: Arc::clone(&for_devices),
        };
        Ok(root.add(slot, Arc::new(device))?)
    });
    let started = Arc::new(Mutex::new(false));
    let for_event = Arc::clone(&started);
    config.on_event = Box::new(move |_, event| {
        *for_event.lock().unwrap() |= matches!(event, Event::Started { .. });
    });
    let asked = Cell::new(0);
    let canceled = || {
        asked.set(asked.get() + 1);
        patience.is_some_and(|patience| asked.get() > patience)
    };
    let saved = SavedVm {
        state,
        ram,
        generation_id: OnRestore::New,
        waits: false,
        time: GuestTime::Saved,
    };
    let error = match Machine::restore(host(), config, saved, &canceled) {
        Err(error) => {
            assert_eq!(step, Step::Prepare, "{error}");
            error
        }
        Ok(mut machine) => {
            assert_ne!(step, Step::Prepare);
            machine.run().unwrap_err()
        }
    };
    let is_expected = match error {
        MachineError::NotRestored(_) => true,
        MachineError::OtherRam { .. } => max_ram < MAX_RAM,
        _ => false,
    };
    assert!(is_expected, "{error}");
    assert!(!*started.lock().unwrap() && !*works.lock().unwrap());
    assert_eq!(output_of(&output), []);
}

fn vcpu(state: &mut SavedState) -> &mut VcpuState {
    &mut state.contents.vcpus[0]
}

fn msr(state: &mut SavedState, index: u32) -> &mut u64 {
    let msrs = &mut vcpu(state).msrs;
    &mut msrs
        .iter_mut()
        .find(|msr| msr.index == index)
        .unwrap()
        .value
}

fn leaf(state: &mut SavedState, function: u32) -> &mut CpuidEntry {
    let cpuid = &mut state.contents.configuration.vcpus[0].cpuid;
    cpuid.iter_mut().find(|e| e.function == function).unwrap()
}

/// The file is not read again after a change. So this tests what the restore checks itself.
#[test]
fn a_mistake_in_any_step_is_an_error_and_the_guest_does_not_run() {
    macro_rules! error {
        ($pattern:pat) => {
            |error| matches!(error, $pattern)
        };
    }
    macro_rules! vcpu_error {
        ($pattern:pat) => {
            error!(VmNotRestored::Vcpus(RestoreError::Vcpu {
                error: $pattern,
                ..
            }))
        };
    }
    use Step::{Clocks, FixedDevices, Interrupts, Pci, Prepare, Vcpus};
    let cases: &[(&str, Step, IsExpected, Change)] = &[
        (
            "too much RAM",
            Prepare,
            error!(VmNotRestored::TooMuchRam {
                saved: SMALL_RAM,
                ..
            }),
            |_, around| around.max_ram = SMALL_RAM - 1,
        ),
        (
            "more vCPUs than KVM has",
            Prepare,
            error!(VmNotRestored::Vm(VmError::Topology(_))),
            |state, _| state.contents.configuration.topology = Topology::one_package(100_000),
        ),
        (
            "another number of vCPUs",
            Prepare,
            error!(VmNotRestored::Vm(VmError::VcpuCount { .. })),
            |state, _| state.contents.configuration.topology = Topology::one_package(3),
        ),
        (
            "addresses that the guest cannot use",
            Prepare,
            error!(VmNotRestored::Vm(VmError::AddressTooHigh { bits: 32, .. })),
            |state, _| {
                let widths = &mut leaf(state, 0x8000_0008).eax;
                *widths = *widths & 0xff00 | 32;
            },
        ),
        (
            "a leaf above the highest one, which KVM would ignore",
            Prepare,
            error!(VmNotRestored::Vm(VmError::SavedCpuid {
                mismatch: CpuidMismatch {
                    leaf: (0x8000_0008, 0),
                    register: CpuidMismatch::ABOVE_HIGHEST,
                    ..
                },
                ..
            })),
            |state, _| leaf(state, 0x8000_0000).eax = 0x8000_0007,
        ),
        (
            "a feature that TiVisor hides",
            Prepare,
            error!(VmNotRestored::Vm(VmError::SavedCpuid { vcpu: 0, .. })),
            |state, _| leaf(state, 0x1).ecx |= 1 << 5,
        ),
        (
            "another CPU",
            Prepare,
            error!(VmNotRestored::Vm(VmError::SavedCpuid { .. })),
            |state, _| leaf(state, 0x0).ebx ^= 1,
        ),
        (
            "another APIC ID in the CPUID",
            Prepare,
            error!(VmNotRestored::Vm(VmError::SavedCpuid { .. })),
            |state, _| leaf(state, 0x1).ebx ^= 1 << 24,
        ),
        (
            "a CPUID entry twice, with a number that has no meaning",
            Prepare,
            error!(VmNotRestored::Vm(VmError::SavedCpuid { .. })),
            |state, _| {
                let entry = CpuidEntry {
                    index: 1,
                    ..*leaf(state, 0x1)
                };
                state.contents.configuration.vcpus[0].cpuid.push(entry);
            },
        ),
        (
            "a bit in the CPUID that contradicts CR4",
            Prepare,
            error!(VmNotRestored::Vm(VmError::SavedCpuid { .. })),
            |state, _| leaf(state, 0x1).ecx ^= 1 << 27,
        ),
        (
            "the RAM of another state",
            Prepare,
            error!(VmNotRestored::Ram(_)),
            |state, _| state.id = SavedId::random().unwrap(),
        ),
        (
            "canceled at once",
            Prepare,
            error!(VmNotRestored::Canceled),
            |_, around| around.patience = Some(0),
        ),
        (
            "canceled while the RAM is read",
            Prepare,
            error!(VmNotRestored::Canceled),
            |_, around| around.patience = Some(2),
        ),
        (
            "a TSC frequency that no guest can have had",
            Prepare,
            error!(VmNotRestored::Clocks(ClockError::Impossible {
                guest: 0,
                ..
            })),
            |state, _| {
                state.contents.clocks.tsc_khz = 0;
                state.contents.clocks.tsc_was_scaled = true;
            },
        ),
        (
            "a TSC frequency that contradicts the one of the old host",
            Prepare,
            error!(VmNotRestored::Clocks(ClockError::Impossible { .. })),
            |state, _| state.contents.clocks.tsc_khz = 1,
        ),
        (
            "the states of too few vCPUs",
            Prepare,
            error!(VmNotRestored::Vcpus(RestoreError::Count { .. })),
            |state, _| drop(state.contents.vcpus.pop()),
        ),
        (
            "the state of another vCPU",
            Prepare,
            vcpu_error!(StateError::WrongVcpu { .. }),
            |state, _| vcpu(state).id = 1,
        ),
        (
            "paging without protected mode",
            Prepare,
            vcpu_error!(StateError::Kvm { .. }),
            |state, _| vcpu(state).special.cr0 &= !1,
        ),
        (
            "an unknown bit in CR4",
            Prepare,
            vcpu_error!(StateError::Kvm { .. }),
            |state, _| vcpu(state).special.cr4 |= 1 << 63,
        ),
        (
            "an unknown bit in EFER",
            Prepare,
            vcpu_error!(StateError::UnusableEfer(0x8000_0000_0000_0000)),
            |state, _| vcpu(state).special.efer |= 1 << 63,
        ),
        (
            "a bit of EFER that the CPUID does not show",
            Prepare,
            vcpu_error!(StateError::UnusableEfer(0x800)),
            |state, _| {
                leaf(state, 0x8000_0001).edx &= !(1 << 20);
                vcpu(state).special.efer |= 1 << 11;
            },
        ),
        (
            "paging in EFER only",
            Prepare,
            vcpu_error!(StateError::Conflict("LMA bit of EFER", _)),
            |state, _| vcpu(state).special.cr0 &= !(1 << 31),
        ),
        (
            "long mode without PAE",
            Prepare,
            vcpu_error!(StateError::Conflict("LMA bit of EFER", "CR4")),
            |state, _| vcpu(state).special.cr4 &= !(1 << 5),
        ),
        (
            "XCR0 without x87",
            Prepare,
            vcpu_error!(StateError::Kvm { .. }),
            |state, _| vcpu(state).xcr0 = 2,
        ),
        (
            "short XSAVE data",
            Prepare,
            vcpu_error!(StateError::XsaveSize { .. }),
            |state, _| vcpu(state).xsave.truncate(100),
        ),
        (
            "long XSAVE data",
            Prepare,
            vcpu_error!(StateError::XsaveSize { .. }),
            |state, _| {
                let len = vcpu(state).xsave.len();
                vcpu(state).xsave.resize(len + 1, 1);
            },
        ),
        (
            "an unknown MSR",
            Prepare,
            vcpu_error!(StateError::UnknownMsr(0x1234_5678)),
            |state, _| {
                vcpu(state).msrs.push(Msr {
                    index: 0x1234_5678,
                    value: 0,
                });
            },
        ),
        (
            "a missing MSR",
            Prepare,
            vcpu_error!(StateError::MissingMsr(0x1d9)),
            |state, _| vcpu(state).msrs.retain(|msr| msr.index != 0x1d9),
        ),
        (
            "an MSR twice",
            Prepare,
            vcpu_error!(StateError::RepeatedMsr(_)),
            |state, _| {
                let msr = vcpu(state).msrs[0];
                vcpu(state).msrs.push(msr);
            },
        ),
        (
            "no device",
            Prepare,
            error!(VmNotRestored::OtherDevice { slot: PCI_SLOT }),
            |_, around| around.device = Device::Missing,
        ),
        (
            "the device in another slot",
            Prepare,
            error!(VmNotRestored::OtherDevice { slot: OTHER_SLOT }),
            |_, around| around.device = Device::InSlot(2),
        ),
        (
            "a device that cannot be created",
            Prepare,
            error!(VmNotRestored::AddDevice(_)),
            |_, around| around.device = Device::Fails,
        ),
        (
            "no state for the device",
            Prepare,
            error!(VmNotRestored::Pci(PciNotRestored::ExtraDevice {
                slot: PCI_SLOT
            })),
            |state, _| {
                state
                    .contents
                    .pci
                    .functions
                    .retain(|f| f.slot != SLOT.into())
            },
        ),
        (
            "an impossible value of port 0xCF9",
            Prepare,
            error!(VmNotRestored::Pci(PciNotRestored::ResetControl(0xff))),
            |state, _| state.contents.pci.reset_control = 0xff,
        ),
        (
            "another PCI device",
            Prepare,
            error!(VmNotRestored::Pci(PciNotRestored::OtherDevice {
                slot: PCI_SLOT,
                ..
            })),
            |state, _| state.contents.pci.functions[1].registers[0] ^= 1,
        ),
        (
            "a short configuration space",
            Prepare,
            error!(VmNotRestored::Pci(PciNotRestored::OtherDevice {
                slot: PCI_SLOT,
                ..
            })),
            |state, _| state.contents.pci.functions[1].registers.truncate(100),
        ),
        (
            "the state of the host bridge for the device",
            Prepare,
            error!(VmNotRestored::Pci(PciNotRestored::Device {
                slot: PCI_SLOT,
                ..
            })),
            |state, _| {
                let functions = &mut state.contents.pci.functions;
                functions[1].device = functions[0].device.clone();
            },
        ),
        (
            "the clock of too few vCPUs",
            Clocks,
            error!(VmNotRestored::Clocks(_)),
            |state, _| state.contents.clocks.tsc.truncate(1),
        ),
        (
            "an impossible kvmclock",
            Prepare,
            error!(VmNotRestored::Clocks(ClockError::TooLarge(_))),
            |state, _| state.contents.clocks.kvmclock = u64::MAX,
        ),
        (
            "another type of LAPIC",
            Vcpus,
            vcpu_error!(StateError::Changed("LAPIC")),
            |state, _| {
                let mut bytes = *vcpu(state).lapic.as_bytes();
                bytes[0x30] ^= 1;
                vcpu(state).lapic = LapicState::from_bytes(bytes);
            },
        ),
        (
            "an impossible type of memory",
            Vcpus,
            vcpu_error!(StateError::WriteMsr(0x277)),
            |state, _| *msr(state, 0x277) = 2,
        ),
        (
            "an impossible address in an MSR",
            Vcpus,
            vcpu_error!(StateError::WriteMsr(0xc000_0102) | StateError::ChangedMsr(0xc000_0102)),
            |state, _| *msr(state, 0xc000_0102) = 1 << 63,
        ),
        (
            "an exception with an impossible number",
            Vcpus,
            vcpu_error!(StateError::Kvm { .. }),
            |state, _| {
                let exception = &mut vcpu(state).events.exception;
                (exception.injected, exception.nr) = (1, 99);
            },
        ),
        (
            "an impossible state of the real-time clock",
            FixedDevices,
            error!(VmNotRestored::Device(_)),
            |state, _| state.contents.rtc.offset = i128::MAX,
        ),
        (
            "an impossible state of the power management",
            FixedDevices,
            error!(VmNotRestored::Device(_)),
            |state, _| state.contents.power.pm1.enable = 0xffff,
        ),
        (
            "an impossible state of the serial port",
            FixedDevices,
            error!(VmNotRestored::Device(_)),
            |state, _| state.contents.serial.interrupt_enable = 0xff,
        ),
        (
            "an input of the IOAPIC that would wait forever",
            Interrupts,
            error!(VmNotRestored::Interrupts(_)),
            |state, _| state.contents.ioapic.pins[4].remote_irr = true,
        ),
        (
            "the host refuses a BAR",
            Pci,
            error!(VmNotRestored::Pci(PciNotRestored::BarRefused { .. })),
            |_, around| around.device = Device::Refused,
        ),
    ];

    let files = Files::in_memory();
    let (state, _) = save_small(2, &files);
    // Without a change, there is no error. So each error below has the change as its reason.
    let committed = try_changed(&state, &files.ram, |_, _| {});
    drop(committed.unwrap_or_else(|(step, e)| panic!("{step:?}: {e}")));
    let mut wrong = Vec::new();
    for (name, step, is_expected, change) in cases {
        match try_changed(&state, &files.ram, *change) {
            Err((at, error)) if at == *step && is_expected(&error) => {}
            Err((at, error)) => wrong.push(format!("{name}: {at:?}: {error} ({error:?})")),
            Ok(_) => wrong.push(format!("{name}: no error")),
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Every host refuses the same bits, before the guest can run.
#[test]
fn bits_of_efer_are_refused_without_their_feature() {
    let files = Files::in_memory();
    let (state, _) = save_small(1, &files);
    // LME and LMA are on.
    let efer = state.contents.vcpus[0].special.efer;
    assert_eq!(efer, 1 << 10 | 1 << 8);
    let mut original = state.clone();
    let is_amd = leaf(&mut original, 0).ebx == u32::from_le_bytes(*b"Auth");
    for bit in 0..64 {
        for with_features in [true, false] {
            let mut state = state.clone();
            vcpu(&mut state).special.efer ^= 1 << bit;
            if !with_features {
                let leaf_1 = leaf(&mut state, 0x8000_0001);
                leaf_1.edx &= !(1 << 25 | 1 << 20); // FFXSR, NX
                leaf_1.ecx &= !(1 << 17); // TCE
                let cpuid = &mut state.contents.configuration.vcpus[0].cpuid;
                let mut leaves = cpuid.iter_mut();
                if let Some(leaf_21) = leaves.find(|leaf| leaf.function == 0x8000_0021) {
                    leaf_21.eax &= !(1 << 8); // Automatic IBRS
                }
            }
            let result = prepare(state, &files.ram, &Output::default());
            let error = match result {
                Ok(_) => None,
                Err(VmNotRestored::Vcpus(RestoreError::Vcpu { error, .. })) => Some(error),
                Err(e) => panic!("{bit}: {e}"),
            };
            let expected = match bit {
                0 => None,
                8 | 10 => Some(StateError::Conflict("LMA bit of EFER", "LME bit or CR0")),
                11 if with_features => None,
                // Whether a CPU of AMD has these depends on the CPU, and KVM may refuse them too. No
                // bit of the CPUID offers LMSLE. `efer.rs` tests what they need.
                13 if is_amd => continue,
                14 | 15 | 21 if is_amd && with_features => continue,
                _ => Some(StateError::UnusableEfer(1 << bit)),
            };
            assert_eq!(error, expected, "{bit}, {with_features}");
        }
    }
}

/// The checksum at the end of a saved state.
fn repair(data: &mut [u8]) {
    let (content, checksum) = data.split_last_chunk_mut().unwrap();
    let crc = content.iter().fold(!0, |crc: u32, byte| {
        (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
            (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg())
        })
    });
    *checksum = (!crc).to_le_bytes();
}

/// Restores states with a random wrong byte, which can also be right by chance. Whatever happens,
/// it must not be a panic, and the VM must end.
fn restore_damaged(rounds: u32) {
    let files = Files::in_memory();
    let (state, _) = save_small(2, &files);
    let valid = state.to_bytes().unwrap();
    let mut random = random_numbers(73);
    let (mut unreadable, mut refused, mut started) = (0, 0, 0);
    while refused + started < rounds {
        let mut data = valid.clone();
        let place = random() as usize % data.len();
        let change = 1 + (random() % 255) as u8;
        data[place] ^= change;
        repair(&mut data);
        let Ok(state) = SavedState::from_bytes(&data) else {
            unreadable += 1;
            continue;
        };
        let output = Output::default();
        let configuration = &state.contents.configuration;
        // The byte can be the size.
        if configuration.ram() > MAX_RAM {
            refused += 1;
            continue;
        }
        let boot = BootSource::Kernel(Kernel::new(boot::bzimage(counts())));
        let (topology, ram) = (configuration.topology, configuration.ram());
        let mut config = Config::new(topology, ram, boot, Duration::ZERO);
        config.serial = Box::new(output.clone());
        config.add_devices = Box::new(|vm, root, _| add_rng(vm, root));
        let saved = SavedVm {
            state,
            ram: &files.ram,
            generation_id: OnRestore::New,
            waits: false,
            time: GuestTime::Saved,
        };
        let mut machine = match Machine::restore(host(), config, saved, &|| false) {
            Ok(machine) => machine,
            Err(e) => {
                assert!(!e.to_string().is_empty());
                assert_eq!(output_of(&output), []);
                refused += 1;
                continue;
            }
        };
        let handle = machine.handle();
        let thread = thread::spawn(move || machine.run());
        // The guest may fail in any way, or be reset.
        let start = Instant::now();
        while !handle.has_started() && !thread.is_finished() {
            assert!(start.elapsed() < TIMEOUT, "{place:#x} {change:#x}");
            thread::yield_now();
        }
        thread::sleep(Duration::from_millis(1));
        handle.end();
        let result = wait::join(thread, TIMEOUT);
        if handle.has_started() {
            let is_late = matches!(result, Err(MachineError::NotEnded(_)));
            assert!(!is_late, "{place:#x} {change:#x}: {result:?}");
            started += 1;
        } else {
            let error = result.unwrap_err();
            let is_expected = matches!(error, MachineError::NotRestored(_));
            assert!(is_expected, "{place:#x} {change:#x}: {error}");
            assert_eq!(output_of(&output), []);
            refused += 1;
        }
    }
    println!("{unreadable} unreadable, {refused} refused, {started} started");
    assert!(unreadable > 0 && refused > 0 && started > 0);
}

#[test]
fn damaged_states_are_harmless() {
    restore_damaged(200);
}

#[test]
#[ignore = "takes minutes"]
fn damaged_states_are_harmless_long() {
    restore_damaged(20_000);
}

/// KVM accepts features here that the host does not have.
#[test]
fn unknown_features_in_an_msr_are_refused() {
    const ARCH_CAPABILITIES: u32 = 0x10a;
    let files = Files::in_memory();
    let (mut state, _) = save_small(1, &files);
    let msrs = &state.contents.vcpus[0].msrs;
    if !msrs.iter().any(|msr| msr.index == ARCH_CAPABILITIES) {
        println!("NOT TESTED, this CPU does not have the MSR");
        return;
    }
    *msr(&mut state, ARCH_CAPABILITIES) |= 1 << 63;
    let error = prepare(state, &files.ram, &Output::default()).unwrap_err();
    let is_expected = matches!(
        error,
        VmNotRestored::Vcpus(RestoreError::Vcpu {
            error: StateError::OtherFeatures(ARCH_CAPABILITIES),
            ..
        })
    );
    assert!(is_expected, "{error}");
}

/// The guest would not know about a weakness of this CPU, because it never saw the MSR.
#[test]
fn a_state_without_the_msr_of_the_weaknesses_is_compared() {
    const ARCH_CAPABILITIES: u32 = 0x10a;
    // RSBA and RRSBA.
    const WEAKNESSES: u64 = 1 << 2 | 1 << 19;
    let files = Files::in_memory();
    let (mut state, _) = save_small(1, &files);
    let msrs = &mut state.contents.vcpus[0].msrs;
    let Some(place) = msrs.iter().position(|msr| msr.index == ARCH_CAPABILITIES) else {
        println!("NOT TESTED, this CPU does not have the MSR");
        return;
    };
    let is_weak = msrs.remove(place).value & WEAKNESSES != 0;
    leaf(&mut state, 0x7).edx &= !(1 << 29);
    match prepare(state, &files.ram, &Output::default()) {
        Err(VmNotRestored::Vcpus(RestoreError::Vcpu {
            error: StateError::UnknownWeakness(ARCH_CAPABILITIES),
            ..
        })) => assert!(is_weak),
        Err(e) => panic!("{e}"),
        Ok(_) => assert!(!is_weak, "the guest does not know about the weakness"),
    }
    println!("this CPU has a weakness that the MSR tells: {is_weak}");
}

/// The files of [`without_new_threads`].
const THREADS_DIRECTORY: &str = "TIVISOR_TEST_RESTORE_THREADS";

/// The start fails if the host has no more memory for threads. A process of its own has the limit.
#[test]
fn a_start_without_threads_is_an_error() {
    let files = Files::on_disk();
    save_small(2, &files);
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "without_new_threads", "--ignored", "--nocapture"]);
    command.env(THREADS_DIRECTORY, files.directory.as_ref().unwrap());
    let output = command.output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{text}\n{errors}");
    assert!(text.contains("the start has failed"), "{text}\n{errors}");
}

/// The new process of [`a_start_without_threads_is_an_error`].
#[test]
#[ignore = "only for another test"]
fn without_new_threads() -> Result<(), Box<dyn Error>> {
    let Some(directory) = std::env::var_os(THREADS_DIRECTORY).map(PathBuf::from) else {
        return Ok(());
    };
    let state = read_state(&File::open(directory.join("state"))?);
    let ram = File::open(directory.join("ram"))?;
    let output = Output::default();
    let works = Arc::new(Mutex::new(false));
    let config = RestoreConfig {
        variables: None,
        ram: &ram,
        ram_allocation: RamAllocation::OnDemand,
        max_ram: MAX_RAM,
        generation_id: OnRestore::New,
        time: GuestTime::Saved,
        serial: Box::new(output.clone()),
        add_devices: &mut |vm, root, _| {
            let device = Refusing {
                device: VirtioPci::rng(vm)?,
                refuses: false,
                works: Arc::clone(&works),
            };
            Ok(root.add(SLOT, Arc::new(device))?)
        },
    };
    let vm = PreparedVm::new(&host(), state, config, &|| false)?.commit()?;
    let limit = |soft| {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: both calls only use the argument.
        unsafe {
            assert_eq!(libc::getrlimit(libc::RLIMIT_AS, &raw mut limit), 0);
            limit.rlim_cur = soft;
            assert_eq!(libc::setrlimit(libc::RLIMIT_AS, &raw const limit), 0);
        }
    };
    // Less than the process has already, so there is no place for another stack.
    limit(1 << 20);
    let result = vm.start();
    limit(libc::RLIM_INFINITY);
    let error = result.unwrap_err();
    let is_expected = matches!(error, VmNotRestored::Vm(VmError::StartThread(_)));
    assert!(is_expected, "{error}");
    assert_eq!(output_of(&output), []);
    assert!(!*works.lock().unwrap());
    println!("the start has failed");
    Ok(())
}
