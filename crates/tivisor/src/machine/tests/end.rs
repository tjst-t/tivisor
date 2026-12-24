//! What happens after a VM did not end in time.

use std::sync::mpsc::{Receiver, channel};

use super::*;
use crate::bus::{ConfigChange, Device};
use crate::host_work::HostWork;
use crate::memory::GuestMemory;

const TIMEOUT: Duration = Duration::from_secs(60);
/// The guest continues when this is not 0.
const FLAG: u64 = 0x1_0000;
/// The guest sets this when nothing but the flag above can stop it.
const RUNS: u64 = 0x1_0004;
const PORT: u16 = 0x300;

/// Keeps signals from the thread of the vCPU. A request to stop then has no effect during
/// `KVM_RUN`, but still prevents that it begins.
struct NoSignals;

impl Device for NoSignals {
    fn read(&self, _: u64, _: &mut [u8]) -> Option<ConfigChange> {
        // SAFETY: the set is initialized before it is used, and only this thread changes.
        unsafe {
            let mut signals = std::mem::zeroed();
            libc::sigfillset(&raw mut signals);
            libc::pthread_sigmask(libc::SIG_BLOCK, &raw const signals, std::ptr::null_mut());
        }
        None
    }
    fn write(&self, _: u64, _: &[u8]) -> Option<ConfigChange> {
        None
    }
}

/// A machine whose guest cannot be stopped before the flag is set, and then writes to the
/// memory of the clock. Also returns its RAM.
fn stubborn_machine() -> (Machine, Receiver<Arc<GuestMemory>>) {
    const CODE: &[u8] = &[
        0xb0, 0x40, // mov al, 0x40
        0xe6, 0x70, // out 0x70, al
        0x66, 0xba, 0x00, 0x03, // mov dx, 0x300
        0xec, // in al, dx
        0xc6, 0x04, 0x25, 0x04, 0x00, 0x01, 0x00, 0x01, // mov byte ptr [0x10004], 1
        0x83, 0x3c, 0x25, 0x00, 0x00, 0x01, 0x00, 0x00, // cmp dword ptr [0x10000], 0
        0x74, 0xf6, // je to the line above
        0xb0, 0x42, // mov al, 0x42
        0xe6, 0x71, // out 0x71, al
        0xeb, 0xfe, // jmp to itself
    ];
    const ENTRY: usize = 3 * 512 + 0x200;
    let mut kernel = linux::tests::image();
    kernel[ENTRY..ENTRY + CODE.len()].copy_from_slice(CODE);
    let mut config = config(&kernel, b"");
    config.ram_allocation = RamAllocation::OnDemand;
    let (memory_sender, memory) = channel();
    config.add_devices = Box::new(move |vm, _, editor| {
        editor.add_ports(PORT, 1, Arc::new(NoSignals))?;
        memory_sender.send(vm.ram())?;
        editor.ending.set_timeout_for_test(Duration::from_secs(2));
        Ok(())
    });
    let machine = Machine::new(Host::open().unwrap(), config).unwrap();
    (machine, memory)
}

/// A vCPU that does not end in time can still write to the clock.
#[test]
fn the_battery_is_kept_when_the_last_vcpu_has_ended() {
    let (mut machine, memory) = stubborn_machine();
    let handle = machine.handle();
    let thread = thread::spawn(move || {
        let result = machine.run();
        (machine, result)
    });
    let memory = memory.recv().unwrap();
    let start = Instant::now();
    let mut runs = [0];
    while runs == [0] {
        assert!(start.elapsed() < TIMEOUT);
        thread::yield_now();
        memory.read(RUNS, &mut runs).unwrap();
    }
    handle.end();
    let (mut machine, result) = thread.join().unwrap();
    let error = result.unwrap_err();
    assert!(matches!(error, MachineError::NotEnded(_)), "{error}");
    memory.write(FLAG, &[1]).unwrap();
    drop(memory);
    machine.wait_until_unused(TIMEOUT).unwrap();
    assert!(machine.wait_for_last_vm().unwrap());
    let Stage::Empty(kept) = &machine.stage else {
        panic!("a VM is left");
    };
    let mut expected = Battery::new(0);
    expected.set_for_test(0x40, 0x42);
    assert_eq!(kept.battery, expected);
}

/// Whoever reads the events has to learn why there is no VM, however often that happens. The
/// caller of the other function learns it from the result.
#[test]
fn every_attempt_that_fails_because_of_io_is_reported() {
    const SLOT: u8 = 5;
    let mut machine = after_a_vm(4 << 20);
    machine.leave_timeout = Duration::from_millis(1);
    let (sender, events) = channel();
    let limits = Limits::new(Box::new(move |event| sender.send(event).unwrap()));
    let battery = Battery::new(0);
    let vm = {
        let (host, map) = (&machine.plan.host, &machine.plan.map);
        let builder = VmBuilder::new(host, map, Topology::one_package(1)).unwrap();
        builder.build().watch()
    };
    let mut work = HostWork::without_control();
    let _in_flight = work.wait_for_io(SLOT);
    machine.stage = Stage::Leaving(Box::new(Leaving {
        kept: Box::new(Kept { battery, limits }),
        clock: None,
        vm,
        vcpus: None,
        io: work.io,
    }));
    let is_io = |error| matches!(error, MachineError::IoNotFinished { slots } if slots == [SLOT]);
    for _ in 0..3 {
        let result = machine.wait_until_unused(Duration::ZERO);
        assert!(is_io(result.unwrap_err()));
        assert!(events.try_recv().is_err());
        assert!(is_io(machine.run().unwrap_err()));
        assert_eq!(events.try_recv(), Ok(Event::IoNotFinished { slot: SLOT }));
    }
}

#[test]
fn the_wait_for_an_old_vm_can_have_no_limit() {
    let shared = Shared::new(Phase::Finished, Arc::default(), RamStatus::default());
    let mut looks = 0;
    let is_gone = || {
        looks += 1;
        looks == 3
    };
    assert_eq!(shared.wait_until_gone(is_gone, Duration::MAX), Wait::Gone);
}
