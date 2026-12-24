//! Resets of a machine on the real KVM (S-L3, S-V6, S-A4).

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tivisor::bus::ConfigChange;
use tivisor::config_space::{ConfigSpace, Decoding, Identity};
use tivisor::control::{Event, ResetReason};
use tivisor::host::Host;
use tivisor::linux::BootError;
use tivisor::machine::{Config, End, Machine, MachineError};
use tivisor::pci::{IoCompletion, PciFunction, PciRoot, SlowOperations};
use tivisor::topology::Topology;
use tivisor::vm::RamAllocation;

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/remote.rs"]
mod remote;
#[path = "common/pci.rs"]
#[expect(dead_code, reason = "another test uses the rest")]
mod test_device;
use boot::{READY, kernel, program_output, reboot_initramfs};
use remote::{Output, RAM, Remote, TIMEOUT, nothing, ram};
use test_device::TestDevice;

const CONFIG_ADDRESS: u16 = 0xcf8;
const RESET_CONTROL: u16 = 0xcf9;
const CONFIG_DATA: u16 = 0xcfc;
const KEYBOARD: u16 = 0x64;
const PM1_ENABLE: u16 = 0x602;
const PM1_CONTROL_HIGH: u8 = 0x05;
const PM_TIMER: u16 = 0x608;
const COM1: u16 = 0x3f8;

/// Turns the power off and checks how the machine ended.
fn power_off(guest: Remote) -> Machine {
    // SLP_EN and the sleep type 0, in the upper byte of the control register.
    guest.last_out8(0x600 + u16::from(PM1_CONTROL_HIGH), 0x20);
    let (machine, result, _) = guest.join();
    assert_eq!(result.unwrap(), End::PoweredOff);
    machine
}

fn cmos(guest: &mut Remote, register: u8) -> u8 {
    guest.out8(0x70, register);
    guest.in8(0x71)
}

fn set_cmos(guest: &mut Remote, register: u8, value: u8) {
    guest.out8(0x70, register);
    guest.out8(0x71, value);
}

fn pci_config(guest: &mut Remote, slot: u32, register: u32) -> u32 {
    guest.out32(CONFIG_ADDRESS, 1 << 31 | slot << 11 | register);
    guest.in32(CONFIG_DATA)
}

fn set_pci_config(guest: &mut Remote, slot: u32, register: u32, value: u32) {
    guest.out32(CONFIG_ADDRESS, 1 << 31 | slot << 11 | register);
    guest.out32(CONFIG_DATA, value);
}

/// The port and the value that the ACPI tables give for a reset, as the guest finds them.
fn acpi_reset(guest: &mut Remote) -> (u16, u8) {
    const RSDP: u32 = 0xe_0000;
    assert_eq!(guest.read(RSDP), u32::from_le_bytes(*b"RSD "));
    let xsdt = guest.read(RSDP + 24);
    let fadt = guest.read(xsdt + 36);
    assert_eq!(guest.read(fadt), u32::from_le_bytes(*b"FACP"));
    assert_ne!(guest.read(fadt + 112) & 1 << 10, 0, "RESET_REG_SUP");
    // I/O space, 8 bits, accessed as a byte.
    assert_eq!(guest.read(fadt + 116), 0x0100_0801);
    assert_eq!(guest.read(fadt + 124), 0);
    let port = guest.read(fadt + 120);
    (port.try_into().unwrap(), guest.read(fadt + 128) as u8)
}

/// After the request, `Remote` accepts nothing from the guest but a new start.
#[test]
fn every_way_to_reset_works() {
    let mut guest = Remote::new(2);
    let (port, value) = acpi_reset(&mut guest);
    // What does not ask for a reset.
    guest.out8(RESET_CONTROL, 0x02);
    for value in [0xff, 0x00, 0xf0, 0xd1] {
        guest.out8(KEYBOARD, value);
    }
    guest.out32(KEYBOARD, 0xfefe_fefe);
    assert_eq!(guest.in8(KEYBOARD), 0xff);

    guest.last_out8(port, value);
    guest.wait_for_start();
    assert_eq!(guest.in8(RESET_CONTROL), 0);
    guest.out8(RESET_CONTROL, 0x02);
    guest.last_out8(RESET_CONTROL, 0x06);
    guest.wait_for_start();
    guest.last_out8(KEYBOARD, 0xfe);
    guest.wait_for_start();
    guest.triple_fault();
    guest.wait_for_start();
    assert!(guest.handle.reset());
    guest.wait_for_start();

    use ResetReason::{Guest, Operator, TripleFault};
    for reason in [Guest, Guest, Guest, TripleFault, Operator] {
        assert_eq!(guest.event().0, Event::Reset(reason));
    }
    let statistics = guest.handle.reset_statistics();
    assert_eq!((statistics.count, statistics.last), (5, Some(Operator)));
    let record = statistics.last_triple_fault.unwrap();
    assert!(
        record.starts_with("vCPU 0 stopped: triple fault"),
        "{record}"
    );
    power_off(guest);
}

/// Changes everything that a guest can change, and compares it after a reset.
#[test]
fn a_reset_keeps_and_initializes_what_the_specification_says() {
    const CLOCK_OFFSET: i32 = 1_000_000;
    const PATTERN: u32 = 0x5a5a_a5a5;
    const KVM_CLOCK: u32 = 0x4b56_4d01;
    const TSC: u32 = 0x10;
    const LAPIC_SVR: u32 = 0xfee0_00f0;
    const IOAPIC: u32 = 0xfec0_0000;

    // All RAM of every new VM is zero before the kernel is loaded.
    let checked = Arc::new(AtomicU32::new(0));
    let count = Arc::clone(&checked);
    let guest = Remote::create(
        1,
        CLOCK_OFFSET,
        Box::new(move |vm, root, _| {
            let mut data = vec![0; 1 << 20];
            for (start, len) in ram(vm.address_map()) {
                let mut done = 0;
                while done < len {
                    let part = data.len().min((len - done) as usize);
                    vm.read_ram(start + done, &mut data[..part])?;
                    let old = data[..part].iter().position(|b| *b != 0);
                    if let Some(i) = old {
                        return Err(format!("old data at {:#x}", start + done + i as u64).into());
                    }
                    done += part as u64;
                }
            }
            count.fetch_add(1, Ordering::Relaxed);
            TestDevice::add_two(root);
            Ok(())
        }),
    );
    let mut guest = Remote::start(guest);
    guest.wait_for_start();

    // What the guest can see, for the initial values.
    let look = |guest: &mut Remote| {
        guest.write(IOAPIC, 0x18); // input 4
        let ioapic = guest.read(IOAPIC + 0x10);
        guest.out8(0x70, 0x0b);
        [
            guest.read(LAPIC_SVR),
            ioapic,
            guest.in32(0x600),
            guest.in8(RESET_CONTROL).into(),
            guest.in8(COM1 + 7).into(),
            guest.in8(COM1 + 3).into(),
            guest.in8(0x71).into(),
            cmos(guest, 0x0f).into(),
            pci_config(guest, 0, 0x60),
            pci_config(guest, 5, 0x04),
            pci_config(guest, 5, 0x10),
            pci_config(guest, 5, 0x18),
            pci_config(guest, 5, 0x3c),
            guest.read_msr(0x2ff), // MTRRs
        ]
    };
    let initial = look(&mut guest);

    for address in [0x500, 0x9_f000, 0xf_f000, 0x10_0000, RAM as u32 - 4] {
        guest.write(address, PATTERN);
        assert_eq!(guest.read(address), PATTERN);
    }
    let (rsdp, zero_page) = (guest.read(0xe_0000), guest.read(0x2000 + 0x1f1));
    guest.write(0xe_0000, PATTERN);
    guest.write(LAPIC_SVR, 0x1ff);
    guest.write(IOAPIC, 0x18);
    guest.write(IOAPIC + 0x10, 0x31);
    guest.out8(PM1_ENABLE + 1, 1);
    guest.out8(RESET_CONTROL, 0x02);
    guest.out8(COM1 + 7, 0x77);
    guest.out8(COM1 + 3, 0x03);
    set_cmos(&mut guest, 0x0b, 0x06);
    set_cmos(&mut guest, 0x0f, 0x0a);
    set_cmos(&mut guest, 0x40, 0x99);
    set_cmos(&mut guest, 0x7f, 0x98);
    set_pci_config(&mut guest, 5, 0x10, 0xd000_0000);
    set_pci_config(&mut guest, 5, 0x18, 0xffff_ffff);
    set_pci_config(&mut guest, 5, 0x04, 0x0000_0002);
    set_pci_config(&mut guest, 5, 0x3c, 0x0000_000b);
    set_pci_config(&mut guest, 0, 0x60, 0);
    guest.write_msr(0x2ff, 0);
    let changed = look(&mut guest);
    for (i, (a, b)) in initial.iter().zip(changed).enumerate() {
        assert_ne!(*a, b, "value {i} was not changed");
    }

    // Set the date to the year 2100 and leave the time alone.
    set_cmos(&mut guest, 0x0b, 0x02);
    set_cmos(&mut guest, 0x09, 0x00);
    set_cmos(&mut guest, 0x32, 0x21);

    // Clocks that go on would be ahead of the time since the reset by this much.
    std::thread::sleep(Duration::from_millis(300));
    for byte in b"one " {
        guest.out8(COM1, *byte);
    }
    // More than a century.
    guest.write_msr_high(TSC, 1 << 30);
    assert!(guest.read_msr_high(TSC) >= 1 << 30);
    guest.last_out8(RESET_CONTROL, 0x06);
    guest.wait_for_start();
    let (_, reset_at) = guest.event();

    // A new clock cannot show more than the time since the reset, whatever the load is.
    let ticks = guest.in32(PM_TIMER);
    let limit = reset_at.elapsed();
    let time = Duration::from_nanos(u64::from(ticks) * 1_000_000_000 / 3_579_545);
    assert!(time <= limit, "PM timer {time:?}, {limit:?}");
    guest.write_msr(KVM_CLOCK, 0x8001);
    let time = u64::from(guest.read(0x8010)) | u64::from(guest.read(0x8014)) << 32;
    let limit = reset_at.elapsed();
    let time = Duration::from_nanos(time);
    assert!(
        !time.is_zero() && time <= limit,
        "kvmclock {time:?}, {limit:?}"
    );
    assert!(guest.read_msr_high(TSC) < 1 << 30);

    assert_eq!(look(&mut guest), initial);
    for address in [0x500, 0x9_f000, 0xf_f000, 0x10_0000, RAM as u32 - 4] {
        assert_eq!(guest.read(address), 0, "{address:#x}");
    }
    assert_eq!(guest.read(0xe_0000), rsdp);
    assert_eq!(guest.read(0x2000 + 0x1f1), zero_page);
    assert_eq!(checked.load(Ordering::Relaxed), 2);

    // Kept: the memory of the clock, its date, and the output.
    assert_eq!(cmos(&mut guest, 0x40), 0x99);
    assert_eq!(cmos(&mut guest, 0x7f), 0x98);
    assert_eq!([cmos(&mut guest, 0x32), cmos(&mut guest, 0x09)], [0x21, 0]);
    for byte in b"two" {
        guest.out8(COM1, *byte);
    }
    assert_eq!(*guest.output.0.lock().unwrap(), b"one two");
    power_off(guest);
}

/// After 10 resets at once, each one costs a second. The operator can always reset.
#[test]
fn a_guest_cannot_reset_as_often_as_it_likes() {
    let mut guest = Remote::new(1);
    let begin = Instant::now();
    let mut starts = Vec::new();
    for _ in 0..13 {
        guest.last_out8(KEYBOARD, 0xfe);
        starts.push(guest.wait_for_start() - begin);
    }
    println!("{starts:?}");
    // Only the lower limits do not depend on the load.
    for (i, seconds) in [(10, 1), (11, 2), (12, 3)] {
        assert!(starts[i] >= Duration::from_secs(seconds), "{starts:?}");
    }
    // The operator can see the delays. On a slow host, they begin later.
    while guest.handle.delay_statistics().count == 0 {
        assert!(starts.len() < 100);
        guest.last_out8(KEYBOARD, 0xfe);
        starts.push(guest.wait_for_start() - begin);
    }
    let delays = guest.handle.delay_statistics();
    assert!(!delays.total.is_zero());
    // The operator does not wait. With the limit, this would take 100 s.
    let begin = Instant::now();
    for _ in 0..100 {
        assert!(guest.handle.reset());
        guest.wait_for_start();
    }
    println!("100 resets by the operator took {:?}", begin.elapsed());
    let count = guest.handle.reset_statistics().count;
    assert_eq!(count, starts.len() as u64 + 100);
    assert_eq!(guest.handle.delay_statistics(), delays);
    power_off(guest);
}

/// Starts the other vCPUs, which then execute `code` in real mode. The first byte of the
/// code is at 0x8000.
fn start_others(guest: &mut Remote, code: &[u8]) {
    for (address, bytes) in (0x8000..).step_by(4).zip(code.chunks(4)) {
        let mut word = [0x90; 4];
        word[..bytes.len()].copy_from_slice(bytes);
        guest.write(address, u32::from_le_bytes(word));
    }
    // x2APIC mode, then INIT and SIPI to all others.
    let base = guest.read_msr(0x1b);
    guest.write_msr(0x1b, base | 1 << 10);
    guest.write_msr(0x80f, 0x1ff);
    guest.write_msr(0x830, 0xc_4500);
    guest.write_msr(0x830, 0xc_4608);
}

/// Several vCPUs and the operator ask for different things at the same time. The machine
/// ends each time, and for a reason that is one of them.
#[test]
fn every_combination_of_requests_ends_the_machine() {
    // The vCPUs begin at almost the same time.
    const RESET: &[u8] = &[0xba, 0xf9, 0x0c, 0xb0, 0x06, 0xee]; // mov dx, 0xcf9; mov al, 6; out dx, al
    const POWER_OFF: &[u8] = &[0xba, 0x05, 0x06, 0xb0, 0x20, 0xee]; // the same for 0x605 and 0x20
    const TRIPLE_FAULT: &[u8] = &[0x0f, 0x01, 0x1e, 0x00, 0x90, 0xcc]; // lidt [0x9000]; int3
    const LOOP: &[u8] = &[0xeb, 0xfe]; // jmp to itself
    // Even IDs do the first thing and odd IDs the second. The APIC ID comes from CPUID.
    let either = |even: &[u8], odd: &[u8]| {
        let mut code = vec![
            0x66, 0xb8, 1, 0, 0, 0, // mov eax, 1
            0x0f, 0xa2, // cpuid
            0x66, 0x0f, 0xba, 0xe3, 24, // bt ebx, 24
            0x72, 0x08, // jc to the second
        ];
        for part in [even, odd] {
            let start = code.len();
            code.extend(part);
            code.resize(start + 8, 0xf4); // hlt
            code[start + 6..].copy_from_slice(LOOP);
        }
        code
    };
    let kinds = [RESET, POWER_OFF, TRIPLE_FAULT, LOOP];
    let mut random = 0x1234_5678_9abc_def1_u64;
    let mut random = move |limit: u64| {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        (random >> 8) % limit
    };
    let mut counts = [0; 5];
    for round in 0..256 {
        let (even, odd) = (round % 4, round / 4 % 4);
        let mut guest = Remote::new(5);
        start_others_later(&mut guest, &either(kinds[even], kinds[odd]));
        std::thread::sleep(Duration::from_micros(random(1000)));
        // If the vCPUs do nothing, the action causes a reset, and this waits for it.
        let alone = (even, odd) == (3, 3);
        let action = if alone { 1 + random(2) * 2 } else { random(4) };
        match action {
            0 => guest.handle.end(),
            1 => {
                guest.handle.reset();
            }
            2 => {
                guest.handle.press_power_button();
            }
            _ => guest.triple_fault(),
        }
        if alone {
            guest.event();
        }
        // Sometimes this is longer than a reset.
        let limit = 1 << random(17);
        std::thread::sleep(Duration::from_micros(random(limit)));
        if action == 1 && random(2) == 0 {
            // During the reset, or after it.
            guest.handle.press_power_button();
        }
        let handle = guest.handle.clone();
        handle.end();
        let (_machine, result, _) = guest.join();
        match result.unwrap_or_else(|e| panic!("round {round}: {e}")) {
            End::PoweredOff => {
                assert!([even, odd].contains(&1));
                counts[0] += 1;
            }
            End::Requested => counts[1] += 1,
        }
        let statistics = handle.reset_statistics();
        match statistics.last {
            Some(ResetReason::Guest) => {
                assert!([even, odd].contains(&0));
                counts[2] += 1;
            }
            Some(ResetReason::TripleFault) => counts[3] += 1,
            Some(ResetReason::Operator) => {
                assert_eq!(action, 1);
                counts[4] += 1;
            }
            None => assert_eq!(statistics.count, 0),
        }
        // Nobody waits for a machine that has ended.
        assert!(!handle.press_power_button());
        assert!(!handle.reset());
        handle.end();
    }
    println!("power off, end, reset by the guest, triple fault, operator: {counts:?}");
    assert!(counts.iter().all(|&n| n > 0), "{counts:?}");
}

/// As `start_others`, but does not wait until the last command is done, because the VM can
/// have ended then.
fn start_others_later(guest: &mut Remote, code: &[u8]) {
    start_others(guest, &[0xeb, 0xfe]);
    for (address, bytes) in (0x8000..).step_by(4).zip(code.chunks(4)).skip(1) {
        let mut word = [0x90; 4];
        word[..bytes.len()].copy_from_slice(bytes);
        guest.write(address, u32::from_le_bytes(word));
    }
    guest.last_write(0x8000, u32::from_le_bytes(code[..4].try_into().unwrap()));
}

/// The power is turned on again, and the machine can still be reset.
#[test]
fn the_power_can_be_turned_on_again() {
    let mut guest = Remote::new(2);
    set_cmos(&mut guest, 0x40, 0x42);
    guest.last_out8(KEYBOARD, 0xfe);
    guest.wait_for_start();
    guest.last_out8(0x605, 0x20);
    let (machine, result, parts) = guest.join();
    assert_eq!(result.unwrap(), End::PoweredOff);
    // A request to end counts only for a machine that runs or will run.
    machine.handle().end();
    let mut guest = Remote::start((machine, parts));
    guest.wait_for_start();
    assert_eq!(cmos(&mut guest, 0x40), 0x42);
    guest.last_out8(KEYBOARD, 0xfe);
    guest.wait_for_start();
    assert_eq!(guest.handle.reset_statistics().count, 2);
    power_off(guest);
}

#[test]
fn a_machine_can_be_ended_before_it_runs() {
    let (machine, parts) = Remote::create(1, 0, nothing());
    let handle = machine.handle();
    assert!(!handle.reset() && !handle.press_power_button());
    handle.end();
    let (machine, result, parts) = Remote::start((machine, parts)).join();
    assert_eq!(result.unwrap(), End::Requested);
    let mut guest = Remote::start((machine, parts));
    guest.wait_for_start();
    power_off(guest);
}

/// The next VM reaches the state that the operator asked for, and not the last one.
#[test]
fn the_power_button_works_after_a_reset() {
    let mut guest = Remote::new(1);
    for _ in 0..5 {
        assert!(guest.handle.reset());
        // This waits for the next VM, or presses the button of the last one.
        assert!(guest.handle.press_power_button());
        guest.wait_for_start();
    }
    assert!(guest.handle.press_power_button());
    assert_ne!(guest.in32(0x600) & 1 << 8, 0);
    power_off(guest);
}

/// Something that the caller controls prevents the next VM.
#[test]
fn a_failed_reset_can_be_tried_again() {
    let mut calls = 0;
    let extra = Box::new(move |_: &_, _: &mut _, _: &mut _| {
        calls += 1;
        if calls == 2 {
            return Err("not now".into());
        }
        Ok(())
    });
    let mut guest = Remote::start(Remote::create(2, 0, extra));
    guest.wait_for_start();
    set_cmos(&mut guest, 0x40, 0x42);
    guest.last_out8(KEYBOARD, 0xfe);
    let handle = guest.handle.clone();
    let (machine, result, parts) = guest.join();
    let error = result.unwrap_err();
    assert_eq!(error.to_string(), "cannot add a device: not now");
    assert!(!handle.reset());

    let mut guest = Remote::start((machine, parts));
    guest.wait_for_start();
    assert_eq!(cmos(&mut guest, 0x40), 0x42);
    assert_eq!(guest.handle.reset_statistics().count, 1);
    power_off(guest);
}

/// The old VM would still exist in KVM, and something could write to its RAM.
#[test]
fn there_is_no_second_vm_while_the_first_is_in_use() {
    let line = Arc::new(Mutex::new(None));
    let keep = Arc::clone(&line);
    let extra = Box::new(move |vm: &tivisor::vm::Vm, _: &mut _, _: &mut _| {
        *keep.lock().unwrap() = vm.interrupts().line(5);
        Ok(())
    });
    let mut guest = Remote::start(Remote::create(1, 0, extra));
    guest.wait_for_start();
    guest.last_out8(KEYBOARD, 0xfe);
    let (mut machine, result, _parts) = guest.join();
    assert!(matches!(result, Err(MachineError::StillInUse)));
    assert!(matches!(machine.run(), Err(MachineError::StillInUse)));
}

/// A vCPU waits for the I/O of a device that never finishes.
#[test]
fn a_reset_does_not_wait_for_io() {
    const COMMAND: u32 = 4;
    const BUS_MASTER: u32 = 1 << 2;
    struct Busy(Mutex<ConfigSpace>, Mutex<Sender<IoCompletion>>);
    impl PciFunction for Busy {
        fn config_read(&self, offset: usize, data: &mut [u8]) {
            self.0.config_read(offset, data);
        }
        fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
            self.0.config_write(offset, data)
        }
        fn decoding(&self) -> Decoding {
            self.0.decoding()
        }
        fn bus_master_disabled(&self, _: &mut SlowOperations, io: IoCompletion) {
            self.1.lock().unwrap().send(io).unwrap();
        }
    }
    let (sender, in_flight) = channel();
    let extra = Box::new(move |_: &_, root: &mut PciRoot, _: &mut _| {
        let space = Mutex::new(ConfigSpace::new(&Identity::default()));
        root.add(5, Arc::new(Busy(space, Mutex::new(sender.clone()))))?;
        Ok(())
    });
    let mut guest = Remote::start(Remote::create(2, 0, extra));
    guest.wait_for_start();
    let mut old = Vec::new();
    for reset in [true, true, false] {
        set_pci_config(&mut guest, 5, COMMAND, BUS_MASTER);
        guest.out32(CONFIG_ADDRESS, 1 << 31 | 5 << 11 | COMMAND);
        guest.last_out32(CONFIG_DATA, 0);
        // It stays unfinished, also while the next VM runs.
        old.push(in_flight.recv_timeout(TIMEOUT).unwrap());
        if reset {
            assert!(guest.handle.reset());
            guest.wait_for_start();
        }
    }
    guest.handle.end();
    assert_eq!(guest.join().1.unwrap(), End::Requested);
    old.into_iter().for_each(IoCompletion::complete);
}

/// An error on one vCPU is reported, although the operator asks for a reset.
#[test]
fn an_error_is_not_a_reset() {
    struct Broken;
    impl tivisor::bus::Device for Broken {
        fn read(&self, _: u64, _: &mut [u8]) -> Option<tivisor::bus::ConfigChange> {
            panic!("expected in this test")
        }
        fn write(&self, _: u64, _: &[u8]) -> Option<tivisor::bus::ConfigChange> {
            None
        }
    }
    let extra = Box::new(|_: &_, _: &mut _, editor: &mut tivisor::bus::BusEditor| {
        editor.add_ports(0x300, 1, Arc::new(Broken))?;
        Ok(())
    });
    let mut guest = Remote::start(Remote::create(3, 0, extra));
    guest.wait_for_start();
    guest.last_in8(0x300);
    let (_, result, _) = guest.join();
    let error = result.unwrap_err();
    assert!(matches!(error, MachineError::Failed(_)), "{error}");
    assert_eq!(error.to_string(), "the thread of vCPU 0 panicked");
}

/// The guest must not fill the log of the host with resets either. The warning goes to the
/// standard error of the process, so this test runs itself in another one.
#[test]
fn a_warning_about_the_guest_is_not_repeated_after_a_reset() {
    const INNER: &str = "TIVISOR_TEST_INNER";
    if std::env::var_os(INNER).is_some() {
        let mut guest = Remote::new(1);
        for _ in 0..3 {
            guest.out8(0x605, 0x20 | 1 << 2);
            guest.last_out8(KEYBOARD, 0xfe);
            guest.wait_for_start();
        }
        power_off(guest);
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "--nocapture"])
        .arg("a_warning_about_the_guest_is_not_repeated_after_a_reset")
        .env(INNER, "1")
        .output()
        .unwrap();
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{errors}");
    assert_eq!(errors.matches("sleep type 1").count(), 1, "{errors}");
}

#[test]
fn a_wrong_configuration_is_found_before_the_start() {
    let error = |change: fn(&mut Config)| {
        let mut config = Config {
            topology: Topology::one_package(1),
            ram: RAM,
            ram_allocation: RamAllocation::OnDemand,
            kernel: remote::image(),
            initramfs: Vec::new(),
            command_line: Vec::new(),
            serial: Box::new(Output::default()),
            clock_offset: 0,
            add_devices: nothing(),
            on_event: Box::new(|_| {}),
        };
        change(&mut config);
        let result = Machine::new(Host::open().unwrap(), config);
        result.map(|_| ()).unwrap_err()
    };
    use MachineError::{Boot, Layout, Vm};
    let result = error(|c| c.ram = 12345);
    assert!(matches!(result, Layout(_)), "{result}");
    let result = error(|c| c.topology = Topology::one_package(0));
    assert!(matches!(result, Vm(_)), "{result}");
    let result = error(|c| c.kernel.clear());
    assert!(
        matches!(result, Boot(BootError::InvalidKernel(_))),
        "{result}"
    );
}

/// Linux with 4 vCPUs restarts itself several times in the way that `option` selects.
fn linux_reboots(option: &str, reason: ResetReason) {
    const RESETS: usize = 3;
    let output = Output::default();
    let (sender, events) = std::sync::mpsc::channel();
    let command_line = format!("console=ttyS0 panic=-1 {option}");
    let config = Config {
        topology: Topology::one_package(4),
        ram: 256 << 20,
        ram_allocation: RamAllocation::OnDemand,
        kernel: kernel(),
        initramfs: reboot_initramfs(),
        command_line: command_line.into_bytes(),
        serial: Box::new(output.clone()),
        clock_offset: 0,
        add_devices: nothing(),
        on_event: Box::new(move |event| {
            // This depends on the host.
            if !matches!(event, Event::HugePagesMissing(_)) {
                sender.send(event).unwrap();
            }
        }),
    };
    let mut machine = Machine::new(Host::open().unwrap(), config).unwrap();
    let handle = machine.handle();
    let thread = std::thread::spawn(move || machine.run());
    for _ in 0..RESETS {
        let event = events.recv_timeout(TIMEOUT);
        let text = || String::from_utf8_lossy(&output.0.lock().unwrap()).into_owned();
        assert_eq!(event, Ok(Event::Reset(reason)), "{option}:\n{}", text());
    }
    handle.end();
    let end = thread.join().unwrap().unwrap();
    assert_eq!(end, End::Requested);
    let text = String::from_utf8_lossy(&output.0.lock().unwrap()).into_owned();
    let count = |part: &str| text.matches(part).count();
    let program = program_output(&text);
    let ready = program.matches(&format!("....{READY}")).count();
    assert!(ready >= RESETS, "{text}");
    assert!(count("smp: Brought up 1 node, 4 CPUs") >= RESETS, "{text}");
    for problem in [
        "Kernel panic",
        "WARNING:",
        "BUG:",
        "ACPI Error",
        "ACPI BIOS",
    ] {
        assert_eq!(count(problem), 0, "{problem} in:\n{text}");
    }
}

#[test]
fn linux_restarts_with_the_acpi_register() {
    linux_reboots("reboot=a", ResetReason::Guest);
}

#[test]
fn linux_restarts_with_port_0xcf9() {
    linux_reboots("reboot=p", ResetReason::Guest);
}

#[test]
fn linux_restarts_with_the_keyboard_controller() {
    linux_reboots("reboot=k", ResetReason::Guest);
}

#[test]
fn linux_restarts_with_a_triple_fault() {
    linux_reboots("reboot=t", ResetReason::TripleFault);
}
