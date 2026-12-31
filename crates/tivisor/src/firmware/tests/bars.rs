//! Whether the BARs that the VMM accepts before the start are those that real firmware can place
//! (S-F4).
//!
//! The firmware chooses the addresses, and another image may choose others. The tests compare them
//! only because a difference shows that the two do not calculate the same. What the product needs is
//! that everything it accepts gets an address.

use std::sync::atomic::{AtomicBool, Ordering};

use super::*;
use crate::bars::{self, BarId, BarsDoNotFit, Requirements};
use crate::bus::ConfigChange;
use crate::config_space::{Bar, BarKind, BridgeWindows, ConfigSpace, Decoding, Identity};
use crate::device_state::random_numbers;
use crate::machine::MachineHandle;
use crate::pci::{IoCompletion, PciSlot, SlowOperations, StopCompletion};
use crate::pci_state::{DeviceNotRestored, DeviceNotSaved, DeviceState, Saveable};
use crate::saved::DeviceKind;
use crate::test_device::TestDevice;

const LOW: BarKind = BarKind::Memory32;
const HIGH: BarKind = BarKind::Memory64 { prefetchable: true };
const HIGH_OR_LOW: BarKind = BarKind::Memory64 {
    prefetchable: false,
};
const PAGE: u64 = 4096;

/// A device with its place.
type Device = (PciSlot, Vec<(u8, Bar)>);

/// A host whose guests have these physical address bits, if this one has so many.
fn host_with(bits: u32) -> Option<Host> {
    let mut host = host();
    let change = match bits {
        37 => with_bits::<37>,
        39 => with_bits::<39>,
        40 => with_bits::<40>,
        42 => with_bits::<42>,
        46 => with_bits::<46>,
        _ => panic!("add {bits} here"),
    };
    if host.uefi_address_bits().unwrap() < bits {
        println!("NOT TESTED: this host has less than {bits} physical address bits for UEFI");
        return None;
    }
    host.change_cpuid(change);
    Some(host)
}

/// One device for as many BARs as it can have, at each of these places.
fn devices(
    places: impl IntoIterator<Item = PciSlot>,
    kind: BarKind,
    sizes: impl IntoIterator<Item = u64>,
) -> Vec<Device> {
    let step = match kind {
        BarKind::Memory64 { .. } => 2,
        BarKind::Memory32 | BarKind::Ports => 1,
    };
    let sizes: Vec<_> = sizes.into_iter().collect();
    let mut places = places.into_iter();
    let parts = sizes.chunks(6 / step);
    parts
        .map(|sizes| {
            let bars = sizes.iter().enumerate();
            let bars = bars.map(|(i, &size)| ((i * step) as u8, Bar { kind, size }));
            (places.next().unwrap(), bars.collect())
        })
        .collect()
}

/// The slots that are free on bus 0.
fn on_bus_0() -> impl Iterator<Item = PciSlot> {
    (5..lpc::SLOT).map(PciSlot::on_bus_0)
}

fn behind(port: u8) -> impl Iterator<Item = PciSlot> {
    (0..8).map(move |function| PciSlot::behind_port(port, function))
}

/// The sizes of the fewest BARs that need exactly so many addresses.
fn powers(total: u64) -> impl Iterator<Item = u64> {
    (0..64)
        .rev()
        .map(|bit| 1 << bit)
        .filter(move |size| total & size != 0)
}

/// A machine with a disk and these devices. `tell` gets all of them, as the VMM sees them.
fn config_with(
    ram: u64,
    devices: &[(PciSlot, Arc<TestDevice>)],
    tell: impl FnMut(&PciRoot) + Send + 'static,
) -> Config {
    config_with_ports(ram, devices, &[], tell)
}

/// The same, and these root ports are for hotplug, with or without a device.
fn config_with_ports(
    ram: u64,
    devices: &[(PciSlot, Arc<TestDevice>)],
    hotplug_ports: &[u8],
    mut tell: impl FnMut(&PciRoot) + Send + 'static,
) -> Config {
    let mut config = config(firmware(), 2);
    config.ram = ram;
    let devices = devices.to_vec();
    let hotplug_ports = hotplug_ports.to_vec();
    let disk = empty_disk();
    config.add_devices = Box::new(move |vm, root, _| {
        root.add(DISK, VirtioPci::disk(vm, &disk)?)?;
        let mut ports = std::collections::BTreeMap::<u8, Vec<Arc<dyn PciFunction>>>::new();
        for (slot, device) in &devices {
            let device = Arc::<TestDevice>::clone(device);
            match slot.function() {
                None => root.add(slot.device(), device)?,
                Some(_) => ports.entry(slot.device()).or_default().push(device),
            }
        }
        for &port in &hotplug_ports {
            root.add_hotplug_port(port, ports.remove(&port).unwrap_or_default())?;
        }
        for (port, functions) in ports {
            root.add_behind_port(port, functions)?;
        }
        tell(root);
        Ok(())
    });
    config
}

/// The address in the registers of a BAR.
fn address(device: &dyn PciFunction, index: u8, bar: Bar) -> u64 {
    let mut value = [0; 8];
    device.config_read(0x10 + usize::from(index) * 4, &mut value);
    match bar.kind {
        BarKind::Memory64 { .. } => u64::from_le_bytes(value) & !0xf,
        BarKind::Ports => u64::from(u32::from_le_bytes(value[..4].try_into().unwrap()) & !0b11),
        BarKind::Memory32 => u64::from(u32::from_le_bytes(value[..4].try_into().unwrap()) & !0xf),
    }
}

/// What the VMM says about a VM, after the firmware has shown whether it is right.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Found {
    Fits,
    /// The firmware cannot place the BARs either, or it leaves out what a port for hotplug needs.
    DoesNotFit(BarsDoNotFit),
    /// The firmware could place them. This refuses more than necessary, but does no harm.
    WouldFit(BarsDoNotFit),
}

/// Starts real firmware with these devices, whether the VMM accepts them or not. Everything that the
/// VMM accepts must get an address.
#[track_caller]
fn compare(host: impl Fn() -> Host, ram: u64, all: &[Device]) -> Found {
    compare_with_ports(host, ram, all, &[])
}

/// The windows in the registers of a root port.
fn windows_of(port: &dyn PciFunction) -> BridgeWindows {
    BridgeWindows::of_registers(std::array::from_fn(|i| {
        let mut value = [0; 4];
        port.config_read(0x20 + i * 4, &mut value);
        u32::from_le_bytes(value)
    }))
}

/// The same, and these root ports are for hotplug. Those that the VMM accepts must also have windows for
/// a device that comes later.
#[track_caller]
fn compare_with_ports(
    host: impl Fn() -> Host,
    ram: u64,
    all: &[Device],
    hotplug_ports: &[u8],
) -> Found {
    let devices: Vec<_> = all
        .iter()
        .map(|(slot, bars)| {
            let device = match slot.function() {
                None => TestDevice::with_bars(bars),
                Some(_) => TestDevice::behind_port(bars),
            };
            (*slot, Arc::new(device))
        })
        .collect();
    let (sender, needs) = std::sync::mpsc::channel();
    let tell = move |root: &PciRoot| sender.send(root.list().requirements()).unwrap();
    let config = config_with_ports(ram, &devices, hotplug_ports, tell);
    let decision = match Machine::new(host(), config) {
        Ok(_) => Ok(()),
        Err(MachineError::Bars(e)) => Err(e),
        Err(e) => panic!("{e}"),
    };
    let needs = needs.recv().unwrap();

    let _alone = alone();
    let hide = |are_hidden| {
        for (_, device) in &devices {
            device.hide_bars(are_hidden);
        }
    };
    hide(true);
    let host = host();
    let map = Firmware::address_map(&host, ram).unwrap();
    let (created, is_created) = std::sync::mpsc::channel();
    let (go_on, may_go_on) = std::sync::mpsc::channel::<()>();
    let (sender, functions) = std::sync::mpsc::channel();
    let config = config_with_ports(ram, &devices, hotplug_ports, move |root| {
        let list = root.list();
        let functions = list.functions().map(|(slot, f)| (slot, Arc::clone(f)));
        sender.send(functions.collect::<Vec<_>>()).unwrap();
    });
    let guest = std::thread::scope(|scope| {
        let guest = scope.spawn(|| {
            Running::new(config, move |config| {
                let machine = Machine::new(host, config).unwrap();
                created.send(()).unwrap();
                may_go_on.recv().unwrap();
                machine
            })
        });
        is_created.recv().unwrap();
        hide(false);
        go_on.send(()).unwrap();
        guest.join().unwrap()
    });
    guest.wait_until("result of the firmware", |output| {
        output.contains(NO_BOOT_OPTION) || !guest.bar_events().is_empty()
    });
    let events = guest.bar_events();
    let functions = functions.recv().unwrap();
    let function = |place: PciSlot| {
        let mut all = functions.iter();
        &*all.find(|(slot, _)| *slot == place).unwrap().1
    };
    let windows = Firmware::windows_for_bars(&map);
    let reserved = {
        let ports = Requirements {
            bars: Vec::new(),
            hotplug_ports: hotplug_ports.to_vec(),
        };
        bars::assign(&ports, &windows).unwrap().ports
    };
    let len = |window: Option<AddressRange>| window.map_or(0, AddressRange::len);
    let has_reserved = |(&port, reserved): (&u8, &BridgeWindows)| {
        let found = windows_of(function(port.into()));
        len(found.memory_32) >= len(reserved.memory_32)
            && len(found.memory_64) >= len(reserved.memory_64)
    };
    let has_all = reserved.iter().all(has_reserved);
    let found = match decision {
        Err(e) if events.is_empty() && has_all => Found::WouldFit(e),
        Err(e) => Found::DoesNotFit(e),
        Ok(()) => {
            assert!(events.is_empty(), "{ram:#x} {all:x?}: {events:x?}");
            // Without this, the firmware would go on, and a device could not come later.
            assert_eq!(reserved.len(), hotplug_ports.len());
            assert!(has_all, "{ram:#x} {all:x?} {hotplug_ports:?}");
            Found::Fits
        }
    };
    if found == Found::Fits {
        // Those that take equally many addresses can be in another order. The smallest take a page.
        let taken_by = |bar: Bar| match bar.kind {
            BarKind::Ports => bar.size,
            _ => bar.size.max(4096),
        };
        let bars = &needs.bars;
        let mut placed = Vec::new();
        for &(id, bar) in bars {
            placed.push((taken_by(bar), address(function(id.slot), id.bar, bar)));
        }
        let assignment = bars::assign(&needs, &windows).unwrap();
        // As for the BARs: those of the same size can be in another order.
        let of_ports: Vec<_> = hotplug_ports
            .iter()
            .map(|&port| windows_of(function(port.into())))
            .collect();
        let expected: Vec<_> = hotplug_ports
            .iter()
            .map(|port| assignment.ports[port])
            .collect();
        let ends = |all: &[BridgeWindows], high: bool| {
            let windows = all
                .iter()
                .map(|w| if high { w.memory_64 } else { w.memory_32 });
            let mut all: Vec<_> = windows.map(|w| w.map(|w| (w.len(), w.start()))).collect();
            all.sort_unstable();
            all
        };
        for high in [false, true] {
            assert_eq!(
                ends(&of_ports, high),
                ends(&expected, high),
                "{ram:#x} {all:x?}"
            );
        }
        let calculated = assignment.bars;
        let size_of = |id| taken_by(bars.iter().find(|(other, _)| *other == id).unwrap().1);
        let calculated = calculated.into_iter();
        let mut calculated: Vec<_> = calculated.map(|(id, a)| (size_of(id), a)).collect();
        placed.sort_unstable();
        calculated.sort_unstable();
        assert_eq!(placed, calculated, "{ram:#x} {all:x?}");
    }
    guest.end_with_bar_events();
    found
}

/// Without ports for hotplug.
fn only_bars(bars: impl IntoIterator<Item = (BarId, Bar)>) -> Requirements {
    Requirements {
        bars: bars.into_iter().collect(),
        hotplug_ports: Vec::new(),
    }
}

/// The size of the BAR of a disk.
fn size_of_disk() -> u64 {
    let (sender, bars) = std::sync::mpsc::channel();
    let tell = move |root: &PciRoot| sender.send(root.list().requirements().bars).unwrap();
    Machine::new(host(), config_with(256 * MIB, &[], tell)).unwrap();
    let bars = bars.recv().unwrap();
    assert_eq!(bars.len(), 1);
    assert_eq!(bars[0].1.kind, HIGH);
    bars[0].1.size
}

/// The windows can be full to the last address, and nothing more fits.
#[test]
fn firmware_can_fill_the_windows_exactly() {
    let disk = size_of_disk();
    for (bits, ram) in [
        (37, 256 * MIB),
        (39, 3 * GIB),
        (40, 256 * MIB),
        (46, 5 * GIB),
    ] {
        let Some(host) = host_with(bits) else {
            continue;
        };
        let windows = Firmware::address_map(&host, ram).unwrap().pci_windows();
        let host = || host_with(bits).unwrap();
        let high = windows.memory_64.unwrap().len();
        let low = windows.memory_32.unwrap().len();
        // What is not a multiple of 1 MiB cannot be behind a port.
        let rest = (high - 1) % MIB + 1;
        let mut port = devices(behind(4), HIGH, powers(high - rest));
        port.extend(devices(on_bus_0(), HIGH_OR_LOW, powers(rest - disk)));
        let mut small = devices(on_bus_0(), LOW, powers(low - 2 * PAGE));
        // Each takes a page.
        let place = PciSlot::on_bus_0(4);
        small.extend(devices([place], LOW, [0x100, 0x10]));
        for (kind, full) in [
            (HIGH, devices(on_bus_0(), HIGH, powers(high - disk))),
            (HIGH, port),
            (LOW, devices(on_bus_0(), LOW, powers(low))),
            (LOW, small),
            (LOW, devices(behind(4), HIGH_OR_LOW, powers(low))),
        ] {
            println!("{bits} bits, {ram:#x}, {kind:?}");
            assert_eq!(compare(host, ram, &full), Found::Fits);
            let mut more = full;
            more.extend(devices([PciSlot::on_bus_0(3)], kind, [0x10]));
            let found = compare(host, ram, &more);
            let Found::DoesNotFit(error) = found else {
                panic!("{found:?}");
            };
            assert_eq!(error.missing, PAGE.into());
        }
    }
}

/// The firmware reserves windows for each port for hotplug, as the VMM has calculated them. If there is
/// no room for that, the firmware goes on without them, but the VMM refuses the VM.
///
/// Many BARs take minutes, so usually only one map is tested with them. `TIVISOR_BAR_CASES` with any
/// value tests all.
#[test]
fn firmware_reserves_windows_for_hotplug() {
    const PORTS: [u8; 4] = [30, 29, 28, 27];
    let disk = size_of_disk();
    let all_cases = std::env::var_os("TIVISOR_BAR_CASES").is_some();
    let mut tested = 0;
    for (bits, ram) in [
        // The window has only 32 GiB, and nothing is reserved in it.
        (37, 256 * MIB),
        (39, 256 * MIB),
        (39, 400 * GIB),
        (40, 256 * MIB),
        (42, 3 * GIB),
        (46, 5 * GIB),
    ] {
        let Some(host) = host_with(bits) else {
            continue;
        };
        println!("{bits} bits, {ram:#x}");
        let map = Firmware::address_map(&host, ram).unwrap();
        let windows = Firmware::windows_for_bars(&map);
        let host = || host_with(bits).unwrap();
        assert_eq!(compare_with_ports(host, ram, &[], &PORTS), Found::Fits);
        // Smaller and larger than what is reserved, and a port of the other kind.
        let mixed = [
            devices(behind(29), HIGH, [64 << 10]),
            devices(behind(28), HIGH, [16 * GIB]),
            devices(behind(27), LOW, [8 * MIB]),
            devices(behind(4), HIGH, [GIB]),
        ]
        .concat();
        assert_eq!(compare_with_ports(host, ram, &mixed, &PORTS), Found::Fits);

        // These leave the space for two ports, below 4 GiB or above it. The largest BAR is larger than
        // what a port reserves, as large, or smaller.
        let low = windows.memory_32.unwrap().len();
        let high = windows.memory_64.unwrap().len();
        let mut cases = vec![(LOW, 1, low, 2 * MIB)];
        if high > 32 * GIB {
            cases.push((HIGH, 2, high, high.next_power_of_two() / 256));
        }
        for (kind, step, len, reserved) in cases {
            for largest in [len.next_power_of_two() / 4, reserved, reserved / 2] {
                // There is a disk above 4 GiB, too.
                let len = if kind == HIGH { len - disk } else { len };
                let mut rest = (len / reserved - 2) * reserved;
                let mut sizes = Vec::new();
                while rest > 0 {
                    let size = largest.min(1 << rest.ilog2());
                    sizes.push(size);
                    rest -= size;
                }
                if sizes.len() > 22 * 8 * 6 / step {
                    println!("  {kind:?} {largest:#x}: this needs more devices than there can be");
                    continue;
                }
                if sizes.len() > 10 && (bits, ram) != (39, 400 * GIB) && !all_cases {
                    continue;
                }
                println!("  {kind:?} {largest:#x}: {} BARs", sizes.len());
                tested += 1;
                let all = devices((4..26).flat_map(behind), kind, sizes);
                let found = compare_with_ports(host, ram, &all, &PORTS[..2]);
                assert_eq!(found, Found::Fits);
                // Without this one, everything fits.
                let found = compare_with_ports(host, ram, &all, &PORTS[..3]);
                let Found::DoesNotFit(error) = found else {
                    panic!("{found:?}");
                };
                assert!(error.is_for_hotplug, "{error:?}");
            }
        }
    }
    // On the smallest host that can test anything.
    assert!(tested >= 1 || host_with(37).is_none());
}

/// The firmware has fewer I/O ports for BARs than a VM without firmware.
#[test]
fn firmware_can_fill_its_ports_exactly() {
    let slots = || (3..lpc::SLOT).map(PciSlot::on_bus_0);
    let count = |number| devices(slots(), BarKind::Ports, std::iter::repeat_n(0x100, number));
    // Other sizes that take all ports too, in an order that would leave gaps.
    let sizes = [&[0x10; 2][..], &[0x80; 9], &[0x100; 155], &[0x20], &[0x40]];
    let sizes = sizes.concat();
    let mixed = devices(slots(), BarKind::Ports, sizes);
    for (all, missing) in [(count(160), None), (count(161), Some(0x100)), (mixed, None)] {
        let found = compare(host, 256 * MIB, &all);
        match (found, missing) {
            (Found::Fits, None) => {}
            (Found::DoesNotFit(error), Some(missing)) => {
                let expected = (BarKind::Ports, missing, None);
                assert_eq!((error.kind, error.missing, error.most_ram), expected);
            }
            _ => panic!("{} devices: {found:?}", all.len()),
        }
    }
    // Without firmware, there are more.
    let map = AddressMap::direct_boot(256 * MIB, 46).unwrap();
    let bars = |number| {
        let all = count(number).into_iter();
        let all = all.flat_map(|(slot, bars)| {
            bars.into_iter()
                .map(move |(bar, b)| (BarId { slot, bar }, b))
        });
        only_bars(all)
    };
    assert!(bars::assign(&bars(161), &map.pci_windows()).is_ok());
}

/// A BAR of 512 GiB, and 768 GiB in total. That needs 42 bits, because a quarter of the addresses is
/// for BARs.
#[test]
fn firmware_places_huge_bars() {
    const HUGE: u64 = 512 * GIB;
    let one = |port, size| devices(behind(port), HIGH, [size]);
    let cases = [
        one(4, HUGE),
        devices([PciSlot::on_bus_0(4)], HIGH, [HUGE]),
        // In one device, in two functions, and behind two ports.
        devices(behind(4), HIGH, [HUGE, HUGE / 2]),
        [
            (PciSlot::behind_port(4, 0), HUGE / 2),
            (PciSlot::behind_port(4, 1), HUGE),
        ]
        .map(|(slot, size)| (slot, vec![(0, Bar { kind: HIGH, size })]))
        .into(),
        [one(4, HUGE / 2), one(9, HUGE)].concat(),
        // As a graphics card has them.
        vec![(
            PciSlot::behind_port(4, 0),
            vec![
                (
                    0,
                    Bar {
                        kind: LOW,
                        size: 16 * MIB,
                    },
                ),
                (
                    1,
                    Bar {
                        kind: HIGH,
                        size: HUGE,
                    },
                ),
                (
                    3,
                    Bar {
                        kind: HIGH,
                        size: 32 * MIB,
                    },
                ),
            ],
        )],
    ];
    for bits in [42, 46] {
        if host_with(bits).is_none() {
            // The VMM must refuse them here.
            let device = Arc::new(TestDevice::behind_port(&cases[0][0].1));
            let slot = PciSlot::behind_port(4, 0);
            let config = config_with(256 * MIB, &[(slot, device)], |_| {});
            let error = Machine::new(host(), config).unwrap_err();
            assert!(matches!(error, MachineError::Bars(_)), "{error}");
            continue;
        }
        let host = || host_with(bits).unwrap();
        for case in &cases {
            assert_eq!(compare(host, 256 * MIB, case), Found::Fits);
        }
        // Another quarter would end at the last address, which no device may use.
        let mut more = cases[4].clone();
        more.extend(one(10, HUGE / 2));
        let found = compare(host, 256 * MIB, &more);
        assert_eq!(matches!(found, Found::Fits), bits == 46, "{found:?}");
        assert!(!matches!(found, Found::WouldFit(_)), "{found:?}");
    }
    // 40 bits are not enough.
    if host_with(40).is_some() {
        let found = compare(|| host_with(40).unwrap(), 256 * MIB, &cases[0]);
        let Found::DoesNotFit(error) = found else {
            panic!("{found:?}");
        };
        assert_eq!((error.slot, error.most_ram), (cases[0][0].0, None));
    }
}

/// Windows of ports with the same alignment and different sizes: the order decides whether they fit.
#[test]
fn firmware_leaves_the_smallest_gaps() {
    let Some(_) = host_with(37) else {
        return;
    };
    let ports = |sizes: &[&[u64]]| -> Vec<_> {
        let ports = (4..).zip(sizes);
        let all = ports.flat_map(|(port, sizes)| {
            devices(behind(port), HIGH, sizes.iter().map(|size| size * GIB))
        });
        all.collect()
    };
    for (sizes, fits) in [
        (&[&[8, 1][..], &[8, 2], &[2]][..], true),
        (&[&[8, 1], &[8, 2], &[4]], false),
        (&[&[8], &[8, 1], &[8, 2]], false),
        (&[&[8, 2], &[8], &[8, 4]], false),
        (&[&[8, 2], &[8, 4], &[2]], true),
        (&[&[16], &[8, 1]], true),
    ] {
        let found = compare(|| host_with(37).unwrap(), 256 * MIB, &ports(sizes));
        assert_eq!(found == Found::Fits, fits, "{sizes:?}: {found:?}");
    }
}

/// The advice about the RAM is true: with so much, the firmware starts with all BARs, and with a page
/// more, the VM is refused.
#[test]
fn the_advice_about_ram_is_right() {
    let bar = |kind, size| vec![(0, Bar { kind, size })];
    let port = PciSlot::behind_port(4, 0);
    for (bits, ram, bars, most) in [
        (46, 3 * GIB, bar(LOW, GIB), Some(2 * GIB)),
        (46, 2 * GIB, bar(LOW, 2 * GIB), None),
        // The window is larger if a quarter of all addresses is free behind the RAM.
        (39, 400 * GIB, bar(HIGH, 64 * GIB), Some(351 * GIB)),
        (39, 400 * GIB, bar(HIGH, 128 * GIB), None),
    ] {
        let Some(host) = host_with(bits) else {
            continue;
        };
        let all = [(port, bars)];
        let create = |ram| {
            let device = Arc::new(TestDevice::behind_port(&all[0].1));
            Machine::new(
                host_with(bits).unwrap(),
                config_with(ram, &[(port, device)], |_| {}),
            )
        };
        drop(host);
        let error = create(ram).unwrap_err();
        let MachineError::Bars(error) = error else {
            panic!("{error}");
        };
        assert_eq!(error.most_ram, most);
        let Some(most) = most else {
            assert!(error.to_string().ends_with("remove devices"), "{error}");
            continue;
        };
        // `--memory-mib` takes this number.
        assert_eq!(most % MIB, 0);
        let advice = format!("at most {} MiB of RAM", most / MIB);
        assert!(error.to_string().ends_with(&advice), "{error}");
        assert!(create(most + PAGE).is_err());
        let host = || host_with(bits).unwrap();
        assert_eq!(compare(host, most, &all), Found::Fits);
    }
}

/// The advice counts what a port for hotplug reserves: with less RAM, there is exactly room for the BARs.
#[test]
fn the_advice_about_ram_includes_ports_for_hotplug() {
    let windows = Firmware::windows_for_bars(&Firmware::address_map(&host(), 2 * GIB).unwrap());
    let all = devices(on_bus_0(), LOW, powers(windows.memory_32.unwrap().len()));
    for (ports, most) in [(&[][..], Some(2 * GIB)), (&[30], None)] {
        let devices = all
            .iter()
            .map(|(slot, bars)| (*slot, Arc::new(TestDevice::with_bars(bars))));
        let devices: Vec<_> = devices.collect();
        let config = config_with_ports(3 * GIB, &devices, ports, |_| {});
        let error = Machine::new(host(), config).unwrap_err();
        let MachineError::Bars(error) = error else {
            panic!("{error}");
        };
        assert_eq!(error.most_ram, most, "{ports:?}");
    }
}

/// The same without firmware.
#[test]
fn the_advice_about_ram_is_right_for_direct_boot() {
    let Some(host) = host_with(39) else {
        return;
    };
    drop(host);
    let create = |ram| {
        let kernel = crate::linux::Kernel::new(crate::linux::tests::image());
        let mut config = config(Vec::new(), 1);
        config.boot = BootSource::Kernel(kernel);
        config.ram = ram;
        config.add_devices = Box::new(|_, root, _| {
            let (kind, size) = (HIGH, 64 * GIB);
            root.add(
                4,
                Arc::new(TestDevice::with_bars(&[(0, Bar { kind, size })])),
            )?;
            Ok(())
        });
        Machine::new(host_with(39).unwrap(), config)
    };
    let error = create(400 * GIB).unwrap_err();
    let MachineError::Bars(error) = error else {
        panic!("{error}");
    };
    assert_eq!(error.most_ram, Some(351 * GIB));
    assert!(create(351 * GIB).is_ok());
    assert!(create(351 * GIB + PAGE).is_err());
}

/// The devices that a user can add today are never refused because of their BARs, whatever the host
/// and the RAM are.
#[test]
fn virtio_devices_always_fit() {
    let (kind, size) = (HIGH, size_of_disk());
    let everywhere: Vec<_> = (1..32).flat_map(behind).collect();
    let on_bus_0: Vec<_> = (1..32).map(PciSlot::on_bus_0).collect();
    let mut seen = Vec::new();
    for bits in 32..=52 {
        for layout in [AddressMap::uefi, AddressMap::direct_boot] {
            let changes = crate::address_map::ram_before_changes(1 << 46);
            for ram in changes.flat_map(|ram| [ram, ram + PAGE]).chain([256 * MIB]) {
                // Other VMs are refused because of their RAM.
                let Ok(map) = layout(ram, bits) else {
                    continue;
                };
                let windows = map.pci_windows();
                let high = windows.memory_64.unwrap();
                assert!(high.start().is_multiple_of(32 * GIB));
                // Only the length can make a difference then.
                let found = (windows.memory_32, high.len());
                if seen.contains(&found) {
                    continue;
                }
                seen.push(found);
                for slots in [&everywhere, &on_bus_0] {
                    let bars = slots
                        .iter()
                        .map(|&slot| (BarId { slot, bar: 0 }, Bar { kind, size }));
                    let mut needs = only_bars(bars);
                    assert!(bars::assign(&needs, &windows).is_ok(), "{bits} {ram:#x}");
                    // Nor with all ports for hotplug, whether they are empty or not.
                    needs
                        .bars
                        .retain(|(id, _)| id.slot.function().is_none_or(|function| function == 0));
                    for count in [needs.bars.len(), 0] {
                        needs.bars.truncate(count);
                        for ports in [1..32, 1..31] {
                            needs.hotplug_ports = ports.collect();
                            let result = bars::assign(&needs, &windows);
                            assert!(result.is_ok(), "{bits} {ram:#x}: {result:?}");
                        }
                    }
                }
            }
        }
    }
    println!("{seen:x?}");
    assert!(seen.len() > 10, "{seen:x?}");
}

/// A VM keeps the addresses of its first host. The BARs are not checked when it is restored, but at
/// the next reset, and that must not refuse it on a host with more bits.
#[test]
fn a_restored_vm_can_be_reset_on_a_host_with_more_bits() {
    let _alone = alone();
    let own = host().uefi_address_bits().unwrap();
    if own < 40 {
        println!("NOT TESTED: this host has less than 40 physical address bits for UEFI");
        return;
    }
    let disk = empty_disk();
    let config = |boot| {
        let (sender, disks) = std::sync::mpsc::channel();
        let mut config = config(Vec::new(), 2);
        config.boot = boot;
        let disk = disk.clone();
        config.add_devices = Box::new(move |vm, root, _| {
            let device = VirtioPci::disk(vm, &disk)?;
            sender.send(Arc::clone(&device))?;
            root.add(DISK, device)?;
            Ok(())
        });
        (config, disks)
    };
    // The registers, because the firmware can disable the BAR.
    let place = |disk: &Arc<VirtioPci>| {
        let bars = disk.decoding().bars;
        let index = bars.iter().position(Option::is_some).unwrap();
        address(&**disk, index as u8, bars[index].unwrap().0)
    };
    let narrow = || host_with(39).unwrap();
    let expected = Firmware::address_map(&narrow(), 256 * MIB).unwrap();
    let expected = expected.pci_windows().memory_64.unwrap().start();
    let other = Firmware::address_map(&host(), 256 * MIB).unwrap();
    assert_ne!(other.pci_windows().memory_64.unwrap().start(), expected);

    let (first, disks) = config(BootSource::Firmware(Firmware::new(firmware())));
    let guest = Running::new(first, move |config| Machine::new(narrow(), config).unwrap());
    guest.wait_for(NO_BOOT_OPTION, 1);
    // Nobody else may keep the device.
    assert_eq!(place(&disks.recv().unwrap()), expected);
    let (state, ram) = (empty_file(), empty_file());
    let files = SaveFiles {
        state: &state,
        ram: &ram,
    };
    guest.handle.save(&files, LIMIT, &|| false).unwrap();
    guest.end().wait_until_unused(LIMIT).unwrap();

    let state = SavedState::read_from_file(&state).unwrap();
    let (restored, disks) = config(BootSource::SavedFirmware { variables: None });
    let guest = Running::new(restored, move |config| {
        let saved = SavedVm {
            state,
            ram: &ram,
            generation_id: OnRestore::New,
            waits: false,
            time: GuestTime::Saved,
        };
        Machine::restore(host(), config, saved, &|| false).unwrap()
    });
    let start = Instant::now();
    while guest.handle.state() != VmState::Running {
        assert!(start.elapsed() < LIMIT, "the VM does not run");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(place(&disks.recv().unwrap()), expected);
    for count in 1..=2 {
        guest.handle.reset().unwrap();
        guest.wait_for(NO_BOOT_OPTION, count);
        assert_eq!(place(&disks.recv().unwrap()), expected);
    }
    guest.end();
}

/// A device with one BAR that can be saved, and can hide the BAR from the VMM.
struct HidingDevice {
    space: Mutex<ConfigSpace>,
    is_bar_hidden: AtomicBool,
}

impl HidingDevice {
    fn new(bar: Bar) -> Self {
        let mut space = ConfigSpace::new(&Identity {
            vendor: 0x1234,
            device: 0x5678,
            class: [0xff, 0, 0],
            ..Identity::default()
        });
        space.add_bar(0, bar);
        Self {
            space: Mutex::new(space),
            is_bar_hidden: AtomicBool::new(true),
        }
    }
}

impl PciFunction for HidingDevice {
    fn config_read(&self, offset: usize, data: &mut [u8]) {
        self.space.lock().unwrap().read(offset, data);
    }
    fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
        self.space.lock().unwrap().write(offset, data)
    }
    fn decoding(&self) -> Decoding {
        let mut decoding = self.space.lock().unwrap().decoding();
        if self.is_bar_hidden.load(Ordering::SeqCst) {
            decoding.bars = Default::default();
        }
        decoding
    }
    fn bar_read(&self, _: u8, _: u64, data: &mut [u8]) -> Option<ConfigChange> {
        data.fill(0);
        None
    }
    fn bar_write(&self, _: u8, _: u64, _: &[u8]) -> Option<ConfigChange> {
        None
    }
    fn bus_master_disabled(&self, _: &mut SlowOperations, io: IoCompletion) {
        io.complete();
    }
    fn stop(&self, stopped: StopCompletion) {
        stopped.complete();
    }
    fn resume(&self, _: &mut SlowOperations) {}
    fn oldest_io(&self) -> Option<Instant> {
        None
    }
    fn saveable(&self) -> Option<&dyn Saveable> {
        Some(self)
    }
}

impl Saveable for HidingDevice {
    fn config_space(&self) -> &Mutex<ConfigSpace> {
        &self.space
    }
    // It has the state of no other device.
    fn kind(&self) -> Option<DeviceKind> {
        Some(DeviceKind::VirtioRng)
    }
    fn state(&self) -> Result<DeviceState, DeviceNotSaved> {
        Ok(DeviceState::Empty)
    }
    fn set_state(&self, _: &DeviceState) -> Result<(), DeviceNotRestored> {
        Ok(())
    }
}

/// The same VM with a BAR that only fits on the new host. Its reset still calculates with the addresses
/// that it has, and less RAM is no advice for it.
#[test]
fn the_reset_of_a_restored_vm_does_not_use_the_addresses_of_the_host() {
    let _alone = alone();
    let narrow = || host_with(39);
    if narrow().is_none() || host().uefi_address_bits().unwrap() < 42 {
        println!("NOT TESTED: this host has too few physical address bits for UEFI");
        return;
    }
    let ram = 3 * GIB;
    let bar = Bar {
        kind: HIGH,
        size: 256 * GIB,
    };
    let place = PciSlot::on_bus_0(4);
    let bars = [(
        BarId {
            slot: place,
            bar: 0,
        },
        bar,
    )];
    let fits = |host: &Host, ram| {
        let map = Firmware::address_map(host, ram).unwrap();
        bars::assign(&only_bars(bars), &map.pci_windows()).is_ok()
    };
    assert!(!fits(&narrow().unwrap(), ram) && fits(&host(), ram));
    // So there would be an advice on this host.
    assert!(address_map::ram_before_changes(ram).any(|ram| fits(&host(), ram)));

    let device = Arc::new(HidingDevice::new(bar));
    let config = |boot| {
        let mut config = config(Vec::new(), 2);
        config.ram = ram;
        config.boot = boot;
        let device = Arc::clone(&device);
        config.add_devices = Box::new(move |_, root, _| {
            root.add(4, Arc::<HidingDevice>::clone(&device))?;
            Ok(())
        });
        config
    };
    let first = config(BootSource::Firmware(Firmware::new(firmware())));
    let guest = Running::new(first, move |config| {
        Machine::new(narrow().unwrap(), config).unwrap()
    });
    // Not until the end of the firmware: it finds the hidden BAR and has no address for it.
    let wait_until_it_runs = |handle: &MachineHandle| {
        let start = Instant::now();
        while handle.state() != VmState::Running {
            assert!(start.elapsed() < LIMIT, "the VM does not run");
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    wait_until_it_runs(&guest.handle);
    let (state, saved_ram) = (empty_file(), empty_file());
    let files = SaveFiles {
        state: &state,
        ram: &saved_ram,
    };
    guest.handle.save(&files, LIMIT, &|| false).unwrap();
    guest.end().wait_until_unused(LIMIT).unwrap();
    let saved = SavedVm {
        state: SavedState::read_from_file(&state).unwrap(),
        ram: &saved_ram,
        generation_id: OnRestore::New,
        waits: false,
        time: GuestTime::Saved,
    };
    let mut machine = Machine::restore(
        host(),
        config(BootSource::SavedFirmware { variables: None }),
        saved,
        &|| false,
    )
    .unwrap();
    let handle = machine.handle();
    std::thread::scope(|scope| {
        let guest = scope.spawn(|| machine.run());
        wait_until_it_runs(&handle);
        device.is_bar_hidden.store(false, Ordering::SeqCst);
        handle.reset().unwrap();
        let start = Instant::now();
        while !guest.is_finished() {
            if start.elapsed() >= LIMIT {
                handle.end();
                panic!("the VM goes on after the reset");
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let error = guest.join().unwrap().unwrap_err();
        let MachineError::Bars(error) = error else {
            panic!("{error}");
        };
        assert_eq!((error.slot, error.most_ram), (place, None));
    });
}

/// Many VMs whose BARs just fit, or just do not. `TIVISOR_BAR_CASES` is their number, and
/// `TIVISOR_BAR_SEED` chooses them.
#[test]
fn firmware_agrees_about_random_bars() {
    let number = |name, default: u64| match std::env::var(name) {
        Ok(value) => value.parse().unwrap(),
        Err(_) => default,
    };
    let count = number("TIVISOR_BAR_CASES", 8);
    let seed = number("TIVISOR_BAR_SEED", u64::from(std::process::id()));
    println!("TIVISOR_BAR_SEED={seed}");
    let mut random = random_numbers(seed);
    let mut results = [0; 3];
    for case in 0..count {
        let bits = [37, 39, 40, 42, 46][random() as usize % 5];
        let ram = [256 * MIB, 2 * GIB, 3 * GIB, 5 * GIB][random() as usize % 4];
        let Some(host) = host_with(bits) else {
            continue;
        };
        let windows = Firmware::windows_for_bars(&Firmware::address_map(&host, ram).unwrap());
        let len = |window: Option<AddressRange>| window.unwrap().len().next_power_of_two();
        let (low, high) = (len(windows.memory_32), len(windows.memory_64));
        let disk = BarId {
            slot: DISK.into(),
            bar: 0,
        };
        let disk = (
            disk,
            Bar {
                kind: HIGH,
                size: size_of_disk(),
            },
        );
        // In half of the cases. Some of them stay empty.
        let count = (random() % 8).saturating_sub(3);
        let hotplug_ports: Vec<_> = (20..20 + count as u8).collect();
        let fits = |devices: &[Device]| {
            let bars = devices.iter().flat_map(|(slot, bars)| {
                bars.iter().map(|&(bar, b)| (BarId { slot: *slot, bar }, b))
            });
            let needs = Requirements {
                hotplug_ports: hotplug_ports.clone(),
                ..only_bars(bars.chain([disk]))
            };
            bars::assign(&needs, &windows).is_ok()
        };
        // Adds functions until one does not fit any more, and then uses either all of them or all
        // but this one.
        let mut places: Vec<_> = on_bus_0()
            .take(6)
            .chain((12..16).flat_map(behind))
            .chain(hotplug_ports.iter().map(|&p| PciSlot::behind_port(p, 0)))
            .collect();
        let mut all = Vec::new();
        // More of a small kind changes little.
        let shift = random() % 4 + 1;
        while !places.is_empty() && fits(&all) {
            // The functions of a port have no gaps.
            let place = places.remove(match random() % 2 {
                0 => 0,
                _ => {
                    let ports: Vec<_> = (0..places.len())
                        .filter(|&i| {
                            i == 0
                                || places[i].function().is_none()
                                || places[i - 1].device() != places[i].device()
                        })
                        .collect();
                    ports[random() as usize % ports.len()]
                }
            });
            let mut bars = Vec::new();
            for index in [0, 2, 4] {
                let (kind, most) = match random() % 6 {
                    0 | 1 => (HIGH, high),
                    2 => (
                        HIGH_OR_LOW,
                        if place.function().is_some() {
                            low
                        } else {
                            high
                        },
                    ),
                    3 => (LOW, low),
                    _ => continue,
                };
                let size = (most >> (shift + random() % 6)).max(16);
                bars.push((index, Bar { kind, size }));
            }
            if random().is_multiple_of(4) {
                let size = 16 << (random() % 20);
                bars.push((5, Bar { kind: LOW, size }));
                bars.retain(|&(i, bar)| i != 4 || bar.kind == LOW);
            }
            all.push((place, bars));
        }
        if random().is_multiple_of(2) && !fits(&all) {
            all.pop();
        }
        let host = || host_with(bits).unwrap();
        let found = compare_with_ports(host, ram, &all, &hotplug_ports);
        println!("{case}: {bits} bits, {ram:#x}, {all:x?}, {hotplug_ports:?}: {found:x?}");
        results[match found {
            Found::Fits => 0,
            Found::DoesNotFit(_) => 1,
            Found::WouldFit(_) => 2,
        }] += 1;
    }
    println!("fits, does not fit, would fit: {results:?}");
}
