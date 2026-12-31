use std::collections::BTreeSet;
use std::fs::File;
use std::os::fd::FromRawFd;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use kvm_bindings::CpuId;

use super::*;
use crate::blockers::IO_LIMIT;
use crate::bus::{Device, DeviceBus};
use crate::clock::GuestTime;
use crate::cpuid;
use crate::machine::{BootSource, Config, Machine, SavedVm, VmState};
use crate::pci::PciFunction;
use crate::range_map::AddressRange;
use crate::save::SaveFiles;
use crate::saved::{MachineVersion, SavedState};
use crate::smbios::Uuid;
use crate::topology::Topology;
use crate::virtio::VirtioPci;
use crate::vm::VmError;
use crate::vmgenid::{self, GenerationId, OnRestore};

use crate::uefi::{NO_BOOT_OPTION, Running, empty_disk, firmware};

mod bars;

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
const IMAGE: usize = 4 << 20;
const DISK: u8 = 2;
const LIMIT: Duration = Duration::from_secs(120);

fn config(image: Vec<u8>, vcpus: u32) -> Config {
    let boot = BootSource::Firmware(Firmware::new(image));
    let topology = Topology::one_package(vcpus);
    Config::new(topology, 256 * MIB, boot, Duration::ZERO)
}

fn host() -> Host {
    Host::open().unwrap()
}

/// The error of a machine that is created on `host`. Its devices must not even be asked for.
#[track_caller]
fn error(host: Host, mut config: Config) -> VmError {
    config.add_devices = Box::new(|_, _, _| panic!("a VM was created"));
    match Machine::new(host, config) {
        Err(MachineError::Vm(error)) => error,
        other => panic!("{other:?}"),
    }
}

#[test]
fn only_images_of_4_mib_are_accepted() {
    for len in [
        0,
        1,
        IMAGE / 2,
        IMAGE - 4096,
        IMAGE - 1,
        IMAGE + 1,
        IMAGE * 2,
    ] {
        let error = error(host(), config(vec![0xf4; len], 1));
        let text = error.to_string();
        assert!(
            matches!(error, VmError::FirmwareSize { len: found, expected }
                if found == len as u64 && expected == IMAGE as u64),
            "{text}"
        );
        assert!(text.contains(&len.to_string()), "{text}");
    }
    Machine::new(host(), config(vec![0xf4; IMAGE], 1)).unwrap();
}

#[test]
fn hosts_without_what_firmware_needs_are_refused() {
    let mut other = host();
    other.lose_read_only_memory();
    let found = error(other, config(vec![0; IMAGE], 1));
    assert!(matches!(found, VmError::NoReadOnlyMemory), "{found}");

    let mut other = host();
    other.change_cpuid(|cpuid| cpuid.retain(|leaf| leaf.function != 0x8000_0008));
    let found = error(other, config(vec![0; IMAGE], 1));
    assert!(matches!(found, VmError::AddressBitsUnknown), "{found}");
}

/// The firmware looks for its bridge only there.
#[test]
fn no_other_device_can_have_the_slot_of_the_bridge() {
    for (slot, is_free) in [(lpc::SLOT - 1, true), (lpc::SLOT, false)] {
        let mut config = config(vec![0; IMAGE], 1);
        config.add_devices = Box::new(move |vm, root, _| {
            root.add(slot, VirtioPci::rng(vm)?)?;
            Ok(())
        });
        match Machine::new(host(), config) {
            Ok(_) => assert!(is_free),
            Err(MachineError::Device(e)) => {
                assert!(!is_free);
                assert!(e.to_string().contains("31"), "{e}");
            }
            Err(e) => panic!("{e}"),
        }
    }
}

/// The field for the guest has the number with which the layout was made, for each vCPU, whatever
/// the host has. Without firmware, it has what KVM says.
#[test]
fn each_vcpu_knows_the_address_bits_of_the_layout() {
    let own = cpuid::uefi_address_bits(&host().supported_cpuid().unwrap()).unwrap();
    for (change, bits) in [
        (None, own),
        (Some(without_1_gib_pages as fn(&mut CpuId)), own.min(40)),
        (Some(with_bits::<39>), 39),
    ] {
        let mut host = host();
        if let Some(change) = change {
            host.change_cpuid(change);
        }
        let map = Firmware::address_map(&host, GIB).unwrap();
        assert_eq!(map, AddressMap::uefi(GIB, bits).unwrap());
        let image = vec![0; IMAGE];
        let builder = crate::vm::VmBuilder::with_firmware(
            &host,
            &map,
            Topology::one_package(5),
            crate::vm::RamAllocation::default(),
            &|| false,
            &image,
            None,
        );
        for vcpu in builder.unwrap().build().create_vcpus().unwrap() {
            let cpuid = vcpu.fd().get_cpuid2(kvm_bindings::KVM_MAX_CPUID_ENTRIES);
            let cpuid = cpuid.unwrap();
            let mut leaves = cpuid.as_slice().iter();
            let leaf = leaves.find(|leaf| leaf.function == 0x8000_0008).unwrap();
            assert_eq!(leaf.eax >> 16 & 0xff, bits, "vCPU {}", vcpu.id());
        }

        // Without firmware, this field stays as it is.
        let eax = |cpuid: &CpuId| {
            let mut leaves = cpuid.as_slice().iter();
            leaves.find(|l| l.function == 0x8000_0008).unwrap().eax
        };
        let expected = eax(&host.supported_cpuid().unwrap());
        let map = AddressMap::direct_boot(GIB, host.guest_address_bits().unwrap()).unwrap();
        let topology = Topology::one_package(5);
        let builder = crate::vm::VmBuilder::new(&host, &map, topology).unwrap();
        for vcpu in builder.build().create_vcpus().unwrap() {
            let cpuid = vcpu.fd().get_cpuid2(kvm_bindings::KVM_MAX_CPUID_ENTRIES);
            assert_eq!(eax(&cpuid.unwrap()), expected, "vCPU {}", vcpu.id());
        }
    }
}

/// The host must have at least as many.
fn with_bits<const BITS: u32>(cpuid: &mut CpuId) {
    for leaf in cpuid.as_mut_slice() {
        if leaf.function == 0x8000_0008 {
            leaf.eax = leaf.eax & !0xff_00ff | BITS;
        }
    }
}

fn without_1_gib_pages(cpuid: &mut CpuId) {
    for leaf in cpuid.as_mut_slice() {
        match leaf.function {
            0x8000_0001 => leaf.edx &= !(1 << 26),
            // At least 40, so that the missing pages decide.
            0x8000_0008 => leaf.eax = leaf.eax & !0xff | (leaf.eax & 0xff).max(40),
            _ => {}
        }
    }
}

/// Only one test with real firmware runs at a time.
fn alone() -> MutexGuard<'static, ()> {
    static RUNNING: Mutex<()> = Mutex::new(());
    RUNNING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What real firmware with an empty disk has written to the configuration space, when it has looked
/// for a boot loader there.
struct Placed {
    /// The BAR of the disk with its size.
    bar: AddressRange,
    /// The register that turns MMCONFIG on and says where it is.
    pciexbar: u64,
}

fn placed_by_firmware(host: Host) -> Placed {
    const PCIEXBAR: usize = 0x60;
    let _alone = alone();
    let (sender, functions) = std::sync::mpsc::channel();
    let disk = empty_disk();
    let mut config = config(firmware(), 2);
    config.add_devices = Box::new(move |vm, root, _| {
        let list = root.list();
        let (_, bridge) = list.functions().next().unwrap();
        let bridge = Arc::clone(bridge);
        let device = VirtioPci::disk(vm, &disk)?;
        sender.send((bridge, Arc::clone(&device)))?;
        root.add(DISK, device)?;
        Ok(())
    });
    let guest = Running::new(config, |config| Machine::new(host, config).unwrap());
    guest.wait_for(NO_BOOT_OPTION, 1);
    let output = guest.output.text();
    assert!(output.contains("Pci(0x2,0x0)"), "{output}");
    let (bridge, disk) = functions.recv().unwrap();
    let mut bars = disk.decoding().bars.into_iter().flatten();
    let (bar, address) = bars.next().unwrap();
    assert!(bars.next().is_none());
    let mut pciexbar = [0; 8];
    bridge.config_read(PCIEXBAR, &mut pciexbar);
    drop((bridge, disk));
    guest.end();
    Placed {
        bar: AddressRange::new(address.expect("the BAR is disabled"), bar.size).unwrap(),
        pciexbar: u64::from_le_bytes(pciexbar),
    }
}

/// The operating system finds MMCONFIG with the MCFG, but it was the firmware that has put it
/// there. The other tables and the memory map must not give the addresses to anything else.
fn check_mmconfig(pciexbar: u64, map: &AddressMap) {
    let number = |data: &[u8]| u64::from_le_bytes(data.try_into().unwrap());
    let [(_, tables), _] = acpi::firmware_files(&[0, 1], map, &[]);
    let find = |bytes: &[u8]| tables.windows(bytes.len()).position(|part| part == bytes);
    let mcfg = &tables[find(b"MCFG").unwrap()..];
    let (start, first_bus, last_bus) = (number(&mcfg[44..52]), mcfg[54], mcfg[55]);
    assert_eq!(first_bus, 0);
    let len = (u64::from(last_bus) + 1) * MIB;
    // It is enabled, and the bits for the size are those of 256 MiB.
    assert_eq!(pciexbar, start | 1);
    assert_eq!(len, 256 * MIB);

    let mmconfig = AddressRange::new(start, len).unwrap();
    let is_separate = |start: u64, end: u64| end <= mmconfig.start() || mmconfig.end() <= start;
    // The device with the reserved resources has it, and the root does not pass it on.
    find(&crate::aml::fixed_memory(mmconfig)).expect("MMCONFIG is not reserved");
    let windows = map.pci_windows();
    for window in windows.memory_32.into_iter().chain(windows.memory_64) {
        find(&crate::aml::window(crate::aml::Window::Memory, window)).unwrap();
        assert!(is_separate(window.start(), window.end()), "{window:x?}");
    }
    for entry in fw_cfg::e820(map).as_chunks::<20>().0 {
        let (start, len) = (number(&entry[..8]), number(&entry[8..16]));
        assert!(is_separate(start, start + len), "{start:#x} {len:#x}");
    }
}

/// The firmware chooses the window that the layout has (S-F4), so the BARs respond.
#[test]
fn firmware_puts_bars_into_the_window_of_the_layout() {
    let window = |start: u64, end: u64| AddressRange::new(start, end - start).unwrap();
    const UNUSED: u64 = 64 << 10;
    for (change, expected) in [
        (None, None),
        (
            Some(without_1_gib_pages as fn(&mut CpuId)),
            Some(window(512 * GIB, 768 * GIB)),
        ),
        // Here the reserved addresses that the firmware hears of are beyond the last possible one.
        (
            Some(with_bits::<39>),
            Some(window(384 * GIB, 512 * GIB - UNUSED)),
        ),
    ] {
        let mut host = host();
        if let Some(change) = change {
            host.change_cpuid(change);
        }
        let map = Firmware::address_map(&host, 256 * MIB).unwrap();
        let window = map.pci_windows().memory_64.unwrap();
        if let Some(expected) = expected {
            assert_eq!(window, expected);
        }
        let Placed { bar, pciexbar } = placed_by_firmware(host);
        check_mmconfig(pciexbar, &map);
        println!("{bar:x?} in {window:x?}");
        assert!(window.start() <= bar.start() && bar.end() <= window.end());
    }
}

// What a guest does to reset itself.
machine_code!(
    reset,
    "mov dx, 0xcf9",
    "mov al, 6",
    "out dx, al",
    "2: hlt",
    "jmp 2b"
);

/// The firmware says nothing if it cannot use the tables, so the output does not show it. This
/// finds the tables as an operating system does, from the root pointer on.
fn check_tables(guest: &Running, apic_ids: &[u32], map: &AddressMap) {
    let number = |data: &[u8]| {
        let mut bytes = [0; 8];
        bytes[..data.len()].copy_from_slice(data);
        u64::from_le_bytes(bytes)
    };
    let is_valid = |data: &[u8]| data.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte)) == 0;
    let table = |address: u64| {
        let len = number(&guest.handle.read_ram(address + 4, 4)) as usize;
        let table = guest.handle.read_ram(address, len);
        assert!(is_valid(&table), "{address:#x}: {table:x?}");
        table
    };

    // The real pointer is in the system table of the firmware. Its signature can also be in the
    // code of the firmware, but there the checksum is wrong.
    const RSDP: usize = 36;
    let low = map.ram_ranges()[0];
    let ram = guest.handle.read_ram(low.start(), low.len() as usize);
    let xsdts: BTreeSet<_> = (0..ram.len() - RSDP)
        .step_by(4)
        .map(|offset| &ram[offset..offset + RSDP])
        .filter(|data| data.starts_with(b"RSD PTR ") && is_valid(&data[..20]) && is_valid(data))
        .map(|data| number(&data[24..32]))
        .collect();
    assert_eq!(xsdts.len(), 1, "{xsdts:x?}");
    let xsdt = table(xsdts.into_iter().next().unwrap());
    assert!(xsdt.starts_with(b"XSDT"));
    let listed: Vec<_> = xsdt[36..]
        .as_chunks::<8>()
        .0
        .iter()
        .map(|a| table(number(a)))
        .collect();
    let find = |signature: &[u8]| {
        let mut found = listed.iter().filter(|table| table.starts_with(signature));
        let table = found
            .next()
            .unwrap_or_else(|| panic!("no {}", signature.escape_ascii()));
        assert!(found.next().is_none());
        table
    };
    let fadt = find(b"FACP");
    let dsdt = table(number(&fadt[140..148]));
    assert!(dsdt.starts_with(b"DSDT"));
    // Nothing changes the tables without addresses.
    let [(_, sent), _] = acpi::firmware_files(apic_ids, map, &[]);
    for table in [find(b"APIC"), find(b"MCFG"), &dsdt] {
        assert!(
            sent.windows(table.len()).any(|part| part == table),
            "{table:x?}"
        );
    }
}

#[test]
fn firmware_starts_again_after_a_reset_by_the_guest() {
    let _alone = alone();
    let map = Firmware::address_map(&host(), 256 * MIB).unwrap();
    let guest = Running::new(config(firmware(), 2), |config| {
        Machine::new(host(), config).unwrap()
    });
    for count in 1..=3 {
        guest.wait_for(NO_BOOT_OPTION, count);
        check_tables(&guest, &[0, 1], &map);
        if count < 3 {
            guest.handle.replace_code(reset());
        }
    }
    let statistics = guest.handle.reset_statistics();
    assert_eq!(statistics.count, 2);
    assert_eq!(statistics.last, Some(crate::control::ResetReason::Guest));
    // Each start prints the same.
    let output = guest.output.text();
    let starts: Vec<_> = output.split(NO_BOOT_OPTION).collect();
    let first = starts[0];
    assert!(
        starts[1].ends_with(first) && starts[2].ends_with(first),
        "{output}"
    );
    guest.end();
}

/// The value of the VM Generation ID has its place because the firmware leaves nothing of its own
/// there or around it, for example a copy of its code. This only compares the content after the
/// start. It cannot see that the firmware writes something and then restores what was there.
#[test]
fn the_firmware_leaves_the_place_of_the_generation_id_alone() {
    const START: u64 = 0xa_0000;
    const LEN: usize = 384 << 10;
    let _alone = alone();
    let id = GenerationId::random().unwrap();
    let mut config = config(firmware(), 2);
    config.generation_id = Some(id);
    config.add_devices = Box::new(|vm, _, _| {
        vm.write_ram(START, &[0xa5; LEN])?;
        Ok(())
    });
    let mut expected = vec![0xa5; LEN];
    let place = (vmgenid::ADDRESS - START) as usize;
    expected[place..place + 16].copy_from_slice(&id.to_bytes());
    let guest = Running::new(config, |config| Machine::new(host(), config).unwrap());
    for count in 1..=2 {
        guest.wait_for(NO_BOOT_OPTION, count);
        let ram = guest.handle.read_ram(START, LEN);
        let changed = ram.iter().zip(&expected).position(|(a, b)| a != b);
        assert_eq!(changed.map(|i| START + i as u64), None, "start {count}");
        guest.handle.reset().unwrap();
    }
    guest.end();
}

/// The state and the RAM of a VM whose firmware does nothing.
fn saved_vm() -> (SavedState, File) {
    let mut config = config(vec![0xf4; IMAGE], 2);
    let BootSource::Firmware(firmware) = &mut config.boot else {
        unreachable!("it has firmware");
    };
    firmware.boot_order = vec![3.into(), 2.into()];
    let guest = Running::new(config, |config| Machine::new(host(), config).unwrap());
    let start = Instant::now();
    while guest.handle.state() != VmState::Running {
        let result = guest.handle.result();
        assert!(result.is_none(), "{result:?}");
        assert!(start.elapsed() < LIMIT, "the VM does not run");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(guest.handle.blockers(IO_LIMIT), []);
    let (state, ram) = (empty_file(), empty_file());
    let files = SaveFiles {
        state: &state,
        ram: &ram,
    };
    guest.handle.save(&files, LIMIT, &|| false).unwrap();
    guest.end();
    (SavedState::read_from_file(&state).unwrap(), ram)
}

/// The data have all that the VM needs for its next reset, and the bridge is not in the configuration.
/// `tests/restore_uefi.rs` restores such VMs.
#[test]
fn the_vm_is_saved_with_its_firmware() {
    let (saved, _) = saved_vm();
    assert_eq!(saved.machine, MachineVersion::Uefi1);
    let contents = saved.contents;
    assert_eq!(contents.configuration.devices, []);
    let slots: Vec<_> = contents.pci.functions.iter().map(|f| f.slot).collect();
    assert_eq!(slots, [0, lpc::SLOT].map(PciSlot::from));
    let firmware = contents.firmware.unwrap();
    assert!(firmware.image.0.iter().all(|&byte| byte == 0xf4));
    assert_eq!(firmware.boot_order, [3, 2].map(PciSlot::from));
    let files = firmware.items.iter().filter(|item| item.key >= 0x20);
    assert!(files.count() > 5, "{:?}", firmware.items);
}

/// Otherwise, only KVM would refuse the image, after all of the RAM was read.
#[test]
fn a_host_without_read_only_memory_restores_no_vm_with_firmware() {
    for has_it in [false, true] {
        let (state, ram) = saved_vm();
        let mut other = host();
        if !has_it {
            other.lose_read_only_memory();
        }
        let mut config = config(Vec::new(), 2);
        config.boot = BootSource::SavedFirmware { variables: None };
        let saved = SavedVm {
            state,
            ram: &ram,
            generation_id: OnRestore::New,
            waits: false,
            time: GuestTime::Saved,
        };
        match Machine::restore(other, config, saved, &|| false) {
            Ok(_) => assert!(has_it),
            Err(MachineError::NotRestored(VmNotRestored::Vm(VmError::NoReadOnlyMemory))) => {
                assert!(!has_it);
            }
            Err(e) => panic!("{e}"),
        }
    }
}

/// The firmware would ignore the list without a message, or try another device.
#[test]
fn impossible_boot_orders_are_refused() {
    for (slots, is_possible) in [
        (vec![], true),
        (vec![1, 30], true),
        (vec![0], false),
        (vec![31], false),
        (vec![2, 3, 2], false),
    ] {
        let slots: Vec<PciSlot> = slots.into_iter().map(PciSlot::from).collect();
        let mut config = config(vec![0xf4; IMAGE], 1);
        config.boot = BootSource::Firmware(Firmware {
            image: vec![0xf4; IMAGE].into(),
            boot_order: slots.clone(),
            variables: None,
            info: Arc::default(),
        });
        match Machine::new(host(), config) {
            Ok(_) => assert!(is_possible, "{slots:?}"),
            Err(MachineError::BootOrder { slots: found }) => {
                assert!(!is_possible, "{slots:?}");
                assert_eq!(found, slots);
            }
            Err(e) => panic!("{e}"),
        }
    }
}

/// The firmware finds a disk behind a root port only with these paths.
#[test]
fn disks_behind_root_ports_can_be_in_the_order() {
    let behind = PciSlot::behind_port;
    let slots = [behind(10, 0), 3.into(), behind(4, 1), behind(30, 7)];
    assert!(Firmware::is_possible_order(&slots));
    let expected = "/pci@i0cf8/pci-bridge@a/scsi@0/disk@0,0\n\
        /pci@i0cf8/scsi@3/disk@0,0\n\
        /pci@i0cf8/pci-bridge@4/scsi@0,1/disk@0,0\n\
        /pci@i0cf8/pci-bridge@1e/scsi@0,7/disk@0,0\n\
        HALT\0";
    assert_eq!(boot_order(&slots), expected);
    for slots in [
        &[behind(4, 8)][..],
        &[behind(0, 0)],
        &[behind(31, 0)],
        &[behind(4, 1), behind(5, 1), behind(4, 1)],
    ] {
        assert!(!Firmware::is_possible_order(slots), "{slots:?}");
    }
}

/// Only a restore has it.
#[test]
fn a_new_vm_has_no_saved_firmware() {
    let mut config = config(vec![0xf4; IMAGE], 1);
    config.boot = BootSource::SavedFirmware { variables: None };
    let error = Machine::new(host(), config).unwrap_err();
    assert!(matches!(error, MachineError::NoSavedFirmware), "{error}");
}

fn empty_file() -> File {
    // SAFETY: the name is a valid string, and the result is a new descriptor.
    unsafe {
        let fd = libc::memfd_create(c"saved".as_ptr(), libc::MFD_CLOEXEC);
        assert!(fd >= 0, "{}", std::io::Error::last_os_error());
        File::from_raw_fd(fd)
    }
}

/// The keys and the order of the files belong to the machine (S-G5).
#[test]
fn the_firmware_can_read_the_configuration() {
    check_configuration(&AddressMap::uefi(5 * GIB, 46).unwrap(), None);
    // The kind of the entry, its length and the address, and nothing after them.
    let hardware = [2, 8, 0xfef1_0000_u64].map(u64::to_le_bytes).concat();
    assert_eq!(hardware.len(), 24);
    check_configuration(
        &AddressMap::uefi_with_variables(5 * GIB, 46).unwrap(),
        Some(("etc/hardware-info", hardware)),
    );
}

fn check_configuration(map: &AddressMap, last: Option<(&str, Vec<u8>)>) {
    let ram = crate::memory::GuestMemory::new(&map.ram_ranges()).unwrap();
    let apic_ids: Vec<_> = (0..3).collect();
    let (_bus, mut editor) = DeviceBus::new(map.clone());
    let hardware = Hardware {
        identity: &SystemIdentity {
            uuid: Uuid::parse("00112233-4455-6677-8899-aabbccddeeff"),
            serial_number: None,
        },
        topology: &Topology::one_package(3),
        processor: [1, 2],
        map,
    };
    let device = FwCfg::attach(
        &mut editor,
        Arc::new(ram),
        items(&apic_ids, &hardware, &[2.into(), 10.into(), 30.into()], &[]),
    )
    .unwrap();
    let read = |key: u16, len: usize| -> Vec<u8> {
        let _ = device.write(0, &key.to_le_bytes());
        let mut data = vec![0; len];
        for byte in &mut data {
            let _ = device.read(1, std::slice::from_mut(byte));
        }
        data
    };
    assert_eq!(read(0x05, 3), [3, 0, 0]);
    assert_eq!(read(0x0f, 3), [3, 0, 0]);
    let [(tables_name, tables), (loader_name, loader)] = acpi::firmware_files(&apic_ids, map, &[]);
    let [
        (entry_point_name, entry_point),
        (structures_name, structures),
    ] = smbios::firmware_files(&hardware);
    let mut files = vec![
        ("etc/e820", fw_cfg::e820(map)),
        (tables_name, tables),
        (loader_name, loader),
        ("opt/org.tianocore/IPv4PXESupport", b"no".to_vec()),
        (
            "bootorder",
            b"/pci@i0cf8/scsi@2/disk@0,0\n/pci@i0cf8/scsi@a/disk@0,0\n\
              /pci@i0cf8/scsi@1e/disk@0,0\nHALT\0"
                .to_vec(),
        ),
        (entry_point_name, entry_point),
        (structures_name, structures),
    ];
    files.extend(last);
    let directory = read(0x19, 4 + 64 * files.len());
    assert_eq!(directory[..4], [0, 0, 0, files.len() as u8]);
    for ((key, (name, content)), entry) in
        (0x20..).zip(&files).zip(directory[4..].as_chunks::<64>().0)
    {
        assert_eq!(entry[..4], (content.len() as u32).to_be_bytes());
        assert_eq!(entry[4..6], u16::to_be_bytes(key));
        let mut expected = [0; 56];
        expected[..name.len()].copy_from_slice(name.as_bytes());
        assert_eq!(entry[8..], expected);
        assert_eq!(read(key, content.len()), *content, "{name}");
    }
}
