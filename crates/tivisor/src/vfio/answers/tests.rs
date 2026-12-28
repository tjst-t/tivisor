#![expect(clippy::single_range_in_vec_init, reason = "these are lists of ranges")]

use super::*;
use crate::mock_vfio::{hot_reset_answer, region_answer};

const MAP: u32 = uapi::REGION_INFO_FLAG_MMAP;
const HEADER: usize = size_of::<RegionInfo>();

fn info(flags: u32, size: u64) -> RegionInfo {
    RegionInfo {
        flags,
        index: 2,
        size,
        offset: 0x1000,
        ..RegionInfo::default()
    }
}

/// The mappable parts, or the problem.
fn mappable(bytes: &[u8]) -> Result<Vec<Range<u64>>, Problem> {
    match region(bytes, 2)? {
        RegionAnswer::Complete(region) => Ok(region.mappable),
        RegionAnswer::NeedsMore(_) => panic!("the answer is complete"),
    }
}

fn set<const N: usize>(bytes: &mut [u8], offset: usize, value: [u8; N]) {
    bytes[offset..offset + N].copy_from_slice(&value);
}

#[test]
fn a_region_without_capabilities_is_read() {
    let read = |flags, size| region(&region_answer(info(flags, size), None), 2).unwrap();
    let expected = |size, mappable| {
        RegionAnswer::Complete(Region {
            size,
            offset: 0x1000,
            mappable,
        })
    };
    let missing = RegionAnswer::Complete(Region::default());
    assert_eq!(read(MAP, 0x2000), expected(0x2000, vec![0..0x2000]));
    assert_eq!(read(0, 0x2000), expected(0x2000, vec![]));
    assert_eq!(read(MAP, 0), missing);
    let nowhere = RegionInfo {
        offset: u64::MAX,
        ..info(MAP, 0)
    };
    assert_eq!(region(&region_answer(nowhere, None), 2), Ok(missing));
    // Mapping the last page would show what follows the region.
    assert_eq!(read(MAP, 0x2010), expected(0x2010, vec![0..0x2000]));
    assert_eq!(read(MAP, 0x100), expected(0x100, vec![]));
}

#[test]
fn wrong_regions_are_refused() {
    let right = region_answer(info(MAP, 0x2000), None);
    let refuse = |change: &dyn Fn(&mut Vec<u8>)| {
        let mut bytes = right.clone();
        change(&mut bytes);
        region(&bytes, 2).unwrap_err()
    };
    assert_eq!(refuse(&|b| b.truncate(31)), "it is too short");
    assert_eq!(refuse(&|b| b.clear()), "it is too short");
    let index = offset_of!(RegionInfo, index);
    let other = refuse(&|b| set(b, index, 3_u32.to_ne_bytes()));
    assert_eq!(other, "it is about another region");
    let len = |len: u32| refuse(&|b| set(b, 0, len.to_ne_bytes()));
    assert_eq!(len(31), "its length is too small");
    assert_eq!(len(0x1_0001), "its length is too large");
    assert_eq!(len(u32::MAX), "its length is too large");
    let place = |size: u64, offset: u64| {
        refuse(&|b| {
            set(b, offset_of!(RegionInfo, size), size.to_ne_bytes());
            set(b, offset_of!(RegionInfo, offset), offset.to_ne_bytes());
        })
    };
    let outside = "the region is outside of the file";
    assert_eq!(place(1, i64::MAX as u64), outside);
    assert_eq!(place(u64::MAX, 1), outside);
    assert_eq!(place(1, u64::MAX), outside);

    // The largest values that are right.
    let last = RegionInfo {
        size: 1,
        offset: i64::MAX as u64 - 1,
        ..info(0, 0)
    };
    assert!(region(&region_answer(last, None), 2).is_ok());
    let mut bytes = right.clone();
    set(&mut bytes, 0, 0x1_0000_u32.to_ne_bytes());
    assert_eq!(region(&bytes, 2), Ok(RegionAnswer::NeedsMore(0x1_0000)));
}

#[test]
fn only_the_areas_of_the_capability_can_be_mapped() {
    let read = |areas: &[_]| mappable(&region_answer(info(MAP, 0x8000), Some(areas)));
    let areas = [(0x4000, 0x4000), (0x2000, 0), (0, 0x1000)];
    assert_eq!(read(&areas), Ok(vec![0..0x1000, 0x4000..0x8000]));
    assert_eq!(read(&[]), Ok(vec![]));
    let neighbors = [(0, 0x1000), (0x1000, 0x1010), (0x3000, 0x10)];
    assert_eq!(read(&neighbors), Ok(vec![0..0x1000, 0x1000..0x2000]));

    let outside = Err("an area is outside of the region");
    assert_eq!(read(&[(0x4000, 0x4001)]), outside);
    assert_eq!(read(&[(u64::MAX - 0xfff, 0x1000)]), outside);
    assert_eq!(read(&[(0x1000, u64::MAX)]), outside);
    let aligned = Err("an area does not begin at a page");
    assert_eq!(read(&[(0x800, 0x1000)]), aligned);
    let overlap = Err("two areas overlap");
    assert_eq!(read(&[(0x1000, 0x1000), (0, 0x1001)]), overlap);

    // Without the flag for it, nothing can be mapped, whatever the capability says.
    let bytes = region_answer(info(0, 0x8000), Some(&[(0, 0x1000)]));
    assert_eq!(mappable(&bytes), Ok(vec![]));
}

#[test]
fn wrong_capabilities_are_refused() {
    let right = region_answer(info(MAP, 0x8000), Some(&[(0, 0x1000)]));
    let change = |changes: &[(usize, &[u8])]| {
        let mut bytes = right.clone();
        for (offset, value) in changes {
            bytes[*offset..][..value.len()].copy_from_slice(value);
        }
        mappable(&bytes)
    };
    let number = u32::to_ne_bytes;
    let first = offset_of!(RegionInfo, cap_offset);
    let next = HEADER + offset_of!(InfoCapHeader, next);
    let count = HEADER + offset_of!(RegionInfoCapSparseMmap, nr_areas);

    let inside = Err("a capability is inside of the fixed part");
    assert_eq!(change(&[(first, &number(31))]), inside);
    let end = right.len() as u32;
    let outside = Err("a capability is outside of the answer");
    for offset in [end - 7, end, u32::MAX] {
        assert_eq!(change(&[(first, &number(offset))]), outside);
        assert_eq!(change(&[(next, &number(offset))]), outside);
    }
    let long = Err("the list of areas is longer than the answer");
    for areas in [2, u32::MAX] {
        assert_eq!(change(&[(count, &number(areas))]), long);
    }
    let version = HEADER + offset_of!(InfoCapHeader, version);
    let new = Err("the list of areas has a new version");
    assert_eq!(change(&[(version, &2_u16.to_ne_bytes())]), new);
    let twice = Err("there are two lists of areas");
    assert_eq!(change(&[(next, &number(HEADER as u32))]), twice);
    // An unknown capability that points to itself.
    let unknown: (_, &[u8]) = (HEADER, &9_u16.to_ne_bytes());
    let endless = Err("the list of capabilities has a loop");
    assert_eq!(change(&[unknown, (next, &number(HEADER as u32))]), endless);
    // An unknown one alone changes nothing.
    assert_eq!(change(&[unknown]), Ok(vec![0..0x8000]));
    // The kernel had no room for them. That only matters if there is something to map.
    let missing = Err("the capabilities are missing");
    assert_eq!(change(&[(first, &number(0))]), missing);
    let flags = uapi::REGION_INFO_FLAG_CAPS.to_ne_bytes();
    let changes: [(_, &[u8]); 2] = [(first, &[0; 4]), (offset_of!(RegionInfo, flags), &flags)];
    assert_eq!(change(&changes), Ok(vec![]));
}

/// No answer may end the VMM. This tries many with one or two wrong fields.
#[test]
fn no_answer_causes_a_panic() {
    let region_bytes = region_answer(info(MAP, 0x8000), Some(&[(0, 0x1000), (0x2000, 0x1000)]));
    let device = PciDependentDevice {
        devid: 1,
        ..PciDependentDevice::default()
    };
    let reset_bytes = hot_reset_answer(3, &[device; 3]);
    let values = [0, 1, 7, 8, 31, 32, 33, 40, 48, 64, 0x7fff_ffff, u32::MAX];
    let try_all = |bytes: &[u8], read: &dyn Fn(&[u8])| {
        let places = || (0..bytes.len() / 4).map(|n| n * 4);
        for (one, other) in places().flat_map(|one| places().map(move |other| (one, other))) {
            for (a, b) in values
                .iter()
                .flat_map(|a| values.iter().map(move |b| (a, b)))
            {
                let mut bytes = bytes.to_vec();
                set(&mut bytes, one, a.to_ne_bytes());
                set(&mut bytes, other, b.to_ne_bytes());
                read(&bytes);
            }
        }
        for len in 0..bytes.len() {
            read(&bytes[..len]);
        }
    };
    try_all(&region_bytes, &|bytes| {
        if let Ok(RegionAnswer::Complete(region)) = region(bytes, 2) {
            assert!(region.mappable.iter().all(|a| a.end <= region.size));
            assert!(region.mappable.iter().all(|a| a.end % PAGE == 0));
        }
    });
    try_all(&reset_bytes, &|bytes| {
        let _ = others_in_hot_reset(bytes, 1);
    });
}

#[test]
fn interrupts_are_checked() {
    let info = |flags, count| IrqInfo {
        flags,
        count,
        index: 1,
        ..IrqInfo::default()
    };
    let eventfd = uapi::IRQ_INFO_EVENTFD;
    let read = |flags, count| interrupts(&info(flags, count), 1, 32);
    let found = |count, is_fixed| Ok(Interrupts { count, is_fixed });
    assert_eq!(read(eventfd, 32), found(32, false));
    assert_eq!(read(eventfd | uapi::IRQ_INFO_NORESIZE, 1), found(1, true));
    assert_eq!(read(0, 0), found(0, false));
    assert_eq!(read(eventfd, 33), Err("there are too many vectors"));
    assert_eq!(read(eventfd, u32::MAX), Err("there are too many vectors"));
    assert_eq!(read(0, 1), Err("the interrupts cannot use an eventfd"));
    let intx = IrqInfo {
        index: uapi::PCI_INTX_IRQ_INDEX,
        ..info(0, 1)
    };
    assert_eq!(interrupts(&intx, intx.index, 1), found(1, false));
    let other = interrupts(&info(eventfd, 1), 2, 32);
    assert_eq!(other, Err("it is about another kind of interrupt"));
}

#[test]
fn only_pci_devices_are_accepted() {
    let mut info = DeviceInfo {
        flags: uapi::DEVICE_FLAGS_PCI,
        num_regions: 9,
        num_irqs: 5,
        ..DeviceInfo::default()
    };
    assert_eq!(device(&info), Ok((9, 5, false)));
    info.flags |= uapi::DEVICE_FLAGS_RESET;
    assert_eq!(device(&info), Ok((9, 5, true)));
    info.flags = uapi::DEVICE_FLAGS_RESET;
    assert_eq!(device(&info), Err("this is not a PCI device"));
}

#[test]
fn a_hot_reset_must_only_affect_devices_of_this_vm() {
    const BOTH: u32 = uapi::PCI_HOT_RESET_FLAG_DEV_ID | uapi::PCI_HOT_RESET_FLAG_DEV_ID_OWNED;
    let device = |devid, devfn| PciDependentDevice {
        devid,
        segment: 1,
        bus: 0x41,
        devfn,
    };
    let own = device(5, 0);
    let read = |flags, devices: &[_]| {
        let bytes = hot_reset_answer(flags, devices);
        let others = others_in_hot_reset(&bytes, 5)?;
        Ok(others.iter().map(ToString::to_string).collect::<Vec<_>>())
    };
    assert_eq!(read(BOTH, &[own, device(6, 1)]), Ok(vec![]));
    // The kernel would allow the second one, but nobody has given it to this VM.
    let free = device(uapi::PCI_DEVID_OWNED, 0x0a);
    assert_eq!(read(BOTH, &[own, free]), Ok(vec!["0001:41:01.2".into()]));
    let foreign = device(uapi::PCI_DEVID_NOT_OWNED, 0xff);
    let expected = Ok(vec!["0001:41:1f.7".into()]);
    assert_eq!(read(BOTH, &[own, foreign]), expected);
    let without = uapi::PCI_HOT_RESET_FLAG_DEV_ID;
    assert_eq!(read(without, &[foreign, own]), expected);

    assert_eq!(
        read(without, &[own]),
        Err("the kernel does not allow the reset")
    );
    let groups = "it does not have the numbers of the devices";
    assert_eq!(read(0, &[own]), Err(groups));
    assert_eq!(read(BOTH, &[]), Err("the device itself is missing"));
    let missing = read(BOTH, &[device(6, 0)]);
    assert_eq!(missing, Err("the device itself is missing"));
    let mut bytes = hot_reset_answer(BOTH, &[own]);
    for count in [2, u32::MAX] {
        set(&mut bytes, 8, u32::to_ne_bytes(count));
        let long = others_in_hot_reset(&bytes, 5);
        assert_eq!(long, Err("the list of devices is longer than the answer"));
    }
    assert_eq!(others_in_hot_reset(&bytes[..11], 5), Err("it is too short"));
}
