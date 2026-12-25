//! Resets of a machine on the real KVM (S-L3, S-V6, S-A4).

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tivisor::bus::{BusEditor, ConfigChange, Device};
use tivisor::config_space::{Bar, BarKind, ConfigSpace, Decoding, Identity};
use tivisor::control::{Event, ResetReason, VcpuThread};
use tivisor::host::Host;
use tivisor::linux::BootError;
use tivisor::machine::{
    Config, DeviceError, End, Machine, MachineError, OperationError, PowerButtonError, VmState,
};
use tivisor::pci::{
    FailureReporter, IoCompletion, PciFunction, PciRoot, SlowOperations, StopCompletion,
};
use tivisor::topology::Topology;
use tivisor::vm::RamAllocation;

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/linux_events.rs"]
mod linux_events;
#[path = "common/remote.rs"]
mod remote;
#[path = "common/stuck.rs"]
mod stuck;
#[path = "common/pci.rs"]
#[expect(dead_code, reason = "another test uses the rest")]
mod test_device;
#[path = "common/wait.rs"]
mod wait;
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
    guest.handle.reset().unwrap();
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
    /// A host that needs less than half a second for a reset reaches the limit after 20.
    const MOST: usize = 40;
    const BY_OPERATOR: u32 = 20;
    let mut guest = Remote::new(1);
    let begin = Instant::now();
    // When the guest asked for each reset, and when it had started again.
    let mut resets = Vec::new();
    // The operator can see the delays. On a slow host, they begin later, or never.
    while resets.len() < 13 || (guest.handle.delay_statistics().count == 0 && resets.len() < MOST) {
        let request = begin.elapsed();
        guest.last_out8(KEYBOARD, 0xfe);
        resets.push((request, guest.wait_for_start() - begin));
    }
    println!("{resets:?}");
    // This is true at any speed of the host. If each reset takes longer than a second, the
    // guest never has to wait.
    for (i, (request, _)) in resets.iter().enumerate() {
        for ((_, start), count) in resets[i..].iter().zip(1u64..) {
            let least = Duration::from_secs(count.saturating_sub(10));
            assert!(*start - *request >= least, "{count} from {i}: {resets:?}");
        }
    }
    let delays = guest.handle.delay_statistics();
    // The operator does not wait.
    let begin = Instant::now();
    for _ in 0..BY_OPERATOR {
        guest.handle.reset().unwrap();
        guest.wait_for_start();
    }
    let time = begin.elapsed() / BY_OPERATOR;
    println!("a reset by the operator took {time:?}, delays of the guest: {delays:?}");
    if delays.count == 0 {
        // All resets of the guest took as long as the limit wants. Without a delay, only a slow
        // host can be the reason.
        assert!(time > Duration::from_millis(100), "a delay is not counted");
    } else {
        assert!(!delays.total.is_zero());
    }
    let count = guest.handle.reset_statistics().count;
    assert_eq!(count, resets.len() as u64 + u64::from(BY_OPERATOR));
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
    const LIMIT: Duration = Duration::from_secs(300);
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
    let begin = Instant::now();
    for round in 0..256 {
        // Every kind of end has happened then, whatever the load is.
        if round >= 32 && begin.elapsed() > LIMIT {
            println!("stopped after {round} rounds");
            break;
        }
        let (even, odd) = (round % 4, round / 4 % 4);
        let mut guest = Remote::new(5);
        start_others_later(&mut guest, &either(kinds[even], kinds[odd]));
        // On a busy host, the vCPUs are often too late to do anything. In these rounds, only
        // one thing can happen, and the test waits for it.
        let only = match (even, odd) {
            _ if round / 16 % 4 != 1 => None,
            (0, 0 | 3) | (3, 0) => Some((2, Some(ResetReason::Guest))),
            (2, 2 | 3) | (3, 2) => Some((3, Some(ResetReason::TripleFault))),
            (3, 3) => Some((4, Some(ResetReason::Operator))),
            (1, 1 | 3) | (3, 1) => Some((0, None)),
            _ => None,
        };
        if let Some((kind, reset)) = only {
            if (even, odd) == (3, 3) {
                guest.handle.reset().unwrap();
            }
            let end = if let Some(reason) = reset {
                assert_eq!(guest.event().0, Event::Reset(reason));
                assert!(guest.handle.end());
                counts[1] += 1;
                End::Requested
            } else {
                End::PoweredOff
            };
            assert_eq!(guest.join().1.unwrap(), end);
            counts[kind] += 1;
            continue;
        }
        std::thread::sleep(Duration::from_micros(random(1000)));
        // If the vCPUs do nothing, the action causes a reset, and this waits for it.
        let alone = (even, odd) == (3, 3);
        let action = if alone { 1 + random(2) * 2 } else { random(4) };
        match action {
            0 => {
                guest.handle.end();
            }
            1 => {
                let _ = guest.handle.reset();
            }
            2 => {
                let _ = guest.handle.press_power_button();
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
            let _ = guest.handle.press_power_button();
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
        assert_eq!(
            handle.press_power_button(),
            Err(PowerButtonError::NotRunning)
        );
        assert_eq!(
            handle.reset(),
            Err(OperationError::NotAllowed(VmState::Ended))
        );
        assert!(!handle.end());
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
    // Nothing remembers a request to end, but the caller is told.
    assert!(!machine.handle().end());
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
    let not_running = Err(PowerButtonError::NotRunning);
    assert_eq!(
        handle.reset(),
        Err(OperationError::NotAllowed(VmState::NotStarted))
    );
    assert_eq!(handle.press_power_button(), not_running);
    assert!(handle.end());
    let (machine, result, parts) = Remote::start((machine, parts)).join();
    assert_eq!(result.unwrap(), End::Requested);
    let mut guest = Remote::start((machine, parts));
    guest.wait_for_start();
    power_off(guest);
}

/// The button of a VM that ends is not pressed, because the guest could not react. The
/// caller does not wait for the next VM, but learns that it can try again.
#[test]
fn the_power_button_works_after_a_reset() {
    const PRESSED: u32 = 1 << 8;
    let mut guest = Remote::new(1);
    for _ in 0..50 {
        assert_eq!(guest.in32(0x600) & PRESSED, 0);
        guest.handle.reset().unwrap();
        let start = Instant::now();
        while let Err(e) = guest.handle.press_power_button() {
            assert_ne!(e, PowerButtonError::NotRunning);
            assert!(start.elapsed() < TIMEOUT);
            std::thread::sleep(Duration::from_micros(100));
        }
        guest.wait_for_start();
        assert_ne!(guest.in32(0x600) & PRESSED, 0);
        guest.out32(0x600, PRESSED);
    }
    power_off(guest);
}

/// Whoever wants to end a paused VM can ask the guest. It learns that after the pause, but only
/// if it has enabled the button.
#[test]
fn a_paused_guest_can_be_asked_to_turn_its_power_off() {
    const PRESSED: u32 = 1 << 8;
    let mut guest = Remote::new(1);
    let handle = guest.handle.clone();
    handle.pause(TIMEOUT).unwrap();
    assert_eq!(handle.ask_to_turn_off(), Err(PowerButtonError::NotEnabled));
    handle.resume(TIMEOUT).unwrap();
    assert_eq!(guest.in32(0x600) & PRESSED, 0);
    guest.out8(PM1_ENABLE + 1, 1);
    handle.pause(TIMEOUT).unwrap();
    assert_eq!(handle.ask_to_turn_off(), Ok(0));
    assert_eq!(handle.state(), VmState::Paused);
    handle.resume(TIMEOUT).unwrap();
    assert_ne!(guest.in32(0x600) & PRESSED, 0);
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
    let handle = guest.handle.clone();
    handle.press_power_button().unwrap();
    guest.last_out8(KEYBOARD, 0xfe);
    let (machine, result, parts) = guest.join();
    let error = result.unwrap_err();
    assert_eq!(error.to_string(), "cannot add a device: not now");
    assert_eq!(
        handle.reset(),
        Err(OperationError::NotAllowed(VmState::Ended))
    );
    let not_running = Err(PowerButtonError::NotRunning);
    assert_eq!(handle.press_power_button(), not_running);

    let mut guest = Remote::start((machine, parts));
    guest.wait_for_start();
    assert_eq!(guest.in32(0x600) & 1 << 8, 0, "the button is not pressed");
    assert_eq!(cmos(&mut guest, 0x40), 0x42);
    assert_eq!(guest.handle.reset_statistics().count, 1);
    power_off(guest);
}

/// How long the control thread may take to continue. Being too short does no harm.
const WATCH: Duration = Duration::from_millis(200);
/// Reading this port blocks the vCPU, see [`Gate`].
const GATE: u16 = 0x300;

/// What a vCPU does after it was blocked.
enum Leave {
    Continue,
    Panic,
}

/// A device whose reads do not return until the test allows it.
struct Gate {
    entered: Mutex<Sender<()>>,
    leave: Mutex<Receiver<Leave>>,
}

impl Gate {
    fn new() -> (Arc<Self>, Receiver<()>, Sender<Leave>) {
        let (entered, is_entered) = channel();
        let (sender, leave) = channel();
        let gate = Self {
            entered: Mutex::new(entered),
            leave: Mutex::new(leave),
        };
        (Arc::new(gate), is_entered, sender)
    }
}

impl Device for Gate {
    fn read(&self, _: u64, _: &mut [u8]) -> Option<ConfigChange> {
        self.entered.lock().unwrap().send(()).unwrap();
        // Without a sender, the test has ended.
        let leave = self.leave.lock().unwrap().recv();
        assert!(!matches!(leave, Ok(Leave::Panic)), "expected in this test");
        None
    }
    fn write(&self, _: u64, _: &[u8]) -> Option<ConfigChange> {
        None
    }
}

/// Calls `end` as soon as the machine, which was started just now, accepts it.
fn end_soon(guest: &Remote) {
    let start = Instant::now();
    while !guest.handle.end() {
        assert!(start.elapsed() < TIMEOUT);
        std::thread::yield_now();
    }
}

/// Something of the old VM would still exist in KVM, and could write to its RAM.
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
    set_cmos(&mut guest, 0x40, 0x42);
    // It is dropped late.
    guest.last_out8(KEYBOARD, 0xfe);
    guest.assert_no_start();
    assert!(line.lock().unwrap().take().is_some());
    guest.wait_for_start();

    // It is not dropped.
    guest.last_out8(KEYBOARD, 0xfe);
    let (machine, result, parts) = guest.join();
    assert!(
        matches!(result, Err(MachineError::StillInUse)),
        "{result:?}"
    );
    // The same is true for the next attempt, which can be ended.
    let mut guest = Remote::start((machine, parts));
    guest.assert_no_start();
    end_soon(&guest);
    let (machine, result, parts) = guest.join();
    assert_eq!(result.unwrap(), End::Requested);

    assert!(line.lock().unwrap().take().is_some());
    let mut guest = Remote::start((machine, parts));
    guest.wait_for_start();
    assert_eq!(cmos(&mut guest, 0x40), 0x42);
    // The reset that failed is not one.
    assert_eq!(guest.handle.reset_statistics().count, 1);
    power_off(guest);
}

/// A device blocks a vCPU, so its thread cannot end.
#[test]
fn a_blocked_vcpu_does_not_block_the_machine() {
    let end = |guest: &Remote| assert!(guest.handle.end());
    let reset = |guest: &Remote| guest.handle.reset().unwrap();
    std::thread::scope(|scope| {
        for act in [end as fn(&Remote), reset] {
            scope.spawn(move || {
                let (gate, entered, leave) = Gate::new();
                let extra = Box::new(move |_: &_, _: &mut _, editor: &mut BusEditor| {
                    editor.add_ports(GATE, 1, Arc::clone(&gate) as _)?;
                    Ok(())
                });
                let mut guest = Remote::start(Remote::create(2, 0, extra));
                guest.wait_for_start();
                guest.last_in8(GATE);
                entered.recv_timeout(TIMEOUT).unwrap();
                act(&guest);
                let (machine, result, parts) = guest.join();
                let error = result.unwrap_err();
                assert!(matches!(error, MachineError::NotEnded(_)), "{error}");
                assert_eq!(
                    error.to_string(),
                    "cannot end the VM: vCPUs [0] did not answer in time"
                );
                // There is no other VM as long as the thread exists.
                let mut guest = Remote::start((machine, parts));
                guest.assert_no_start();
                leave.send(Leave::Continue).unwrap();
                guest.wait_for_start();
                power_off(guest);
            });
        }
    });
}

/// mov dx, 0x300; in eax, dx; mov dx, 0xcfc; out dx, eax; hlt
const WRITE_VALUE: &[u8] = &[
    0xba, 0x00, 0x03, 0x66, 0xed, 0xba, 0xfc, 0x0c, 0x66, 0xef, 0xf4,
];

/// While a device blocks one vCPU, another one turns off a BAR. The control thread then waits
/// for the access of the first one, but not longer than the vCPUs may take to end.
#[test]
fn a_blocked_vcpu_does_not_block_the_machine_while_a_bar_is_moved() {
    const BLOCKING: u16 = 0x310;
    let end = |guest: &Remote| assert!(guest.handle.end());
    let reset = |guest: &Remote| guest.handle.reset().unwrap();
    std::thread::scope(|scope| {
        for act in [end as fn(&Remote), reset] {
            scope.spawn(move || {
                let (gate, entered, leave) = Gate::new();
                let (value, values) = channel();
                let values = Arc::new(Values(Mutex::new(values)));
                let (sender, stopped) = channel();
                let sender = Arc::new(Mutex::new(sender));
                let extra = Box::new(move |_: &_, root: &mut PciRoot, editor: &mut BusEditor| {
                    editor.add_ports(BLOCKING, 1, Arc::clone(&gate) as _)?;
                    editor.add_ports(GATE, 4, Arc::clone(&values) as _)?;
                    let sender = Arc::clone(&sender);
                    OnStop::add(root, move |_, io| {
                        io.complete();
                        // The test may have ended.
                        let _ = sender.lock().unwrap().send(());
                    })
                });
                let mut guest = Remote::start(Remote::create(2, 0, extra));
                guest.wait_for_start();
                set_pci_config(&mut guest, 5, 0x10, 0xd000_0000);
                // Memory and bus master.
                set_pci_config(&mut guest, 5, 0x04, 0b110);
                // Writes to the same register. While it waits for the value, no BAR can move.
                start_others(&mut guest, WRITE_VALUE);
                guest.last_in8(BLOCKING);
                entered.recv_timeout(TIMEOUT).unwrap();
                value.send(0).unwrap();
                // The control thread removes the BAR next.
                stopped.recv_timeout(TIMEOUT).unwrap();
                std::thread::sleep(WATCH);
                act(&guest);
                let (machine, result, parts) = guest.join();
                assert_eq!(
                    result.unwrap_err().to_string(),
                    "cannot end the VM: vCPUs [0] did not answer in time"
                );
                let mut guest = Remote::start((machine, parts));
                guest.assert_no_start();
                leave.send(Leave::Continue).unwrap();
                guest.wait_for_start();
                power_off(guest);
            });
        }
    });
}

/// One vCPU cannot end. What another one did is reported anyway, if it is an error, and there
/// is no reset and no power off.
#[test]
fn a_blocked_vcpu_does_not_hide_other_problems() {
    const BLOCKING: u16 = 0x310;
    const PRESSED: u32 = 1 << 8;
    // Each begins with this: mov dx, 0x300; in al, dx.
    const RESET: &[u8] = &[
        0xba, 0x00, 0x03, 0xec, 0xba, 0xf9, 0x0c, 0xb0, 0x06, 0xee, 0xf4,
    ];
    const POWER_OFF: &[u8] = &[
        0xba, 0x00, 0x03, 0xec, 0xba, 0x05, 0x06, 0xb0, 0x20, 0xee, 0xf4,
    ];
    const TRIPLE_FAULT: &[u8] = &[
        0xba, 0x00, 0x03, 0xec, 0x0f, 0x01, 0x1e, 0x00, 0x90, 0xcc, 0xf4,
    ];
    std::thread::scope(|scope| {
        for (code, then, problem) in [
            (RESET, Leave::Continue, ""),
            (POWER_OFF, Leave::Continue, ""),
            (
                TRIPLE_FAULT,
                Leave::Continue,
                "\nvCPU 1 stopped: triple fault\n",
            ),
            (RESET, Leave::Panic, "\nthe thread of vCPU 1 panicked"),
        ] {
            scope.spawn(move || {
                let (gate, entered, leave) = Gate::new();
                let (other_gate, other_entered, other_leave) = Gate::new();
                let extra = Box::new(move |_: &_, _: &mut _, editor: &mut BusEditor| {
                    editor.add_ports(BLOCKING, 1, Arc::clone(&gate) as _)?;
                    editor.add_ports(GATE, 1, Arc::clone(&other_gate) as _)?;
                    Ok(())
                });
                let mut guest = Remote::start(Remote::create(2, 0, extra));
                guest.wait_for_start();
                start_others(&mut guest, code);
                other_entered.recv_timeout(TIMEOUT).unwrap();
                guest.last_in8(BLOCKING);
                entered.recv_timeout(TIMEOUT).unwrap();
                other_leave.send(then).unwrap();
                let handle = guest.handle.clone();
                let (machine, result, parts) = guest.join();
                let error = result.unwrap_err();
                assert!(matches!(error, MachineError::NotEnded(_)), "{error}");
                let expected =
                    format!("cannot end the VM: vCPUs [0] did not answer in time{problem}");
                assert!(error.to_string().starts_with(&expected), "{error}");
                assert_eq!(
                    error.to_string().contains("rsp"),
                    problem.contains("triple fault"),
                    "{error}"
                );
                assert_eq!(handle.reset_statistics().count, 0);
                let not_running = Err(PowerButtonError::NotRunning);
                assert_eq!(handle.press_power_button(), not_running);

                let mut guest = Remote::start((machine, parts));
                guest.assert_no_start();
                // The next VM must not know about this.
                let start = Instant::now();
                while handle.press_power_button() == not_running {
                    assert!(start.elapsed() < TIMEOUT);
                    std::thread::yield_now();
                }
                assert_eq!(handle.press_power_button(), Err(PowerButtonError::Starting));
                leave.send(Leave::Continue).unwrap();
                guest.wait_for_start();
                assert_eq!(guest.in32(0x600) & PRESSED, 0);
                power_off(guest);
            });
        }
    });
}

/// A PCI function with a BAR that does something when its bus master bit is turned off.
struct OnStop<F> {
    space: Mutex<ConfigSpace>,
    stop: F,
    /// How often the bit was turned on.
    starts: Arc<AtomicU32>,
}

impl<F: Fn(&mut SlowOperations, IoCompletion) + Send + Sync + 'static> OnStop<F> {
    const SLOT: u8 = 5;
    const COMMAND: u32 = 4;
    const BUS_MASTER: u32 = 1 << 2;

    fn add(root: &mut PciRoot, stop: F) -> Result<(), DeviceError> {
        Self::add_with(root, stop, Arc::default())
    }

    fn add_with(root: &mut PciRoot, stop: F, starts: Arc<AtomicU32>) -> Result<(), DeviceError> {
        let mut space = ConfigSpace::new(&Identity::default());
        let kind = BarKind::Memory32;
        space.add_bar(0, Bar { kind, size: 0x1000 });
        let function = Self {
            space: Mutex::new(space),
            stop,
            starts,
        };
        root.add(Self::SLOT, Arc::new(function))?;
        Ok(())
    }
}

impl<F: Fn(&mut SlowOperations, IoCompletion) + Send + Sync> PciFunction for OnStop<F> {
    fn config_read(&self, offset: usize, data: &mut [u8]) {
        self.space.config_read(offset, data);
    }
    fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
        self.space.config_write(offset, data)
    }
    fn decoding(&self) -> Decoding {
        self.space.decoding()
    }
    fn bus_master_enabled(&self, _: &mut SlowOperations) {
        self.starts.fetch_add(1, Ordering::SeqCst);
    }
    fn bus_master_disabled(&self, operations: &mut SlowOperations, io: IoCompletion) {
        (self.stop)(operations, io);
    }

    fn stop(&self, stopped: StopCompletion) {
        stopped.complete();
    }

    fn resume(&self, _: &mut SlowOperations) {}

    fn oldest_io(&self) -> Option<Instant> {
        None
    }
}

/// Turns the bus master bit of [`OnStop`] on and off. The guest waits then.
fn stop_bus_master(guest: &mut Remote) {
    type Any = OnStop<fn(&mut SlowOperations, IoCompletion)>;
    let slot = u32::from(Any::SLOT);
    set_pci_config(guest, slot, Any::COMMAND, Any::BUS_MASTER);
    guest.out32(CONFIG_ADDRESS, 1 << 31 | slot << 11 | Any::COMMAND);
    guest.last_out32(CONFIG_DATA, 0);
}

/// A guest with a device whose I/O takes until the test finishes it. The device is told to
/// stop by the guest, and again at the end of each VM.
fn guest_with_io() -> (Remote, Receiver<IoCompletion>) {
    let (sender, in_flight) = channel();
    let sender = Arc::new(Mutex::new(sender));
    let extra = Box::new(move |_: &_, root: &mut PciRoot, _: &mut _| {
        let sender = Arc::clone(&sender);
        OnStop::add(root, move |_, io| sender.lock().unwrap().send(io).unwrap())
    });
    let mut guest = Remote::start(Remote::create(2, 0, extra));
    guest.wait_for_start();
    (guest, in_flight)
}

/// Waits as long as the button gives `before`, and returns what it gives then.
fn button_after(
    guest: &Remote,
    before: Result<(), PowerButtonError>,
) -> Result<(), PowerButtonError> {
    let start = Instant::now();
    loop {
        let result = guest.handle.press_power_button();
        if result != before {
            return result;
        }
        assert!(start.elapsed() < TIMEOUT, "still {before:?}");
        std::thread::yield_now();
    }
}

/// A device keeps the control thread busy, so the VM still runs when the request to reset it
/// was accepted.
#[test]
fn the_power_button_knows_about_a_reset_that_was_only_accepted() {
    let (entered, is_entered) = channel();
    let (leave, may_leave) = channel::<()>();
    let gate = Arc::new(Mutex::new((entered, may_leave)));
    let extra = Box::new(move |_: &_, root: &mut PciRoot, _: &mut _| {
        let gate = Arc::clone(&gate);
        OnStop::add(root, move |_, io| {
            io.complete();
            let gate = gate.lock().unwrap();
            // Without the other side, the test does not block this anymore.
            let _ = gate.0.send(());
            let _ = gate.1.recv();
        })
    });
    let mut guest = Remote::start(Remote::create(1, 0, extra));
    guest.wait_for_start();
    stop_bus_master(&mut guest);
    is_entered.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(guest.handle.press_power_button(), Ok(()));
    guest.handle.reset().unwrap();
    let ending = Err(PowerButtonError::Ending);
    assert_eq!(guest.handle.press_power_button(), ending);
    drop(leave);
    guest.wait_for_start();
    power_off(guest);
}

/// Each step of a reset is held until the button was pressed.
#[test]
fn the_power_button_tells_whether_the_vm_ends_or_starts() {
    // mov dx, 0x300; in al, dx; hlt
    const READ_GATE: &[u8] = &[0xba, 0x00, 0x03, 0xec, 0xf4];
    let ending = Err(PowerButtonError::Ending);
    let starting = Err(PowerButtonError::Starting);

    let (gate, entered, leave) = Gate::new();
    let (sender, in_flight) = channel();
    let sender = Arc::new(Mutex::new(sender));
    let (building, is_building) = channel();
    let (build, may_build) = channel::<()>();
    let mut calls = 0;
    let extra = Box::new(
        move |_: &_, root: &mut PciRoot, editor: &mut BusEditor| -> Result<(), DeviceError> {
            calls += 1;
            if calls == 2 {
                building.send(())?;
                may_build.recv()?;
            }
            editor.add_ports(GATE, 1, Arc::clone(&gate) as _)?;
            let sender = Arc::clone(&sender);
            OnStop::add(root, move |_, io| {
                // The test may have ended.
                let _ = sender.lock().unwrap().send(io);
            })
        },
    );
    let mut guest = Remote::start(Remote::create(2, 0, extra));
    guest.wait_for_start();

    // A vCPU does not end.
    start_others(&mut guest, READ_GATE);
    entered.recv_timeout(TIMEOUT).unwrap();
    guest.last_out8(KEYBOARD, 0xfe);
    assert_eq!(button_after(&guest, Ok(())), ending);
    leave.send(Leave::Continue).unwrap();
    // The I/O of the old VM is not finished.
    let io = in_flight.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(button_after(&guest, ending), starting);
    assert!(is_building.try_recv().is_err());
    io.complete();
    // The devices of the new VM are not ready.
    is_building.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(guest.handle.press_power_button(), starting);
    build.send(()).unwrap();
    guest.wait_for_start();
    assert_eq!(guest.handle.press_power_button(), Ok(()));

    // The same without a next VM.
    start_others(&mut guest, READ_GATE);
    entered.recv_timeout(TIMEOUT).unwrap();
    guest.last_out8(0x600 + u16::from(PM1_CONTROL_HIGH), 0x20);
    assert_eq!(button_after(&guest, Ok(())), ending);
    leave.send(Leave::Continue).unwrap();
    let handle = guest.handle.clone();
    let (_machine, result, _) = guest.join();
    assert_eq!(result.unwrap(), End::PoweredOff);
    let not_running = Err(PowerButtonError::NotRunning);
    assert_eq!(handle.press_power_button(), not_running);
    in_flight.recv_timeout(TIMEOUT).unwrap().complete();
}

/// The I/O could overwrite what the next VM writes. A vCPU waits for it too, but that wait
/// ends with the VM.
#[test]
fn the_next_vm_waits_for_the_io_of_the_last_one() {
    let (mut guest, in_flight) = guest_with_io();
    for _ in 0..2 {
        stop_bus_master(&mut guest);
        let io = in_flight.recv_timeout(TIMEOUT).unwrap();
        guest.handle.reset().unwrap();
        guest.assert_no_start();
        io.complete();
        guest.assert_no_start();
        in_flight.recv_timeout(TIMEOUT).unwrap().complete();
        guest.wait_for_start();
    }

    // The operator does not have to wait.
    stop_bus_master(&mut guest);
    let io = in_flight.recv_timeout(TIMEOUT).unwrap();
    guest.handle.reset().unwrap();
    guest.assert_no_start();
    assert!(guest.handle.end());
    let (machine, result, parts) = guest.join();
    assert_eq!(result.unwrap(), End::Requested);
    // But turning the power on again does not avoid the wait.
    let mut guest = Remote::start((machine, parts));
    guest.assert_no_start();
    io.complete();
    in_flight.recv_timeout(TIMEOUT).unwrap().complete();
    guest.wait_for_start();
    assert_eq!(guest.handle.reset_statistics().count, 2);
    power_off(guest);
}

/// Gives each vCPU that reads it the next value from the test.
struct Values(Mutex<Receiver<u32>>);

impl Device for Values {
    fn read(&self, _: u64, data: &mut [u8]) -> Option<ConfigChange> {
        // Without a sender, the test has ended.
        if let Ok(value) = self.0.lock().unwrap().recv() {
            data.copy_from_slice(&value.to_le_bytes());
        }
        None
    }
    fn write(&self, _: u64, _: &[u8]) -> Option<ConfigChange> {
        None
    }
}

/// Three vCPUs turn the bus master bit off, on and off again, and wait for I/O from before
/// both stops when the VM is reset.
#[test]
fn the_next_vm_waits_for_the_io_of_every_stop() {
    const BUS_MASTER: u32 = 1 << 2;
    let (value, values) = channel();
    let values = Arc::new(Values(Mutex::new(values)));
    let (sender, in_flight) = channel();
    let sender = Arc::new(Mutex::new(sender));
    let starts = Arc::new(AtomicU32::new(0));
    let for_device = Arc::clone(&starts);
    let extra = Box::new(move |_: &_, root: &mut PciRoot, editor: &mut BusEditor| {
        editor.add_ports(GATE, 4, Arc::clone(&values) as _)?;
        let sender = Arc::clone(&sender);
        let stop = move |_: &mut _, io| sender.lock().unwrap().send(io).unwrap();
        OnStop::add_with(root, stop, Arc::clone(&for_device))
    });
    let mut guest = Remote::start(Remote::create(3, 0, extra));
    guest.wait_for_start();
    for (last_first, vm) in [false, true].into_iter().zip(0..) {
        start_others(&mut guest, WRITE_VALUE);
        stop_bus_master(&mut guest);
        let mut io = vec![in_flight.recv_timeout(TIMEOUT).unwrap()];
        value.send(BUS_MASTER).unwrap();
        // The other one would have no effect before this.
        let start = Instant::now();
        while starts.load(Ordering::SeqCst) < 2 * (vm + 1) {
            assert!(start.elapsed() < TIMEOUT);
            std::thread::yield_now();
        }
        value.send(0).unwrap();
        io.push(in_flight.recv_timeout(TIMEOUT).unwrap());
        guest.handle.reset().unwrap();
        io.push(in_flight.recv_timeout(TIMEOUT).unwrap());
        if last_first {
            io.reverse();
        }
        for io in io {
            guest.assert_no_start();
            io.complete();
        }
        guest.wait_for_start();
    }
    assert_eq!(guest.handle.reset_statistics().count, 2);
    power_off(guest);
}

#[test]
fn there_is_no_second_vm_if_io_does_not_finish() {
    let (mut guest, in_flight) = guest_with_io();
    set_cmos(&mut guest, 0x40, 0x42);
    stop_bus_master(&mut guest);
    let io = in_flight.recv_timeout(TIMEOUT).unwrap();
    guest.handle.reset().unwrap();
    assert_eq!(guest.event().0, Event::IoNotFinished { slot: 5 });
    let (machine, result, parts) = guest.join();
    assert_eq!(
        result.unwrap_err().to_string(),
        "the devices in PCI slots [5] still have unfinished I/O of the last VM"
    );
    io.complete();
    in_flight.recv_timeout(TIMEOUT).unwrap().complete();
    let mut guest = Remote::start((machine, parts));
    guest.wait_for_start();
    assert_eq!(cmos(&mut guest, 0x40), 0x42);
    power_off(guest);
}

/// A guest that can cause so much work that the next VM would start after a quarter of an
/// hour (D-28), see [`reset_after_much_work`]. The device in slot 6 can be broken.
fn guest_that_waits_after_a_reset(
    is_broken: bool,
) -> (Remote, Receiver<()>, Receiver<()>, Sender<Leave>) {
    let (gate, entered, leave) = Gate::new();
    let (sender, stopped) = channel();
    let sender = Arc::new(Mutex::new(sender));
    let extra = Box::new(move |_: &_, root: &mut PciRoot, editor: &mut BusEditor| {
        editor.add_ports(GATE, 1, Arc::clone(&gate) as _)?;
        if is_broken {
            Broken::add(root, 6)?;
        }
        let sender = Arc::clone(&sender);
        OnStop::add(root, move |operations, io| {
            operations.add(100_000);
            io.complete();
            // The end of each VM does this too.
            let _ = sender.lock().unwrap().send(());
        })
    });
    let guest = Remote::start(Remote::create(2, 0, extra));
    (guest, entered, stopped, leave)
}

fn reset_after_much_work(
    guest: &mut Remote,
    entered: &Receiver<()>,
    stopped: &Receiver<()>,
    leave: &Sender<Leave>,
) {
    // mov dx, 0x300; in al, dx; mov dx, 0xcf9; mov al, 6; out dx, al; hlt
    const RESET_AFTER_GATE: &[u8] = &[
        0xba, 0x00, 0x03, 0xec, 0xba, 0xf9, 0x0c, 0xb0, 0x06, 0xee, 0xf4,
    ];
    start_others(guest, RESET_AFTER_GATE);
    entered.recv_timeout(TIMEOUT).unwrap();
    // Those of earlier VMs.
    while stopped.try_recv().is_ok() {}
    // This vCPU waits now, so the other one asks for the reset.
    stop_bus_master(guest);
    stopped.recv_timeout(TIMEOUT).unwrap();
    leave.send(Leave::Continue).unwrap();
}

#[test]
fn the_operator_can_end_the_wait_for_the_limit() {
    let (mut guest, entered, stopped, leave) = guest_that_waits_after_a_reset(false);
    guest.wait_for_start();
    reset_after_much_work(&mut guest, &entered, &stopped, &leave);
    assert_eq!(guest.event().0, Event::Reset(ResetReason::Guest));
    guest.assert_no_start();
    guest.handle.reset().unwrap();
    guest.wait_for_start();

    guest.last_out8(KEYBOARD, 0xfe);
    assert_eq!(guest.event().0, Event::Reset(ResetReason::Guest));
    guest.assert_no_start();
    let handle = guest.handle.clone();
    assert!(handle.end());
    assert_eq!(guest.join().1.unwrap(), End::Requested);
    assert_eq!(handle.reset_statistics().count, 2);
    assert_eq!(handle.delay_statistics().count, 2);
}

/// An error on one vCPU is reported, also if the operator asks for a reset or the end.
#[test]
fn an_error_is_not_a_reset() {
    let nothing = |_: &Remote| {};
    let reset = |guest: &Remote| guest.handle.reset().unwrap();
    let end = |guest: &Remote| assert!(guest.handle.end());
    for act in [nothing as fn(&Remote), reset, end] {
        let (gate, entered, leave) = Gate::new();
        let extra = Box::new(move |_: &_, _: &mut _, editor: &mut BusEditor| {
            editor.add_ports(GATE, 1, Arc::clone(&gate) as _)?;
            Ok(())
        });
        let mut guest = Remote::start(Remote::create(3, 0, extra));
        guest.wait_for_start();
        guest.last_in8(GATE);
        entered.recv_timeout(TIMEOUT).unwrap();
        act(&guest);
        leave.send(Leave::Panic).unwrap();
        let (_, result, _) = guest.join();
        let error = result.unwrap_err();
        assert!(matches!(error, MachineError::Failed(_)), "{error}");
        assert_eq!(error.to_string(), "the thread of vCPU 0 panicked");
    }
}

/// Each VM has new threads, and the operator can pin them before the guest runs (S-L3).
#[test]
fn an_event_tells_the_threads_of_each_vm() {
    let mut guest = Remote::start(Remote::create(3, 0, nothing()));
    for _ in 0..3 {
        let (threads, time) = loop {
            match guest.events.recv_timeout(TIMEOUT).unwrap() {
                (Event::Started(threads), time) => break (threads, time),
                (Event::Reset(_) | Event::HugePagesMissing(_), _) => {}
                other => panic!("{other:?}"),
            }
        };
        assert!(guest.wait_for_start() >= time);
        let vcpus: Vec<_> = threads.iter().map(|t| t.vcpu).collect();
        assert_eq!(vcpus, [0, 1, 2]);
        for VcpuThread { vcpu, thread } in threads {
            let name = std::fs::read_to_string(format!("/proc/self/task/{thread}/comm"));
            assert_eq!(name.unwrap().trim_end(), format!("vcpu-{vcpu}"));
        }
        guest.handle.reset().unwrap();
    }
    guest.handle.end();
    assert_eq!(guest.join().1.unwrap(), End::Requested);
}

/// The operator may need some time to pin the threads.
#[test]
fn the_guest_starts_after_the_event_was_handled() {
    let (sender, is_started) = channel();
    let (finish, wait) = channel::<()>();
    let (machine, parts) = Remote::create_with(2, nothing(), |config| {
        config.on_event = Box::new(move |event| {
            if let Event::Started(_) = event {
                sender.send(()).unwrap();
                // Without a sender, the test has ended.
                let _ = wait.recv();
            }
        });
    });
    let mut guest = Remote::start((machine, parts));
    for _ in 0..3 {
        is_started.recv_timeout(TIMEOUT).unwrap();
        guest.assert_no_start();
        finish.send(()).unwrap();
        guest.wait_for_start();
        guest.handle.reset().unwrap();
    }
    is_started.recv_timeout(TIMEOUT).unwrap();
    assert!(guest.handle.end());
    finish.send(()).unwrap();
    assert_eq!(guest.join().1.unwrap(), End::Requested);
}

/// A device that is broken from the beginning.
struct Broken(Mutex<ConfigSpace>);

impl Broken {
    fn add(root: &mut PciRoot, slot: u8) -> Result<(), DeviceError> {
        let space = Mutex::new(ConfigSpace::new(&Identity::default()));
        root.add(slot, Arc::new(Self(space)))?;
        Ok(())
    }
}

impl PciFunction for Broken {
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
        io.complete();
    }
    fn connect(&self, failures: FailureReporter) {
        failures.report("broken".into());
    }

    fn stop(&self, stopped: StopCompletion) {
        stopped.complete();
    }

    fn resume(&self, _: &mut SlowOperations) {}

    fn oldest_io(&self) -> Option<Instant> {
        None
    }
}

/// The operator is told about a broken device once a minute, however often the guest
/// restarts, and at the end.
#[test]
fn a_reset_does_not_repeat_the_event_of_a_broken_device() {
    const RESETS: usize = 5;
    let extra = Box::new(|_: &_, root: &mut PciRoot, _: &mut _| Broken::add(root, 5));
    let start = Instant::now();
    let mut guest = Remote::start(Remote::create(1, 0, extra));
    for _ in 0..RESETS {
        guest.wait_for_start();
        // The control thread handles this after the failure, which was reported earlier.
        guest.handle.reset().unwrap();
    }
    guest.wait_for_start();
    let (mut failures, mut resets) = (0, 0);
    while resets < RESETS {
        match guest.event().0 {
            Event::DeviceFailed { slot: 5, error } if error == "broken" => failures += 1,
            Event::Reset(ResetReason::Operator) => resets += 1,
            other => panic!("{other:?}"),
        }
    }
    let minutes = start.elapsed().as_secs() / 60;
    assert!((1..=1 + minutes).contains(&failures), "{failures}");
    // After the last VM, there is no later time to tell it.
    guest.last_out8(0x600 + u16::from(PM1_CONTROL_HIGH), 0x20);
    let (_, result, (_, _, events, _)) = guest.join();
    assert_eq!(result.unwrap(), End::PoweredOff);
    let is_failure = |event: &_| matches!(event, Event::DeviceFailed { .. });
    let failures = events.try_iter().filter(|(event, _)| is_failure(event));
    assert_eq!(failures.count(), 1);
}

/// How often the operator was told about the device in this slot.
fn count_failures(events: &Receiver<(Event, Instant)>, slot: u8) -> usize {
    let of_slot = |event: &_| matches!(event, Event::DeviceFailed { slot: s, .. } if *s == slot);
    events
        .try_iter()
        .filter(|(event, _)| of_slot(event))
        .count()
}

/// The device of the second VM is broken too, which the limit delays. There is no third VM, so
/// nothing else would tell the operator.
#[test]
fn a_failure_is_reported_although_the_next_vm_cannot_be_created() {
    let mut calls = 0;
    let extra = Box::new(move |_: &_, root: &mut PciRoot, _: &mut _| {
        calls += 1;
        if calls == 3 {
            return Err("not now".into());
        }
        Broken::add(root, 5)
    });
    let mut guest = Remote::start(Remote::create(1, 0, extra));
    guest.wait_for_start();
    guest.handle.reset().unwrap();
    guest.wait_for_start();
    guest.last_out8(KEYBOARD, 0xfe);
    let (_, result, (_, _, events, _)) = guest.join();
    let error = result.unwrap_err();
    assert_eq!(error.to_string(), "cannot add a device: not now");
    assert_eq!(count_failures(&events, 5), 2);
}

/// As above, but the operator ends the machine while the next VM waits for the limit.
#[test]
fn a_failure_is_reported_although_the_machine_ends_during_the_delay() {
    let (mut guest, entered, stopped, leave) = guest_that_waits_after_a_reset(true);
    guest.wait_for_start();
    guest.handle.reset().unwrap();
    guest.wait_for_start();
    reset_after_much_work(&mut guest, &entered, &stopped, &leave);
    let mut failures = 0;
    loop {
        match guest.event().0 {
            Event::DeviceFailed { .. } => failures += 1,
            Event::Reset(ResetReason::Guest) => break,
            _ => {}
        }
    }
    guest.assert_no_start();
    assert!(guest.handle.end());
    let (_, result, (_, _, events, _)) = guest.join();
    assert_eq!(result.unwrap(), End::Requested);
    assert_eq!(failures + count_failures(&events, 6), 2);
}

/// The guest must not fill the log of the host with resets either.
#[test]
fn a_warning_about_the_guest_is_not_repeated_after_a_reset() {
    let mut guest = Remote::new(1);
    for _ in 0..3 {
        guest.out8(0x605, 0x20 | 1 << 2);
        guest.out8(0x605, 0x20 | 2 << 2);
        guest.last_out8(KEYBOARD, 0xfe);
        guest.wait_for_start();
    }
    assert_eq!(guest.event().0, Event::SleepIgnored { sleep_type: 1 });
    for _ in 0..3 {
        assert_eq!(guest.event().0, Event::Reset(ResetReason::Guest));
    }
    power_off(guest);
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
            failure_timeout: Duration::ZERO,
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
        failure_timeout: Duration::ZERO,
        add_devices: nothing(),
        on_event: Box::new(move |event| {
            // The second one depends on the host.
            if !matches!(event, Event::Started(_) | Event::HugePagesMissing(_)) {
                sender.send(event).unwrap();
            }
        }),
    };
    let mut machine = Machine::new(Host::open().unwrap(), config).unwrap();
    let handle = machine.handle();
    let thread = std::thread::spawn(move || machine.run());
    for _ in 0..RESETS {
        let event = linux_events::next(&events, &output);
        let text = || String::from_utf8_lossy(&output.0.lock().unwrap()).into_owned();
        assert_eq!(event, Ok(Event::Reset(reason)), "{option}:\n{}", text());
    }
    handle.end();
    let end = wait::join(thread, TIMEOUT).unwrap();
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
