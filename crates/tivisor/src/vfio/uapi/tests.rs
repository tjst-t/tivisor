//! Compares the definitions with fixed values, and these with the headers.

use std::fs;
use std::mem::offset_of;
use std::process::Command;

use super::*;
use crate::directory::Directory;

/// An expression of C, its value here, and the value that both must have.
struct Row {
    c: &'static str,
    rust: u64,
    fixed: u64,
}

/// The sizes and the fields of a structure, each with its offset and its size. This does not compile
/// if a field is missing, because the pattern has to name them all.
macro_rules! layout {
    ($rows:ident, $c:literal, $rust:ident, $size:literal,
        $($field:ident as $c_field:literal at $offset:literal of $bytes:literal),+) => {
        let $rust { $($field),+ } = $rust::default();
        $rows.push(Row {
            c: concat!("sizeof(", $c, ")"),
            rust: size_of::<$rust>() as u64,
            fixed: $size,
        });
        $(
            $rows.push(Row {
                c: concat!("offsetof(", $c, ", ", $c_field, ")"),
                rust: offset_of!($rust, $field) as u64,
                fixed: $offset,
            });
            $rows.push(Row {
                c: concat!("sizeof(((", $c, " *)0)->", $c_field, ")"),
                rust: size_of_val(&$field) as u64,
                fixed: $bytes,
            });
        )+
    };
}

macro_rules! values {
    ($rows:ident, $($c:literal, $rust:expr, $fixed:literal;)+) => {
        $($rows.push(Row { c: $c, rust: u64::from($rust), fixed: $fixed });)+
    };
}

fn rows() -> Vec<Row> {
    let mut rows = Vec::new();
    values! { rows,
        "VFIO_DEVICE_GET_INFO", DEVICE_GET_INFO, 0x3b6b;
        "VFIO_DEVICE_GET_REGION_INFO", DEVICE_GET_REGION_INFO, 0x3b6c;
        "VFIO_DEVICE_GET_IRQ_INFO", DEVICE_GET_IRQ_INFO, 0x3b6d;
        "VFIO_DEVICE_SET_IRQS", DEVICE_SET_IRQS, 0x3b6e;
        "VFIO_DEVICE_RESET", DEVICE_RESET, 0x3b6f;
        "VFIO_DEVICE_GET_PCI_HOT_RESET_INFO", DEVICE_GET_PCI_HOT_RESET_INFO, 0x3b70;
        "VFIO_DEVICE_PCI_HOT_RESET", DEVICE_PCI_HOT_RESET, 0x3b71;
        "VFIO_DEVICE_BIND_IOMMUFD", DEVICE_BIND_IOMMUFD, 0x3b76;
        "VFIO_DEVICE_ATTACH_IOMMUFD_PT", DEVICE_ATTACH_IOMMUFD_PT, 0x3b77;
        "VFIO_DEVICE_DETACH_IOMMUFD_PT", DEVICE_DETACH_IOMMUFD_PT, 0x3b78;
        "IOMMU_IOAS_ALLOC", IOAS_ALLOC, 0x3b81;
        "IOMMU_IOAS_ALLOW_IOVAS", IOAS_ALLOW_IOVAS, 0x3b82;
        "IOMMU_IOAS_MAP", IOAS_MAP, 0x3b85;
        "IOMMU_IOAS_UNMAP", IOAS_UNMAP, 0x3b86;
        "VFIO_DEVICE_FLAGS_RESET", DEVICE_FLAGS_RESET, 1;
        "VFIO_DEVICE_FLAGS_PCI", DEVICE_FLAGS_PCI, 2;
        "VFIO_REGION_INFO_FLAG_READ", REGION_INFO_FLAG_READ, 1;
        "VFIO_REGION_INFO_FLAG_WRITE", REGION_INFO_FLAG_WRITE, 2;
        "VFIO_REGION_INFO_FLAG_MMAP", REGION_INFO_FLAG_MMAP, 4;
        "VFIO_REGION_INFO_FLAG_CAPS", REGION_INFO_FLAG_CAPS, 8;
        "VFIO_REGION_INFO_CAP_SPARSE_MMAP", REGION_INFO_CAP_SPARSE_MMAP, 1;
        "VFIO_IRQ_INFO_EVENTFD", IRQ_INFO_EVENTFD, 1;
        "VFIO_IRQ_INFO_NORESIZE", IRQ_INFO_NORESIZE, 8;
        "VFIO_IRQ_SET_DATA_NONE", IRQ_SET_DATA_NONE, 1;
        "VFIO_IRQ_SET_DATA_EVENTFD", IRQ_SET_DATA_EVENTFD, 4;
        "VFIO_IRQ_SET_ACTION_TRIGGER", IRQ_SET_ACTION_TRIGGER, 0x20;
        "VFIO_PCI_BAR0_REGION_INDEX", PCI_BAR0_REGION_INDEX, 0;
        "VFIO_PCI_BAR5_REGION_INDEX", PCI_BAR0_REGION_INDEX + 5, 5;
        "VFIO_PCI_ROM_REGION_INDEX", PCI_ROM_REGION_INDEX, 6;
        "VFIO_PCI_CONFIG_REGION_INDEX", PCI_CONFIG_REGION_INDEX, 7;
        "VFIO_PCI_INTX_IRQ_INDEX", PCI_INTX_IRQ_INDEX, 0;
        "VFIO_PCI_MSI_IRQ_INDEX", PCI_MSI_IRQ_INDEX, 1;
        "VFIO_PCI_MSIX_IRQ_INDEX", PCI_MSIX_IRQ_INDEX, 2;
        "VFIO_PCI_ERR_IRQ_INDEX", PCI_ERR_IRQ_INDEX, 3;
        "VFIO_PCI_REQ_IRQ_INDEX", PCI_REQ_IRQ_INDEX, 4;
        "VFIO_PCI_HOT_RESET_FLAG_DEV_ID", PCI_HOT_RESET_FLAG_DEV_ID, 1;
        "VFIO_PCI_HOT_RESET_FLAG_DEV_ID_OWNED", PCI_HOT_RESET_FLAG_DEV_ID_OWNED, 2;
        "VFIO_PCI_DEVID_OWNED", PCI_DEVID_OWNED, 0;
        "(__u32)VFIO_PCI_DEVID_NOT_OWNED", PCI_DEVID_NOT_OWNED, 0xffff_ffff;
        "IOMMU_IOAS_MAP_FIXED_IOVA", IOAS_MAP_FIXED_IOVA, 1;
        "IOMMU_IOAS_MAP_WRITEABLE", IOAS_MAP_WRITEABLE, 2;
        "IOMMU_IOAS_MAP_READABLE", IOAS_MAP_READABLE, 4;
    }
    layout!(rows, "struct vfio_device_info", DeviceInfo, 24,
        argsz as "argsz" at 0 of 4, flags as "flags" at 4 of 4,
        num_regions as "num_regions" at 8 of 4, num_irqs as "num_irqs" at 12 of 4,
        cap_offset as "cap_offset" at 16 of 4, pad as "pad" at 20 of 4);
    layout!(rows, "struct vfio_region_info", RegionInfo, 32,
        argsz as "argsz" at 0 of 4, flags as "flags" at 4 of 4, index as "index" at 8 of 4,
        cap_offset as "cap_offset" at 12 of 4, size as "size" at 16 of 8,
        offset as "offset" at 24 of 8);
    layout!(rows, "struct vfio_info_cap_header", InfoCapHeader, 8,
        id as "id" at 0 of 2, version as "version" at 2 of 2, next as "next" at 4 of 4);
    layout!(rows, "struct vfio_region_info_cap_sparse_mmap", RegionInfoCapSparseMmap, 16,
        header as "header" at 0 of 8, nr_areas as "nr_areas" at 8 of 4,
        reserved as "reserved" at 12 of 4);
    layout!(rows, "struct vfio_region_sparse_mmap_area", RegionSparseMmapArea, 16,
        offset as "offset" at 0 of 8, size as "size" at 8 of 8);
    layout!(rows, "struct vfio_irq_info", IrqInfo, 16,
        argsz as "argsz" at 0 of 4, flags as "flags" at 4 of 4, index as "index" at 8 of 4,
        count as "count" at 12 of 4);
    layout!(rows, "struct vfio_irq_set", IrqSet, 20,
        argsz as "argsz" at 0 of 4, flags as "flags" at 4 of 4, index as "index" at 8 of 4,
        start as "start" at 12 of 4, count as "count" at 16 of 4);
    layout!(rows, "struct vfio_pci_hot_reset_info", PciHotResetInfo, 12,
        argsz as "argsz" at 0 of 4, flags as "flags" at 4 of 4, count as "count" at 8 of 4);
    layout!(rows, "struct vfio_pci_dependent_device", PciDependentDevice, 8,
        devid as "devid" at 0 of 4, segment as "segment" at 4 of 2, bus as "bus" at 6 of 1,
        devfn as "devfn" at 7 of 1);
    layout!(rows, "struct vfio_pci_hot_reset", PciHotReset, 12,
        argsz as "argsz" at 0 of 4, flags as "flags" at 4 of 4, count as "count" at 8 of 4);
    layout!(rows, "struct vfio_device_bind_iommufd", DeviceBindIommufd, 16,
        argsz as "argsz" at 0 of 4, flags as "flags" at 4 of 4, iommufd as "iommufd" at 8 of 4,
        out_devid as "out_devid" at 12 of 4);
    layout!(rows, "struct vfio_device_attach_iommufd_pt", DeviceAttachIommufdPt, 12,
        argsz as "argsz" at 0 of 4, flags as "flags" at 4 of 4, pt_id as "pt_id" at 8 of 4);
    layout!(rows, "struct vfio_device_detach_iommufd_pt", DeviceDetachIommufdPt, 8,
        argsz as "argsz" at 0 of 4, flags as "flags" at 4 of 4);
    layout!(rows, "struct iommu_ioas_alloc", IoasAlloc, 12,
        size as "size" at 0 of 4, flags as "flags" at 4 of 4,
        out_ioas_id as "out_ioas_id" at 8 of 4);
    layout!(rows, "struct iommu_ioas_allow_iovas", IoasAllowIovas, 24,
        size as "size" at 0 of 4, ioas_id as "ioas_id" at 4 of 4,
        num_iovas as "num_iovas" at 8 of 4, reserved as "__reserved" at 12 of 4,
        allowed_iovas as "allowed_iovas" at 16 of 8);
    layout!(rows, "struct iommu_iova_range", IovaRange, 16,
        start as "start" at 0 of 8, last as "last" at 8 of 8);
    layout!(rows, "struct iommu_ioas_map", IoasMap, 40,
        size as "size" at 0 of 4, flags as "flags" at 4 of 4, ioas_id as "ioas_id" at 8 of 4,
        reserved as "__reserved" at 12 of 4, user_va as "user_va" at 16 of 8,
        length as "length" at 24 of 8, iova as "iova" at 32 of 8);
    layout!(rows, "struct iommu_ioas_unmap", IoasUnmap, 24,
        size as "size" at 0 of 4, ioas_id as "ioas_id" at 4 of 4, iova as "iova" at 8 of 8,
        length as "length" at 16 of 8);
    // What follows some of the structures begins right after them.
    values! { rows,
        "offsetof(struct vfio_region_info_cap_sparse_mmap, areas)",
            size_of::<RegionInfoCapSparseMmap>() as u32, 16;
        "offsetof(struct vfio_irq_set, data)", size_of::<IrqSet>() as u32, 20;
        "offsetof(struct vfio_pci_hot_reset_info, devices)",
            size_of::<PciHotResetInfo>() as u32, 12;
    }
    rows
}

#[test]
fn every_definition_has_its_fixed_value() {
    for Row { c, rust, fixed } in rows() {
        assert_eq!(rust, fixed, "{c}");
    }
}

/// The list of allowed system calls compares only the numbers, not the descriptors (D-57).
#[test]
fn every_operation_has_its_own_number() {
    let mut numbers: Vec<_> = rows()
        .iter()
        .take_while(|r| r.fixed >= 0x3b00)
        .map(|r| r.fixed)
        .collect();
    assert_eq!(numbers.len(), 14);
    numbers.sort_unstable();
    assert!(numbers.windows(2).all(|pair| pair[0] < pair[1]));
}

/// `scripts/uapi-tests.sh` runs this, because not every host has a C compiler and the headers.
#[test]
#[ignore = "scripts/uapi-tests.sh runs it"]
fn the_fixed_values_are_those_of_the_uapi_headers() {
    let rows = rows();
    let mut source = String::from(
        "#include <stddef.h>\n#include <stdio.h>\n#include <linux/vfio.h>\n\
         #include <linux/iommufd.h>\nint main(void) {\n",
    );
    for Row { c, .. } in &rows {
        source += &format!("printf(\"%llu\\n\", (unsigned long long)({c}));\n");
    }
    source += "return 0;\n}\n";
    let directory = Directory::new_in(&std::env::temp_dir());
    let (file, program) = (directory.0.join("uapi.c"), directory.0.join("uapi"));
    fs::write(&file, source).unwrap();
    let mut compiler = Command::new("cc");
    // Before the directories of the system, for the headers of another version.
    if let Some(headers) = std::env::var_os("UAPI_HEADERS") {
        compiler.arg("-I").arg(headers);
    }
    let output = compiler.arg("-o").arg(&program).arg(&file).output();
    let output = output.expect("this needs the C compiler cc");
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{errors}");

    let output = Command::new(&program).output().unwrap();
    assert!(output.status.success());
    let output = String::from_utf8(output.stdout).unwrap();
    let values: Vec<u64> = output.lines().map(|l| l.parse().unwrap()).collect();
    assert_eq!(values.len(), rows.len());
    for (Row { c, fixed, .. }, value) in rows.iter().zip(values) {
        assert_eq!(value, *fixed, "{c}");
    }
    println!("compared {} values with the headers", rows.len());
}
