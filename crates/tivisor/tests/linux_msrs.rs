//! Checks that every MSR that Linux writes is a part of the saved state (S-L1).
//!
//! This is the only test of its process, because it looks for the VM among the open files.

use std::io::{self, Write};
use std::ops::RangeInclusive;
use std::os::fd::RawFd;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use kvm_bindings::{
    KVM_CAP_X86_USER_SPACE_MSR, KVM_MSR_EXIT_REASON_FILTER, KVM_MSR_FILTER_MAX_BITMAP_SIZE,
    kvm_enable_cap,
};
use kvm_ioctls::{Kvm, MsrFilterDefaultAction, MsrFilterRange, MsrFilterRangeFlags};
use tivisor::address_map::AddressMap;
use tivisor::bus::DeviceBus;
use tivisor::control::Control;
use tivisor::host::Host;
use tivisor::linux::{self, LinuxBoot};
use tivisor::pci::PciRoot;
use tivisor::power::PowerManagement;
use tivisor::rtc::Rtc;
use tivisor::serial::{self, Serial};
use tivisor::smbios::SystemIdentity;
use tivisor::topology::Topology;
use tivisor::vcpu::ExitReason;
use tivisor::vcpu_threads::{Failure, VcpuThreads};
use tivisor::vm::VmBuilder;
use tivisor::vmgenid::GenerationId;

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/wait.rs"]
mod wait;

/// Only for something that has gone wrong. On a busy host, a boot of Linux can take minutes.
const TIMEOUT: Duration = Duration::from_secs(600);

/// What Linux writes and is not in the list of MSRs, and why.
const OTHERS: [(RangeInclusive<u32>, &str); 7] = [
    (0x1b..=0x1b, "APIC_BASE is in the special registers"),
    (0x6e0..=0x6e0, "TSC_DEADLINE is an item of its own"),
    (
        0x4b56_4d00..=0x4b56_4d00,
        "the wall clock of KVM is a request, and Linux repeats it when it needs the time",
    ),
    (
        0xc000_0080..=0xc000_0080,
        "EFER is in the special registers",
    ),
    (
        0xc000_0100..=0xc000_0101,
        "FS_BASE and GS_BASE are in the special registers",
    ),
    (0x49..=0x49, "PRED_CMD is a command and has no value"),
    (
        0x150..=0x150,
        "voltages of the CPU, which KVM does not have",
    ),
];

struct Channel(mpsc::Sender<Vec<u8>>);

impl Write for Channel {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let _ = self.0.send(data.to_vec());
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The only VM of this process.
fn vm_descriptor() -> RawFd {
    let files = std::fs::read_dir("/proc/self/fd").unwrap();
    let mut vms = files.filter_map(|file| {
        let file = file.unwrap();
        // The directory itself is closed by the time this is asked.
        let target = std::fs::read_link(file.path()).ok()?;
        let is_vm = target.as_os_str() == "anon_inode:kvm-vm";
        is_vm.then(|| file.file_name().to_str().unwrap().parse().unwrap())
    });
    let vm = vms.next().expect("the VM is open");
    assert_eq!(vms.next(), None, "another VM is open");
    vm
}

/// Stops a vCPU, with an exit that is not expected, when the guest writes an MSR that is not
/// in `allowed`.
fn stop_at_other_msrs(allowed: &[u32]) {
    let kvm = Kvm::new().unwrap();
    // SAFETY: the call returns a new descriptor for the VM, and nothing else owns it.
    let vm = unsafe {
        let fd = libc::fcntl(vm_descriptor(), libc::F_DUPFD_CLOEXEC, 0);
        assert!(fd >= 0);
        kvm.create_vmfd_from_rawfd(fd).unwrap()
    };
    vm.enable_cap(&kvm_enable_cap {
        cap: KVM_CAP_X86_USER_SPACE_MSR,
        args: [KVM_MSR_EXIT_REASON_FILTER.into(), 0, 0, 0],
        ..Default::default()
    })
    .unwrap();
    const SIZE: usize = KVM_MSR_FILTER_MAX_BITMAP_SIZE as usize;
    // All ranges that CPUs, KVM and Hyper-V use.
    let bitmaps = [0, 0x4000_0000, 0x4b56_4d00, 0xc000_0000, 0xc001_0000].map(|base| {
        let mut bitmap = vec![0u8; SIZE];
        for msr in allowed.iter().filter_map(|msr| msr.checked_sub(base)) {
            if let Some(byte) = bitmap.get_mut(msr as usize / 8) {
                *byte |= 1 << (msr % 8);
            }
        }
        (base, bitmap)
    });
    let ranges = bitmaps.each_ref().map(|(base, bitmap)| MsrFilterRange {
        flags: MsrFilterRangeFlags::WRITE,
        base: *base,
        msr_count: 8 * SIZE as u32,
        bitmap,
    });
    vm.set_msr_filter(MsrFilterDefaultAction::ALLOW, &ranges)
        .unwrap();
}

#[test]
fn every_msr_that_linux_writes_is_saved() {
    let host = Host::open().expect("these tests need a host that passes `tivisor check`");
    let map = AddressMap::direct_boot(256 << 20, host.guest_address_bits().unwrap()).unwrap();
    let vm = VmBuilder::new(&host, &map, Topology::one_package(2));
    let vm = vm.unwrap().build();
    let mut vcpus = vm.create_vcpus().unwrap();
    let saved = vcpus[0].state().unwrap().msrs;
    let mut allowed: Vec<_> = saved.iter().map(|msr| msr.index).collect();
    allowed.extend(OTHERS.into_iter().flat_map(|(range, _)| range));
    stop_at_other_msrs(&allowed);

    let source = LinuxBoot {
        kernel: &boot::kernel(),
        initramfs: &boot::reboot_initramfs(),
        command_line: b"console=ttyS0 panic=-1 reboot=t",
        generation_id: GenerationId::from_bytes([1; 16]),
        identity: &SystemIdentity::default(),
        hotplug_ports: &[],
    };
    linux::boot(&vm, &mut vcpus, &source).unwrap();
    let (sender, output) = mpsc::channel();
    let (bus, mut editor) = DeviceBus::new(map.clone());
    vm.interrupts().attach(&mut editor).unwrap();
    let _power = PowerManagement::attach(vm.interrupts(), &mut editor).unwrap();
    Rtc::attach(&mut editor, 0).unwrap();
    let root = PciRoot::new();
    root.configure(&map).unwrap();
    root.attach(&mut editor).unwrap();
    let irq = vm.interrupts().line(serial::COM1_IRQ);
    let serial = Arc::new(Serial::new(Channel(sender), irq));
    editor
        .add_ports(serial::COM1, serial::PORTS, serial)
        .unwrap();
    let (handle, control) = Control::new(editor);
    let control = std::thread::spawn(move || control.run());
    let mut threads = VcpuThreads::new(vcpus, Arc::new(bus), handle).unwrap();
    threads.resume(TIMEOUT).unwrap();
    let mut text = Vec::new();
    let is_ready = |text: &[u8]| {
        let text = boot::program_output(&String::from_utf8_lossy(text));
        text.contains(boot::READY)
    };
    let begin = Instant::now();
    while !is_ready(&text) && !control.is_finished() && begin.elapsed() < TIMEOUT {
        text.extend(
            output
                .recv_timeout(Duration::from_millis(100))
                .iter()
                .flatten(),
        );
    }
    let ended = threads.end(TIMEOUT).unwrap();
    wait::join(control, TIMEOUT);
    text.extend(output.try_iter().flatten());
    // The error has the number of the MSR.
    for failure in ended.failures {
        match failure {
            // The program restarts the machine at its end.
            Failure::Abnormal(e) if e.reason == ExitReason::TripleFault => {}
            other => panic!("Linux wrote an MSR that is not saved: {other}"),
        }
    }
    let text = String::from_utf8_lossy(&text);
    assert!(is_ready(text.as_bytes()), "{text}");
}
