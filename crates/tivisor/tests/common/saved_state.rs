//! A saved state with all items, without KVM.
//!
//! The tests in `src/saved/tests/formats.rs` compare the data of the releases with these values. So after a
//! release, nobody may change them. For something new, add another function that starts from these.

use kvm_bindings::{
    KVM_VCPUEVENT_VALID_NMI_PENDING, KVM_VCPUEVENT_VALID_PAYLOAD, KVM_VCPUEVENT_VALID_SHADOW,
    KVM_VCPUEVENT_VALID_SMM, KVM_VCPUEVENT_VALID_TRIPLE_FAULT, kvm_debugregs, kvm_regs, kvm_sregs2,
    kvm_vcpu_events,
};
use tivisor::address_map::AddressMap;
use tivisor::clock::ClockState;
use tivisor::interrupts::{IoapicState, Msi, PinState};
use tivisor::msix::MsixVector;
use tivisor::pci::PciSlot;
use tivisor::pci::{
    BarPlacement, DeviceState, HotplugPortState, PciBarState, PciFunctionState, PciState,
};
use tivisor::power::{GeneralEventState, Pm1State, PowerState};
use tivisor::rtc::{RtcState, Time};
use tivisor::saved::{
    Configuration, Contents, CpuidEntry, DeviceKind, DeviceSlot, FirmwareImage, FirmwareState,
    FwCfgState, ItemChecksum, SavedBy, VariablesState, VcpuConfiguration,
};
use tivisor::serial::SerialState;
use tivisor::smbios::{SerialNumber, SystemIdentity, Uuid};
use tivisor::topology::Topology;
use tivisor::uefi_variables::VariableDeviceState;
use tivisor::vcpu_state::{LapicState, Msr, VcpuState};
use tivisor::virtio::{
    BackendState, DiskContent, DiskState, NicState, Position, QueueRegistersState, QueueState,
    RecordedBlock, RegistersState, VirtioState, WrittenBlocks,
};
use tivisor_common::generation::{Generation, GenerationNumber, StoreId};
use tivisor_common::sha256::sha256;
use tivisor_common::variables::Phase;

/// The vector of the interrupt that waits for its EOI.
pub const VECTOR: u8 = 0x31;

/// Fills a struct of the KVM API, so that bytes next to each other are different.
///
/// # Safety
///
/// Any bytes have to be valid for `T`.
unsafe fn pattern<T: Copy>() -> T {
    let bytes: Vec<u8> = (1..=250).cycle().take(size_of::<T>()).collect();
    // SAFETY: there are enough bytes, and the caller guarantees that they are valid.
    unsafe { bytes.as_ptr().cast::<T>().read_unaligned() }
}

pub fn entry(function: u32) -> CpuidEntry {
    CpuidEntry {
        function,
        index: 1,
        flags: 1,
        eax: 0x1111_1111,
        ebx: 0x2222_2222,
        ecx: 0x3333_3333,
        edx: 0x4444_4444,
    }
}

pub fn vcpu(id: u32) -> VcpuState {
    // SAFETY: all of them consist of integers.
    let (general, mut special, debug): (kvm_regs, kvm_sregs2, kvm_debugregs) =
        unsafe { (pattern(), pattern(), pattern()) };
    // SAFETY: as above.
    let mut events: kvm_vcpu_events = unsafe { pattern() };
    events.flags = KVM_VCPUEVENT_VALID_NMI_PENDING
        | KVM_VCPUEVENT_VALID_SHADOW
        | KVM_VCPUEVENT_VALID_SMM
        | KVM_VCPUEVENT_VALID_PAYLOAD
        | KVM_VCPUEVENT_VALID_TRIPLE_FAULT;
    events.interrupt.shadow = 0;

    let mut lapic: [u8; 1024] = std::array::from_fn(|i| (i % 249) as u8);
    let mut set = |at: usize, value: u32| lapic[at..at + 4].copy_from_slice(&value.to_le_bytes());
    // The priority, which is also in CR8.
    set(0x80, 0x50);
    special.cr8 = 5;
    // The interrupt is in service and level-triggered.
    let bit = 1 << (VECTOR % 32);
    set(0x110, bit);
    set(0x190, bit);
    // The timer uses the TSC. The register with the LAPIC enabled belongs to it.
    special.apic_base = 0xfee0_0800;
    set(0x320, 0b10 << 17 | 0xec);
    set(0x380, 7);
    set(0x390, 6);
    VcpuState {
        id,
        mp_state: 3,
        general,
        special,
        xsave: vec![0x51, 0x52, 0x53],
        xcr0: 0x5455_5657_5859_5a5b,
        debug,
        lapic: LapicState::from_bytes(lapic),
        msrs: vec![
            Msr {
                index: 0x6061_6263,
                value: 0x6465_6667_6869_6a6b,
            },
            Msr {
                index: 0x6c6d_6e6f,
                value: 0x7071_7273_7475_7677,
            },
        ],
        tsc_deadline: 0x7879_7a7b_7c7d_7e7f,
        events,
        discarded_smi: true,
        discarded_shadow: false,
    }
}

pub fn clocks(vcpus: u32) -> ClockState {
    ClockState {
        kvmclock: 0x0102_0304_0506_0708,
        tsc: (0..vcpus)
            .map(|i| 0x1112_1314_1516_1700 + u64::from(i))
            .collect(),
        tsc_khz: 0x2122_2324,
        host_khz: 0x3132_3334,
        tsc_was_scaled: true,
        pm_timer: 0x0142_4344_4546_4748,
        real_time: 0x5152_5354_5556_5758,
        stopped: 0x0182_8384_8586_8788,
        tsc_offsets: (0..vcpus)
            .map(|i| 0x6162_6364_6566_6700 + u64::from(i))
            .collect(),
        was_common: false,
        error: 0x7172_7374_7576_7778,
    }
}

pub fn ioapic() -> IoapicState {
    let level = PinState {
        entry: 0x0200_0000_0001_8000 | u64::from(VECTOR),
        remote_irr: true,
        route: Some(Msi {
            address: 0xfee0_2000,
            data: 0xc000 | u32::from(VECTOR),
        }),
    };
    let mut pins = [PinState {
        entry: 0x1_0000,
        remote_irr: false,
        route: None,
    }; 24];
    pins[4] = level;
    IoapicState {
        selected: 0x18,
        id: 0x0a,
        pins,
    }
}

pub fn rtc() -> RtcState {
    let mut memory: [u8; 128] = std::array::from_fn(|i| i as u8 + 0x80);
    // These are registers.
    for at in [0, 2, 4, 6, 7, 8, 9, 0x0a, 0x0b, 0x0c, 0x0d, 0x32] {
        memory[at] = 0;
    }
    RtcState {
        index: 0x71,
        a: 0x26,
        b: 0x82,
        time: Time::Stopped(-0x0102_0304),
        offset: -0x0506_0708_090a,
        memory,
        host_time: 0x0b0c_0d0e_0f10_1112,
    }
}

pub fn power() -> PowerState {
    PowerState {
        pm1: Pm1State {
            status: 0x100,
            enable: 0x520,
            control: 0x1402,
        },
        general: GeneralEventState {
            status: 1,
            enable: 0,
        },
    }
}

pub fn serial() -> SerialState {
    SerialState {
        divisor: [0x0c, 0x0d],
        interrupt_enable: 0x0e,
        fifo_enabled: true,
        trigger: 2,
        line_control: 0x91,
        modem_control: 0x1b,
        scratch: 0x92,
        transmitter_event: false,
        received: vec![0xa1, 0xa2, 0xa3],
        overrun: true,
    }
}

/// A virtio device with one queue that runs, and one that does not.
pub fn virtio() -> VirtioState {
    let queue = |first: u8, enabled| QueueRegistersState {
        max_size: u16::from_le_bytes([first, 1]),
        size: u16::from_le_bytes([first, 2]),
        vector: u16::from_le_bytes([first, 3]),
        descriptors: u64::from_le_bytes([first, 4, 0, 0, 0, 0, 0, 0]),
        available: u64::from_le_bytes([first, 5, 0, 0, 0, 0, 0, 0]),
        used: u64::from_le_bytes([first, 6, 0, 0, 0, 0, 0, 0]),
        enabled,
    };
    VirtioState {
        registers: RegistersState {
            offered_features: 0x0102_0304_0506_0708,
            driver_features: 0x1112_1314_1516_1718,
            device_feature_select: 0x2122_2324,
            driver_feature_select: 0x3132_3334,
            status: 0x41,
            config_vector: 0x4243,
            queue_select: 0x4445,
            queues: vec![queue(0x46, true), queue(0x47, false)],
            isr: 0x48,
            config: vec![0x49, 0x4a, 0x4b, 0x4c],
            generation: 0x4d,
            generation_read: true,
        },
        config_changed: false,
        running: true,
        rings: vec![
            Some(QueueState {
                position: Position {
                    next_available: 0x5152,
                    next_used: 0x5354,
                },
                put_back: vec![0x5556, 0x5758],
                ended: vec![(0x5960, 0x6162_6364)],
            }),
            None,
        ],
        vectors: vec![
            MsixVector {
                address: 0x7172_7374_7576_7778,
                data: 0x797a_7b7c,
                masked: true,
                pending: false,
            },
            MsixVector {
                address: 1,
                data: 2,
                masked: false,
                pending: true,
            },
        ],
        backend: BackendState::Empty,
    }
}

/// The host bridge, and virtio devices in these slots.
pub fn pci(slots: &[u8]) -> PciState {
    let mut functions = vec![PciFunctionState {
        slot: 0.into(),
        registers: vec![0x81, 0x82, 0x83],
        bars: [None; 6],
        device: DeviceState::Empty,
    }];
    functions.extend(slots.iter().map(|&slot| {
        let mut bars = [None; 6];
        bars[4] = Some(PciBarState {
            size: 0x4000,
            placement: BarPlacement::Visible,
        });
        PciFunctionState {
            slot: slot.into(),
            registers: vec![0x91, 0x92],
            bars,
            device: DeviceState::Virtio(virtio()),
        }
    }));
    PciState {
        config_address: 0x8000_f8a4,
        reset_control: 0x06,
        functions,
    }
}

/// Makes the last device a disk with a failed flush.
fn add_disk(configuration: &mut Configuration, pci: &mut PciState) {
    configuration.devices.last_mut().unwrap().kind = DeviceKind::VirtioDisk;
    let DeviceState::Virtio(state) = &mut pci.functions.last_mut().unwrap().device else {
        unreachable!("all others are virtio devices");
    };
    state.config_changed = true;
    state.backend = BackendState::Disk(DiskState {
        id: vec![0x64, 0x65, 0x66],
        flush_error: Some(0x0102_0304),
        content: Box::new(DiskContent {
            recent: vec![
                WrittenBlocks {
                    first: 0x0506,
                    last: 0x0708,
                },
                WrittenBlocks { first: 9, last: 9 },
            ],
            flushed: vec![WrittenBlocks { first: 9, last: 9 }],
            chosen: 4,
            blocks: vec![
                RecordedBlock {
                    block: 0x0708,
                    checksum: 0x0a0b_0c0d,
                },
                RecordedBlock {
                    block: 0,
                    checksum: 0x0e0f_1011,
                },
            ],
        }),
    });
}

/// Makes the device before the last one a network interface.
fn add_nic(configuration: &mut Configuration, pci: &mut PciState) {
    configuration.devices.iter_mut().nth_back(1).unwrap().kind = DeviceKind::VirtioNic;
    let function = pci.functions.iter_mut().nth_back(1).unwrap();
    let DeviceState::Virtio(state) = &mut function.device else {
        unreachable!("it is a virtio device");
    };
    state.backend = BackendState::Nic(NicState {
        checksum: true,
        tcp4: false,
        tcp6: true,
        queue_pairs: 0x0708,
    });
}

/// Everything about a VM with three devices, the last of which are a network interface and a disk.
pub fn contents(vcpus: u32, leaves: u32, ram: u64) -> Contents {
    let slots = [1, 30, 31];
    let topology = Topology::one_package(vcpus);
    let cpuid: Vec<_> = (0..leaves).map(entry).collect();
    let mut configuration = Configuration {
        topology,
        vcpus: vec![VcpuConfiguration { cpuid }; vcpus as usize],
        addresses: AddressMap::direct_boot(ram, 46).unwrap(),
        devices: slots
            .map(|slot| DeviceSlot {
                slot: slot.into(),
                kind: DeviceKind::VirtioRng,
            })
            .to_vec(),
        identity: SystemIdentity {
            uuid: Uuid::parse("d1d2d3d4-d5d6-d7d8-d9da-dbdcdddedfe0"),
            serial_number: SerialNumber::new("S/N 1"),
        },
    };
    let mut pci = pci(&slots);
    add_nic(&mut configuration, &mut pci);
    add_disk(&mut configuration, &mut pci);
    Contents {
        saved_by: SavedBy::new("tivisor 1.2.3").unwrap(),
        configuration,
        vcpus: (0..vcpus).map(vcpu).collect(),
        clocks: clocks(vcpus),
        ioapic: ioapic(),
        rtc: rtc(),
        power: power(),
        serial: serial(),
        pci,
        firmware: None,
        variables: None,
    }
}

/// Adds a root port in slot 5, and puts all devices but the first one behind it.
#[allow(dead_code, reason = "not all tests need it")]
pub fn add_root_port(contents: &mut Contents) {
    let port = DeviceSlot {
        slot: 5.into(),
        kind: DeviceKind::RootPort,
    };
    for (number, device) in (0..).zip(&mut contents.configuration.devices[1..]) {
        let slot = PciSlot::behind_port(5, number);
        let mut functions = contents.pci.functions.iter_mut();
        let function = functions.find(|function| function.slot == device.slot);
        function.unwrap().slot = slot;
        device.slot = slot;
    }
    contents.configuration.devices.insert(1, port);
    let port = PciFunctionState {
        slot: 5.into(),
        registers: vec![0xb1; 4096],
        bars: [None; 6],
        device: DeviceState::Empty,
    };
    // After the host bridge and the first device.
    contents.pci.functions.insert(2, port);
}

/// Adds root ports for hotplug in the slots 5 to 8. The first one is empty. Behind the others are the
/// network interface, the disk, and another disk that is the same.
///
/// Each value in the state of the ports is `true` for other ports, so that another order is noticed. All
/// ports have values that can be together (7.1 in `07-hotplug.md`).
#[allow(dead_code, reason = "not all tests need it")]
pub fn add_hotplug_ports(contents: &mut Contents) {
    let devices = &mut contents.configuration.devices;
    let functions = &mut contents.pci.functions;
    // The host bridge and the first device stay.
    let mut behind = devices.split_off(1).into_iter().zip(functions.split_off(2));
    let (nic, disk) = (behind.next().unwrap(), behind.next().unwrap());
    // The event for hotplug.
    let event = 1 << 1;
    contents.power.general.status |= event;
    contents.power.general.enable |= event;
    let contents = [None, Some(nic), Some(disk.clone()), Some(disk)];
    for (slot, content) in (5..).zip(contents) {
        let state = HotplugPortState {
            // The first port is empty, so it asks for nothing.
            check_pending: slot == 6,
            eject_pending: slot == 6,
            is_removing: slot >= 6,
            is_kept: slot == 8,
            leaves_boot_order: [5, 8].contains(&slot),
            guest_was_ready: true,
        };
        devices.push(DeviceSlot {
            slot: slot.into(),
            kind: DeviceKind::HotplugPort,
        });
        functions.push(PciFunctionState {
            slot: slot.into(),
            registers: vec![0xb2; 4096],
            bars: [None; 6],
            device: DeviceState::HotplugPort(state),
        });
        if let Some((mut device, mut function)) = content {
            device.slot = PciSlot::behind_port(slot, 0);
            function.slot = device.slot;
            devices.push(device);
            functions.push(function);
        }
    }
}

/// The width of the addresses in [`uefi_contents`].
#[allow(dead_code, reason = "not all tests need it")]
pub const UEFI_BITS: u32 = 39;

/// The example for a VM that starts from firmware, with a network interface and a disk. Slot 31
/// has the bridge.
#[allow(dead_code, reason = "not all tests need it")]
pub fn uefi_contents(vcpus: u32, leaves: u32, ram: u64) -> Contents {
    let mut contents = contents(vcpus, leaves, ram);
    let leaf = |function, eax, edx| CpuidEntry {
        index: 0,
        flags: 0,
        eax,
        edx,
        ..entry(function)
    };
    for vcpu in &mut contents.configuration.vcpus {
        // Pages of 1 GiB, and the width for the guest.
        vcpu.cpuid.push(leaf(0x8000_0001, 0, 1 << 26));
        vcpu.cpuid
            .push(leaf(0x8000_0008, UEFI_BITS << 16 | 0x302e, 0));
    }
    contents.configuration.addresses = AddressMap::uefi(ram, UEFI_BITS).unwrap();
    contents.configuration.devices.remove(0);
    contents.pci.functions.remove(1);
    for (i, slot) in [(0, 2), (1, 30)] {
        contents.configuration.devices[i].slot = slot.into();
        contents.pci.functions[i + 1].slot = slot.into();
    }
    contents.pci.functions.push(PciFunctionState {
        slot: 31.into(),
        registers: vec![0xa1, 0xa2],
        bars: [None; 6],
        device: DeviceState::Empty,
    });
    let image: Vec<u8> = (0..4 << 20).map(|i: u32| (i % 251) as u8).collect();
    contents.firmware = Some(FirmwareState {
        image: FirmwareImage(image.into()),
        boot_order: vec![2.into()],
        items: vec![
            ItemChecksum {
                key: 5,
                checksum: 0x0102_0304,
            },
            ItemChecksum {
                key: 0x20,
                checksum: 0x0506_0708,
            },
        ],
        device: FwCfgState {
            key: 0x1112,
            position: 0x1314_1516,
            dma_high: 0x1718_191a,
            loader_selected: true,
        },
    });
    contents
}

/// The same VM, but another process keeps its UEFI variables.
#[allow(dead_code, reason = "not all tests need it")]
pub fn uefi_variables_contents(vcpus: u32, leaves: u32, ram: u64) -> Contents {
    let mut contents = uefi_contents(vcpus, leaves, ram);
    contents.configuration.addresses = AddressMap::uefi_with_variables(ram, UEFI_BITS).unwrap();
    let image = &contents.firmware.as_ref().unwrap().image.0;
    let digits = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let (source, hash) = (digits(&[0xe1; 20]), digits(&sha256(image)));
    let info = format!(
        "tivisor-firmware-info 1\nkind variables\nedk2 {source}\noptions -D A\nsha256 {hash}\n"
    );
    contents.variables = Some(VariablesState {
        image_info: info.into(),
        device: VariableDeviceState {
            size: 0x2122_2324,
            address: 0x2526_2728_292a_2b2c,
            status: 0x11,
            phase: Phase::ReadyToBoot,
            was_used: true,
        },
        generation: Generation {
            store: StoreId::from_bytes([
                0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x3b, 0x3c, 0x3d, 0x3e,
                0x3f, 0x40,
            ]),
            number: GenerationNumber {
                owner: 0x4142_4344_4546_4748,
                sequence: 0x494a_4b4c_4d4e_4f50,
            },
            hash: Generation::hash_of(sha256(b"the variables")),
        },
        state: vec![0x51, 0x52, 0x53],
    });
    contents
}
