//! A whole machine that continues from saved data (S-L2, S-L5), and what its resets keep (S-L3).
//!
//! `restore.rs` has the tests of the single steps.

use std::fs::File;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tivisor::address_map::{AddressMap, RegionKind};
use tivisor::blockers::Code;
use tivisor::clock::GuestTime;
use tivisor::control::{Event, ResetReason};
use tivisor::firmware::Firmware;
use tivisor::host::Host;
use tivisor::isolation::{Isolation, Uses};
use tivisor::linux::Kernel;
use tivisor::machine::{
    BootSource, Config, End, Machine, MachineError, MachineHandle, OperationError,
    PowerButtonError, SavedVm, VmState,
};
use tivisor::pci::PciState;
use tivisor::range_map::AddressRange;
use tivisor::restore::VmNotRestored;
use tivisor::save::{SaveError, SaveFiles};
use tivisor::saved::{DeviceKind, SavedState};
use tivisor::smbios::{SerialNumber, SystemIdentity, Uuid};
use tivisor::topology::Topology;
use tivisor::vcpu_state::{Msr, VcpuState};
use tivisor::vm::VmError;
use tivisor::vmgenid::OnRestore;

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/busy_linux.rs"]
mod busy_linux;
#[path = "common/linux_events.rs"]
mod linux_events;
#[path = "common/ram_file.rs"]
mod ram_file;
#[path = "common/remote.rs"]
mod remote;
#[path = "common/stuck.rs"]
mod stuck;
#[path = "common/wait.rs"]
mod wait;
use busy_linux::{
    Files, Guest, Orders, POWER_OFF, RESTART, add_rng, assert_no_problems, text, wait_for_all_cpus,
};
use remote::{Output, Remote, TIMEOUT};

const RAM: u64 = 32 << 20;
/// Longer than any test. A machine that waits for the operator after an error does not end.
const LONG: Duration = Duration::from_secs(3600);

// Counts, and sends the low byte of each number to the serial port. A new VM begins again with 1.
machine_code!(
    counts,
    "mov dword ptr [0x9000], 0",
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

/// Gives this thread, and those that it creates, the restrictions of `tivisor run` for a VM that is
/// restored.
fn restricted_host() -> Host {
    let uses = Uses {
        restore: true,
        ..Uses::default()
    };
    let isolation = Isolation::begin(&uses).unwrap();
    let mut host = host();
    isolation.restrict(&mut host).unwrap();
    let error = File::open("/dev/null").unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EACCES));
    host
}

fn small_config(vcpus: u32, output: &Output) -> Config {
    let boot = BootSource::Kernel(Kernel::new(boot::bzimage(counts())));
    let mut config = Config::new(Topology::one_package(vcpus), RAM, boot, Duration::ZERO);
    config.serial = Box::new(output.clone());
    config.add_devices = Box::new(|vm, root, _| add_rng(vm, root));
    config
}

fn output_of(output: &Output) -> Vec<u8> {
    output.0.lock().unwrap().clone()
}

#[track_caller]
fn wait_until(what: &str, condition: impl Fn() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < TIMEOUT, "waited too long: {what}");
        thread::sleep(Duration::from_millis(1));
    }
}

#[track_caller]
fn wait_for_output(output: &Output, len: usize) {
    wait_until("the guest runs", || output.0.lock().unwrap().len() >= len);
}

/// Fails if the guest has missed or repeated a number. Returns the one after the last.
fn check_numbers(output: &[u8], next: u8) -> u8 {
    output.iter().fold(next, |expected, &found| {
        assert_eq!(found, expected);
        expected.wrapping_add(1)
    })
}

fn save(handle: &MachineHandle, files: &Files) -> Result<(), SaveError> {
    let files = SaveFiles {
        state: &files.state,
        ram: &files.ram,
    };
    handle.save(&files, TIMEOUT, &|| false).map(drop)
}

fn read_state(file: &File) -> SavedState {
    SavedState::read_from_file(file).unwrap()
}

/// Saves the small guest while it counts. Returns the next number too.
fn save_small(vcpus: u32, files: &Files) -> (SavedState, u8) {
    let output = Output::default();
    let running = Running::new(Machine::new(host(), small_config(vcpus, &output)).unwrap());
    wait_for_output(&output, 300);
    save(&running.handle, files).unwrap();
    running.end();
    (
        read_state(&files.state),
        check_numbers(&output_of(&output), 1),
    )
}

fn saved(state: SavedState, files: &Files, waits: bool) -> SavedVm<'_> {
    SavedVm {
        state,
        ram: &files.ram,
        generation_id: OnRestore::New,
        waits,
        time: GuestTime::Saved,
    }
}

fn restore(config: Config, saved: SavedVm<'_>) -> Result<Machine, MachineError> {
    Machine::restore(host(), config, saved, &|| false)
}

fn send_events(config: &mut Config) -> Receiver<(u64, Event)> {
    let (sender, events) = channel();
    config.on_event = Box::new(move |boot, event| {
        // These depend on the host. Another test that restricts itself can also prevent this
        // process from asking for its huge pages.
        if !matches!(
            event,
            Event::HugePagesMissing(_) | Event::HugePagesUnknown(_) | Event::ClockNotShared(_)
        ) {
            let _ = sender.send((boot, event));
        }
    });
    events
}

struct Running {
    handle: MachineHandle,
    thread: JoinHandle<(Machine, Result<End, MachineError>)>,
}

impl Running {
    fn new(mut machine: Machine) -> Self {
        Self {
            handle: machine.handle(),
            thread: thread::spawn(move || {
                let result = machine.run();
                (machine, result)
            }),
        }
    }

    fn wait_for_state(&self, state: VmState) {
        wait_until("the state", || self.handle.state() == state);
    }

    fn join(self) -> (Machine, Result<End, MachineError>) {
        wait::join(self.thread, TIMEOUT)
    }

    fn end(self) -> Machine {
        assert!(self.handle.end());
        let (machine, result) = self.join();
        assert_eq!(result.unwrap(), End::Requested);
        machine
    }
}

/// The place of the files for [`linux_in_another_process`].
const DIRECTORY: &str = "TIVISOR_TEST_RESTORE_MACHINE_DIRECTORY";
const LINUX_RAM: u64 = 256 << 20;

/// Linux continues in a process that has the restrictions of `tivisor run`, and that has never had
/// the VM. There, it restarts, is reset, and turns the power off.
#[test]
fn linux_continues_restarts_and_turns_the_power_off_in_another_process() {
    let files = Files::on_disk();
    let guest = Guest::new(LINUX_RAM, false);
    save(&guest.handle, &files).unwrap();
    assert!(guest.handle.end());
    assert_eq!(wait::join(guest.thread, TIMEOUT).unwrap(), End::Requested);

    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args([
        "--exact",
        "linux_in_another_process",
        "--ignored",
        "--nocapture",
    ]);
    command.env(DIRECTORY, files.directory.as_ref().unwrap());
    let output = command.output().unwrap();
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let (out, err) = (text(&output.stdout), text(&output.stderr));
    assert!(output.status.success(), "{}\n{out}\n{err}", output.status);
    assert!(out.contains("the power is off"), "{out}\n{err}");
}

#[test]
#[ignore = "only for another test"]
fn linux_in_another_process() {
    let Some(directory) = std::env::var_os(DIRECTORY) else {
        return;
    };
    let open = |name| File::open(Path::new(&directory).join(name)).unwrap();
    let (state, ram) = (open("state"), open("ram"));
    let output = Output::default();
    let orders = Arc::new(Orders::default());
    let mut config = busy_linux::config(LINUX_RAM, &output);
    config.add_devices = {
        let orders = Arc::clone(&orders);
        Box::new(move |vm, root, editor| {
            editor.add_ports(busy_linux::ORDERS, 1, Arc::clone(&orders) as _)?;
            add_rng(vm, root)
        })
    };
    let events = send_events(&mut config);
    // The test has threads already, but the machine creates its own from here.
    let running = thread::spawn(move || {
        let host = restricted_host();
        // The saved data can come from anywhere, so they are only read now.
        let saved = SavedVm {
            state: SavedState::read_from_file(&state).unwrap(),
            ram: &ram,
            generation_id: OnRestore::New,
            waits: true,
            // This does the most.
            time: GuestTime::REAL,
        };
        Running::new(Machine::restore(host, config, saved, &|| false).unwrap())
    });
    let running = wait::join(running, TIMEOUT);
    let handle = running.handle.clone();
    running.wait_for_state(VmState::Prepared);
    handle.resume(TIMEOUT).unwrap();

    let next = || events.recv_timeout(TIMEOUT).unwrap();
    let assert_started = |boot| {
        let event = next();
        let is_started = matches!(&event, (b, Event::Started { paused: false, threads })
            if *b == boot && threads.len() == 4);
        assert!(is_started, "{event:?}");
    };
    let all_cpus_run = |from: usize| {
        // Long enough for Linux to complain about its clocks.
        let start = Instant::now();
        let mut from = from;
        while start.elapsed() < Duration::from_secs(3) {
            wait_for_all_cpus(&output, from, || format!("{:?}", handle.result()));
            from = output.0.lock().unwrap().len();
        }
    };
    let event = next();
    assert!(matches!(event, (0, Event::Restored(_))), "{event:?}");
    let event = next();
    assert!(matches!(event, (0, Event::NewGenerationId(_))), "{event:?}");
    assert_started(0);
    all_cpus_run(0);
    assert_no_problems(&text(&output, 0));
    let is_new = |from| text(&output, from).contains("Linux version");
    assert!(!is_new(0));

    let from = output.0.lock().unwrap().len();
    orders.give(RESTART);
    assert_eq!(next(), (1, Event::Reset(ResetReason::Guest)));
    assert_started(1);
    all_cpus_run(from);
    assert!(is_new(from));

    let from = output.0.lock().unwrap().len();
    assert_eq!(handle.reset(), Ok(2));
    assert_eq!(next(), (2, Event::Reset(ResetReason::Operator)));
    assert_started(2);
    // Something of the last VM can come first.
    wait_until("Linux starts again", || is_new(from));
    all_cpus_run(from);

    orders.give(POWER_OFF);
    let (_, result) = running.join();
    assert_eq!(result.unwrap(), End::PoweredOff);
    assert_no_problems(&text(&output, 0));
    assert_eq!(events.try_iter().collect::<Vec<_>>(), []);
    println!("the power is off");
}

#[test]
fn a_prepared_vm_only_continues_or_ends() {
    let files = Files::in_memory();
    let (state, next) = save_small(2, &files);
    let output = Output::default();
    let mut config = small_config(2, &output);
    let events = send_events(&mut config);
    let machine = restore(config, saved(state, &files, true)).unwrap();
    assert_eq!(machine.handle().state(), VmState::NotStarted);
    let running = Running::new(machine);
    running.wait_for_state(VmState::Prepared);

    let handle = &running.handle;
    let refused = OperationError::NotAllowed(VmState::Prepared);
    assert_eq!(handle.pause(TIMEOUT), Err(refused.clone()));
    assert_eq!(handle.reset(), Err(refused.clone()));
    let other = Files::in_memory();
    match save(handle, &other) {
        Err(SaveError::Blocked(reasons)) => {
            let codes: Vec<_> = reasons.iter().map(|reason| reason.code).collect();
            assert_eq!(codes, [Code::VmNotResumed]);
        }
        result => panic!("{result:?}"),
    }
    assert_eq!(other.state.metadata().unwrap().len(), 0);
    let not_running = PowerButtonError::NotRunning;
    assert_eq!(handle.press_power_button(), Err(not_running));
    assert_eq!(handle.ask_to_turn_off(), Err(not_running));
    let status = handle.status();
    assert_eq!(status.state, VmState::Prepared);
    assert!(!status.has_started && !handle.has_started());
    assert_eq!(
        (status.boot, status.activity, status.error),
        (0, None, None)
    );
    assert_eq!((status.vcpus.len(), status.devices.len()), (0, 0));
    // Nothing of this was an event, and the guest has not run.
    let event = events.recv_timeout(Duration::from_millis(200));
    assert_eq!(event, Err(RecvTimeoutError::Timeout));
    assert_eq!(output_of(&output), []);

    // The VM is given up, but this machine can still continue it.
    let machine = running.end();
    assert_eq!(output_of(&output), []);
    assert_eq!(machine.handle().state(), VmState::Ended);
    let running = Running::new(machine);
    running.wait_for_state(VmState::Prepared);
    running.handle.resume(TIMEOUT).unwrap();
    let status = running.handle.status();
    assert_eq!((status.state, status.boot), (VmState::Running, 0));
    assert!(status.has_started);
    // With the host bridge.
    assert_eq!((status.vcpus.len(), status.devices.len()), (2, 2));
    wait_for_output(&output, 300);
    let already = Err(OperationError::NotAllowed(VmState::Running));
    assert_eq!(running.handle.resume(TIMEOUT), already);
    // Now everything is possible.
    running.handle.pause(TIMEOUT).unwrap();
    save(&running.handle, &files).unwrap();
    running.handle.resume(TIMEOUT).unwrap();
    running.end();
    check_numbers(&output_of(&output), next);

    let events: Vec<_> = events.try_iter().collect();
    let [
        (0, Event::Restored(restored)),
        (0, Event::NewGenerationId(id)),
        (0, Event::Started { paused: false, .. }),
        (0, Event::Paused),
        (0, Event::Resumed),
    ] = &events[..]
    else {
        panic!("{events:?}");
    };
    assert_eq!(restored.missing_msrs, []);
    assert_eq!(restored.generation_id, *id);
}

/// Without a reason to wait, nobody has to resume the VM. Ending it before the start works too.
#[test]
fn a_vm_that_does_not_wait_continues_at_once() {
    let files = Files::in_memory();
    let (state, next) = save_small(1, &files);
    let output = Output::default();
    let restore = || {
        let config = small_config(1, &output);
        restore(config, saved(state.clone(), &files, false)).unwrap()
    };
    let mut machine = restore();
    assert!(machine.handle().end());
    assert_eq!(machine.run().unwrap(), End::Requested);
    assert_eq!(output_of(&output), []);
    let running = Running::new(restore());
    wait_for_output(&output, 300);
    running.end();
    check_numbers(&output_of(&output), next);
}

/// The guest was there before, so it is not as new as after a reset.
#[test]
fn a_reset_begins_with_the_kernel_of_the_restore() {
    let files = Files::in_memory();
    let (state, next) = save_small(1, &files);
    let output = Output::default();
    let running =
        Running::new(restore(small_config(1, &output), saved(state, &files, false)).unwrap());
    wait_for_output(&output, 300);
    running.handle.pause(TIMEOUT).unwrap();
    let old = output_of(&output).len();
    assert_eq!(running.handle.reset(), Ok(1));
    running.handle.resume(TIMEOUT).unwrap();
    wait_for_output(&output, old + 300);
    let mut machine = running.end();
    check_numbers(&output_of(&output)[..old], next);
    check_numbers(&output_of(&output)[old..], 1);
    // The next run turns the power on again.
    output.clear();
    machine.wait_until_unused(TIMEOUT).unwrap();
    let running = Running::new(machine);
    wait_for_output(&output, 300);
    running.end();
    check_numbers(&output_of(&output), 1);
}

/// The tables for the guest about the system: SMBIOS and ACPI. The guest does not write there.
fn tables(files: &Files) -> Vec<u8> {
    let mut tables = vec![0; 0x2_0000];
    ram_file::read(&files.ram, 0xe_0000, &mut tables);
    tables
}

/// Linux could find another serial number, and think that it is a copy.
#[test]
fn a_reset_keeps_the_identity_and_all_tables() {
    let files = Files::in_memory();
    let mut config = small_config(2, &Output::default());
    config.identity = SystemIdentity {
        uuid: Uuid::parse("00112233-4455-6677-8899-aabbccddeeff"),
        serial_number: SerialNumber::new("ds=nocloud;h=vm"),
    };
    let running = Running::new(Machine::new(host(), config).unwrap());
    wait_until("the guest runs", || running.handle.has_started());
    save(&running.handle, &files).unwrap();
    running.end();
    let state = read_state(&files.state);
    let identity = state.contents.configuration.identity.clone();
    let before = tables(&files);
    let has = |text: &[u8]| before.windows(text.len()).any(|bytes| bytes == text);
    assert!(has(b"_SM3_") && has(b"ds=nocloud;h=vm") && has(b"RSD PTR "));

    // Nobody has to tell the identity again.
    let output = Output::default();
    let config = small_config(2, &output);
    assert_ne!(config.identity, identity);
    let running = Running::new(restore(config, saved(state, &files, false)).unwrap());
    wait_for_output(&output, 300);
    for boot in 1..3 {
        assert_eq!(running.handle.reset(), Ok(boot));
        wait_until("the reset", || running.handle.status().boot == boot);
        save(&running.handle, &files).unwrap();
        assert_eq!(
            read_state(&files.state).contents.configuration.identity,
            identity
        );
        assert!(
            tables(&files) == before,
            "the tables are different after reset {boot}"
        );
    }
    running.end();
}

fn high_window(map: &AddressMap) -> AddressRange {
    let mut regions = map.regions();
    let window = regions.find(|r| r.kind == RegionKind::PciWindow && r.range.start() >= 1 << 32);
    window.expect("there is a window above 4 GiB").range
}

/// Where the 64-bit BARs are.
fn high_bars(pci: &PciState) -> Vec<u64> {
    let mut bars = Vec::new();
    for function in &pci.functions {
        let register = |index: usize| {
            let bytes = &function.registers[0x10 + 4 * index..][..4];
            u32::from_le_bytes(bytes.try_into().unwrap())
        };
        let mut index = 0;
        while index < 6 {
            let low = register(index);
            if low & 0b111 == 0b100 {
                bars.push(u64::from(register(index + 1)) << 32 | u64::from(low & !0xf));
                index += 1;
            }
            index += 1;
        }
    }
    bars
}

/// The saved VM was on a host with narrow addresses and without some features.
#[test]
fn a_reset_keeps_what_the_guest_knows_about_its_cpus_and_the_addresses() {
    const BITS: u32 = 38;
    let files = Files::in_memory();
    let (mut state, next) = save_small(2, &files);
    let host_bits = host().guest_address_bits().unwrap();
    assert!(host_bits > BITS, "NOT TESTED, {host_bits}");
    let configuration = &mut state.contents.configuration;
    let new = AddressMap::direct_boot(RAM, BITS).unwrap();
    assert_ne!(new, configuration.addresses);
    let window = high_window(&new);
    let old = std::mem::replace(&mut configuration.addresses, new);
    let old = high_window(&old);
    let mut cleared = 0;
    for vcpu in &mut configuration.vcpus {
        for entry in &mut vcpu.cpuid {
            match (entry.function, entry.index) {
                // AES, RDRAND.
                (1, _) => {
                    cleared += (entry.ecx & (1 << 25 | 1 << 30)).count_ones();
                    entry.ecx &= !(1 << 25 | 1 << 30);
                }
                (0x8000_0008, _) => entry.eax = entry.eax & !0xff | BITS,
                _ => {}
            }
        }
    }
    assert!(cleared >= 2, "NOT TESTED");
    // The revision of the microcode, and that RDCL cannot do harm. The guest reads neither.
    let mut changed = 0;
    for msr in state.contents.vcpus.iter_mut().flat_map(|v| &mut v.msrs) {
        let old = match msr.index {
            0x8b => 0x1234 << 32,
            0x10a => msr.value & !1,
            _ => continue,
        };
        changed += u32::from(old != msr.value);
        msr.value = old;
    }
    assert_eq!(changed, 4, "NOT TESTED");
    let features_of = |vcpus: &[VcpuState]| -> Vec<Msr> {
        let msrs = vcpus.iter().flat_map(|vcpu| &vcpu.msrs).copied();
        msrs.filter(|msr| [0x8b, 0xce, 0x10a].contains(&msr.index))
            .collect()
    };
    let old_features = features_of(&state.contents.vcpus);
    // The guest does not use the device, so nobody notices the new place.
    let mut moved = 0;
    for function in &mut state.contents.pci.functions {
        for index in (0..5).map(|index| 0x10 + 4 * index) {
            let bytes = &mut function.registers[index..index + 8];
            let bar = u64::from_le_bytes(bytes.try_into().unwrap());
            if bar & 0b111 == 0b100 && bar >= old.start() {
                let bar = bar - old.start() + window.start();
                bytes.copy_from_slice(&bar.to_le_bytes());
                moved += 1;
            }
        }
    }
    println!("{moved} BARs above 4 GiB");
    // Also another frequency, if the CPU can have one.
    let mut changed = state.clone();
    let clocks = &mut changed.contents.clocks;
    clocks.tsc_khz -= clocks.tsc_khz / 4;
    clocks.tsc_was_scaled = true;
    let output = Output::default();
    // Another frequency also needs another system call, now and after each reset.
    let try_restore = |state: SavedState| {
        let config = small_config(2, &output);
        let ram = files.ram.try_clone().unwrap();
        let thread = thread::spawn(move || {
            let saved = SavedVm {
                state,
                ram: &ram,
                generation_id: OnRestore::New,
                waits: false,
                time: GuestTime::Saved,
            };
            Machine::restore(restricted_host(), config, saved, &|| false).map(Running::new)
        });
        wait::join(thread, TIMEOUT)
    };
    let running = match try_restore(changed.clone()) {
        Ok(running) => {
            state = changed;
            running
        }
        Err(MachineError::NotRestored(VmNotRestored::Clocks(e))) => {
            println!("the TSC frequency is NOT TESTED: {e}");
            try_restore(state.clone()).unwrap()
        }
        Err(e) => panic!("{e}"),
    };

    wait_for_output(&output, 300);
    let mut old = None;
    let bars = high_bars(&state.contents.pci);
    for boot in 0..3 {
        if boot > 0 {
            assert_eq!(running.handle.reset(), Ok(boot));
            running.handle.resume(TIMEOUT).unwrap();
            let len = output_of(&output).len();
            wait_for_output(&output, len + 300);
        }
        // The next VM is saved too, so this reads what it really has.
        save(&running.handle, &files).unwrap();
        let now = read_state(&files.state).contents;
        assert_eq!(now.configuration, state.contents.configuration, "{boot}");
        assert_eq!(now.clocks.tsc_khz, state.contents.clocks.tsc_khz);
        assert_eq!(features_of(&now.vcpus), old_features, "{boot}");
        assert_eq!(high_bars(&now.pci), bars, "{boot}");
        for bar in &bars {
            assert!((window.start()..window.end()).contains(bar) || *bar < 1 << 32);
        }
        old.get_or_insert_with(|| output_of(&output).len());
    }
    running.end();
    check_numbers(&output_of(&output)[..old.unwrap()], next);
}

/// Counts the days from 2000 to 2099. The registers are the day, the month and the last two
/// digits of the year, in BCD.
fn day_number(registers: [u8; 3]) -> u32 {
    const DAYS: [u32; 12] = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let [day, month, year] = registers.map(|bcd| u32::from(bcd >> 4) * 10 + u32::from(bcd & 0xf));
    let months: u32 = DAYS[..month as usize - 1].iter().sum();
    let leap_days = year.div_ceil(4) + u32::from(year % 4 == 0 && month > 2);
    year * 365 + leap_days + months + day
}

#[test]
fn a_date_has_the_number_after_that_of_the_day_before() {
    for (before, after) in [
        ([0x09, 0x05, 0x27], [0x10, 0x05, 0x27]),
        ([0x19, 0x05, 0x27], [0x20, 0x05, 0x27]),
        ([0x31, 0x01, 0x27], [0x01, 0x02, 0x27]),
        ([0x28, 0x02, 0x27], [0x01, 0x03, 0x27]),
        ([0x28, 0x02, 0x28], [0x29, 0x02, 0x28]),
        ([0x29, 0x02, 0x28], [0x01, 0x03, 0x28]),
        ([0x30, 0x09, 0x29], [0x01, 0x10, 0x29]),
        ([0x31, 0x12, 0x27], [0x01, 0x01, 0x28]),
        ([0x31, 0x12, 0x28], [0x01, 0x01, 0x29]),
        ([0x31, 0x12, 0x29], [0x01, 0x01, 0x30]),
    ] {
        assert_eq!(day_number(before) + 1, day_number(after), "{before:x?}");
    }
}

/// What a reset keeps of a real machine, it also keeps of a restored one (S-L3).
#[test]
fn the_memory_with_a_battery_survives_the_save_and_the_reset() {
    const OFFSET: i32 = 86_400 * 1000;
    let files = Files::in_memory();
    let extra = || -> remote::Extra { Box::new(|vm, root, _| add_rng(vm, root)) };
    let mut first = Remote::start(Remote::create(1, OFFSET, extra()));
    first.wait_for_start();
    let write = |guest: &mut Remote, index: u8, value: u8| {
        guest.out8(0x70, index);
        guest.out8(0x71, value);
    };
    let read = |guest: &mut Remote, index: u8| {
        guest.out8(0x70, index);
        guest.in8(0x71)
    };
    write(&mut first, 0x50, 0xa5);
    let day = |guest: &mut Remote| {
        let mut date = || [7, 8, 9].map(|index| read(guest, index));
        // The date can change between two registers, but not twice.
        let mut last = date();
        loop {
            let now = date();
            if now == last {
                return day_number(now);
            }
            last = now;
        }
    };
    let before = day(&mut first);
    save(&first.handle, &files).unwrap();
    first.handle.end();
    assert_eq!(first.join().1.unwrap(), End::Requested);

    // The offset is one that nobody may use.
    let (mut config, parts) = Remote::config(1, extra());
    config.clock_offset = 0;
    let state = read_state(&files.state);
    config.ram = state.contents.configuration.ram();
    let machine = restore(config, saved(state, &files, false)).unwrap();
    let mut guest = Remote::start((machine, parts));
    for boot in 0..3 {
        if boot > 0 {
            guest.handle.reset().unwrap();
            guest.wait_for_start();
        }
        assert_eq!(read(&mut guest, 0x50), 0xa5 + boot, "{boot}");
        // It can be midnight, but not twice.
        let now = day(&mut guest);
        assert!((before..=before + 1).contains(&now), "{before} {now}");
        write(&mut guest, 0x50, 0xa6 + boot);
    }
    guest.handle.end();
    assert_eq!(guest.join().1.unwrap(), End::Requested);
}

#[test]
fn a_vm_that_cannot_continue_ends_at_once() {
    let files = Files::in_memory();
    let (mut state, _) = save_small(1, &files);
    // The preparation does not look at this.
    state.contents.rtc.offset = i128::MAX;
    let output = Output::default();
    let mut config = small_config(1, &output);
    // A reset would start another guest, so nobody is asked for it.
    config.failure_timeout = LONG;
    let events = send_events(&mut config);
    let running = Running::new(restore(config, saved(state, &files, true)).unwrap());
    running.wait_for_state(VmState::Prepared);
    let handle = running.handle.clone();
    assert_eq!(handle.resume(TIMEOUT), Err(OperationError::Ended));
    // Whoever has resumed the VM learns the reason at once.
    let result = handle.result().unwrap().unwrap_err();
    assert!(result.contains("cannot restore the VM"), "{result}");
    let (mut machine, result) = running.join();
    let error = result.unwrap_err();
    assert!(
        matches!(error, MachineError::NotRestored(VmNotRestored::Device(_))),
        "{error}"
    );
    assert!(!handle.has_started());
    machine.wait_until_unused(TIMEOUT).unwrap();
    let error = Running::new(machine).join().1.unwrap_err();
    assert!(matches!(error, MachineError::SavedVmIsGone), "{error}");
    assert_eq!(output_of(&output), []);
    assert_eq!(events.try_iter().collect::<Vec<_>>(), []);
}

/// Another start would be another guest.
#[test]
fn a_vm_that_was_given_up_is_not_started_from_its_kernel() {
    let files = Files::in_memory();
    let (state, _) = save_small(1, &files);
    let output = Output::default();
    let config = small_config(1, &output);
    let mut machine = restore(config, saved(state, &files, false)).unwrap();
    machine.wait_until_unused(TIMEOUT).unwrap();
    for _ in 0..2 {
        let result;
        (machine, result) = Running::new(machine).join();
        let error = result.unwrap_err();
        assert!(matches!(error, MachineError::SavedVmIsGone), "{error}");
    }
    assert_eq!(output_of(&output), []);
}

#[test]
fn a_configuration_for_another_vm_is_refused() {
    let files = Files::in_memory();
    let (state, _) = save_small(2, &files);
    let output = Output::default();
    let refused = |change: fn(&mut Config), text: &str| {
        let mut config = small_config(2, &output);
        change(&mut config);
        // Before the RAM is read.
        let saved = saved(state.clone(), &files, false);
        let result = Machine::restore(host(), config, saved, &|| panic!("it began"));
        let error = result.unwrap_err();
        assert!(error.to_string().contains(text), "{error}");
        error
    };
    let error = refused(
        |config| config.topology = Topology::one_package(3),
        "has 2 vCPUs, but 3 are configured",
    );
    assert!(matches!(error, MachineError::OtherTopology { .. }));
    let error = refused(|config| config.ram += 4096, "bytes of RAM, but");
    assert!(matches!(error, MachineError::OtherRam { saved: RAM, .. }));
    let error = refused(
        |config| config.boot = BootSource::Firmware(Firmware::new(vec![0; 4096])),
        "another way",
    );
    assert!(matches!(error, MachineError::OtherStart));
    let error = refused(
        |config| config.boot = BootSource::SavedFirmware { variables: None },
        "another way",
    );
    assert!(matches!(error, MachineError::OtherStart));
    let error = refused(
        |config| config.boot = BootSource::Kernel(Kernel::new(vec![0; 4096])),
        "not a valid bzImage",
    );
    assert!(matches!(error, MachineError::Boot(_)));

    let config = small_config(2, &output);
    let result = Machine::restore(host(), config, saved(state, &files, false), &|| true);
    let error = result.unwrap_err();
    assert!(
        matches!(error, MachineError::NotRestored(VmNotRestored::Canceled)),
        "{error}"
    );
}

/// The kinds of the devices and their places are compared before the devices get their states.
#[test]
fn other_ports_for_hotplug_are_refused() {
    let files = Files::in_memory();
    let output = Output::default();
    let config = |ports: &'static [u8]| {
        let mut config = small_config(1, &output);
        config.add_devices = Box::new(move |vm, root, _| {
            add_rng(vm, root)?;
            for &port in ports {
                root.add_hotplug_port(port, vec![])?;
            }
            Ok(())
        });
        config
    };
    let running = Running::new(Machine::new(host(), config(&[20, 21])).unwrap());
    wait_for_output(&output, 300);
    save(&running.handle, &files).unwrap();
    running.end();
    let state = read_state(&files.state);
    let refused = |state: &SavedState, ports, expected: u8| {
        let result = restore(config(ports), saved(state.clone(), &files, false));
        let error = result.unwrap_err();
        let MachineError::NotRestored(VmNotRestored::OtherDevice { slot }) = error else {
            panic!("{error}");
        };
        assert_eq!(slot, expected.into());
    };
    refused(&state, &[], 20);
    refused(&state, &[20], 21);
    refused(&state, &[21], 20);
    refused(&state, &[20, 22], 21);
    refused(&state, &[19, 20, 21], 19);
    refused(&state, &[20, 21, 22], 22);
    let mut other = state.clone();
    let devices = &mut other.contents.configuration.devices;
    let port = devices.iter_mut().find(|device| device.slot == 21.into());
    port.unwrap().kind = DeviceKind::RootPort;
    refused(&other, &[20, 21], 21);
    drop(restore(config(&[20, 21]), saved(state, &files, false)).unwrap());
}

/// The start fails if the host has no more memory for threads. A process of its own has the limit.
#[test]
fn without_threads_the_guest_does_not_run() {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "without_new_threads", "--ignored", "--nocapture"]);
    // Not in the same process, where the threads would leave stacks for the next ones.
    let files = Files::on_disk();
    save_small(2, &files);
    command.env(DIRECTORY, files.directory.as_ref().unwrap());
    let output = command.output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{text}\n{errors}");
    assert!(text.contains("the start has failed"), "{text}\n{errors}");
}

#[test]
#[ignore = "only for another test"]
fn without_new_threads() {
    let Some(directory) = std::env::var_os(DIRECTORY) else {
        return;
    };
    let open = |name| File::open(Path::new(&directory).join(name)).unwrap();
    let saved = SavedVm {
        state: read_state(&open("state")),
        ram: &open("ram"),
        generation_id: OnRestore::New,
        waits: false,
        time: GuestTime::Saved,
    };
    let output = Output::default();
    let mut machine = restore(small_config(2, &output), saved).unwrap();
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
    let result = machine.run();
    limit(libc::RLIM_INFINITY);
    let error = result.unwrap_err();
    let is_expected = matches!(
        error,
        MachineError::NotRestored(VmNotRestored::Vm(VmError::StartThread(_)))
    );
    assert!(is_expected, "{error}");
    machine.wait_until_unused(TIMEOUT).unwrap();
    assert_eq!(output_of(&output), []);
    println!("the start has failed");
}

/// The time that a guest calculates from its kvmclock page for this TSC, in nanoseconds.
fn time_on_page(page: [u32; 8], tsc: u64) -> i64 {
    let [
        _,
        _,
        tsc_low,
        tsc_high,
        time_low,
        time_high,
        multiplier,
        flags,
    ] = page;
    let long = |low: u32, high: u32| u64::from(high) << 32 | u64::from(low);
    let passed = u128::from(tsc - long(tsc_low, tsc_high));
    let shift = flags as u8 as i8;
    let passed = if shift < 0 {
        passed >> shift.unsigned_abs()
    } else {
        passed << shift
    };
    let passed = (passed * u128::from(multiplier)) >> 32;
    long(time_low, time_high).cast_signed() + passed as i64
}

/// KVM writes the kvmclock pages of all vCPUs again when one runs for the first time. In a VM whose TSC
/// is scaled, the time would then go back by 1 of 2,899,999 of the time since the reset. `clock.rs` has the
/// same test for the restore itself.
#[test]
fn a_vcpu_that_runs_late_after_a_reset_does_not_move_the_clock() {
    const KHZ: u32 = 2_900_000;
    /// Without the prevention, the clock goes back by 690 ns.
    const LATE: Duration = Duration::from_secs(2);
    const LIMIT: i64 = 10;
    const MSR_KVMCLOCK: u32 = 0x4b56_4d01;
    const PAGE: u32 = 0x9000;
    const FLAG: u32 = 0xa000;

    fn page(guest: &mut Remote) -> [u32; 8] {
        std::array::from_fn(|i| guest.read(PAGE + 4 * i as u32))
    }

    let first = Remote::new(2);
    let files = Files::in_memory();
    save(&first.handle, &files).unwrap();
    first.handle.end();
    assert!(matches!(first.join().1, Ok(End::Requested)));

    let mut state = read_state(&files.state);
    let clocks = &mut state.contents.clocks;
    (clocks.tsc_khz, clocks.tsc_was_scaled) = (KHZ, true);
    let (config, parts) = Remote::config(2, remote::nothing());
    let restored = thread::scope(|scope| {
        // The resets have to be possible with the restrictions.
        let machine = scope.spawn(|| {
            let host = restricted_host();
            Machine::restore(host, config, saved(state, &files, false), &|| false)
                .map(|machine| Remote::start((machine, parts)))
        });
        machine.join().unwrap()
    });
    let mut guest = match restored {
        Ok(guest) => guest,
        Err(MachineError::NotRestored(VmNotRestored::Clocks(e))) => {
            eprintln!("NOT TESTED, this host cannot scale the TSC: {e}");
            return;
        }
        Err(e) => panic!("{e}"),
    };
    wait_until("the VM continues", || {
        guest.handle.state() == VmState::Running
    });
    for boot in 1..=2 {
        assert_eq!(guest.handle.reset(), Ok(boot));
        guest.wait_for_start();
        guest.write_msr(MSR_KVMCLOCK, PAGE | 1);
        // mov ax, 0xa00; mov ds, ax; inc word ptr [0]; cli; hlt
        for (i, code) in [0x8e0a_00b8, 0x0006_ffd8, 0x90f4_fa00]
            .into_iter()
            .enumerate()
        {
            guest.write(0x8000 + 4 * i as u32, code);
        }
        guest.write(FLAG, 0);
        // x2APIC mode.
        guest.write_msr(0x1b, 0xfee0_0d00);
        guest.write_msr(0x80f, 0x1ff);
        let before = page(&mut guest);
        thread::sleep(LATE);
        // KVM can write the same again, which only changes the version at the start.
        assert_eq!(
            page(&mut guest)[1..],
            before[1..],
            "only the first run changes the time"
        );
        // INIT and SIPI to the other vCPU.
        guest.write_msr(0x830, 0xc_4500);
        guest.write_msr(0x830, 0xc_4608);
        let start = Instant::now();
        while guest.read(FLAG) == 0 {
            assert!(start.elapsed() < TIMEOUT, "the other vCPU does not run");
        }
        // The guest accesses a port all the time, so its page is written soon.
        thread::sleep(Duration::from_millis(10));
        let after = page(&mut guest);
        let tsc = u64::from(after[3]) << 32 | u64::from(after[2]);
        let tsc = tsc.max(u64::from(before[3]) << 32 | u64::from(before[2]));
        let change = time_on_page(after, tsc) - time_on_page(before, tsc);
        println!("reset {boot}: {change} ns");
        assert!(change.abs() <= LIMIT, "reset {boot}: {change} ns");
    }
    guest.handle.end();
    assert!(matches!(guest.join().1, Ok(End::Requested)));
}
