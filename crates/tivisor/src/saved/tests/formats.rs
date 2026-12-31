//! Finds a change of what is in a saved VM whose version has stayed the same.
//!
//! `tests/saved_formats/` has a directory for each release that has to be readable, and `current`
//! for the source as it is. Each has the same files, which say how the data are made:
//!
//! - `layout.txt`: every section, type of machine and device in words, and all their versions
//! - `ownership.record`: an ownership record, because a VM that uses one cannot continue without it
//! - `direct.state`, `uefi.state`, `direct.ram`: the state of a VM that only exists here, for each type
//!   of machine, and the start of a file with RAM. The second one does not contain its image of the
//!   firmware
//!
//! `docs/spec/01-vm-execution/04-saved-state.md` says when a version changes, and what these tests
//! cannot find.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::{env, fs};

use kvm_bindings::{CpuId, kvm_cpuid_entry2};

use super::*;
use crate::address_map::AddressMap;
use crate::cpuid::check_saved;
use crate::firmware::{self, Firmware};
use crate::host::Host;
use crate::machine::{BootSource, Config, Machine, VmState};
use crate::ownership::Record;
use crate::pci::{DeviceState, PciRoot};
use crate::save::SaveFiles;
use crate::smbios::{Hardware, SerialNumber, Uuid};
use crate::uefi::{Running, disk_file, empty_disk};
use crate::virtio::tests::net::unused_nic;
use crate::virtio::{Disk, DiskOptions, VirtioPci};
use crate::{acpi, linux, ownership, smbios};

/// Setting this replaces the files in `current`.
const STORE: &str = "TIVISOR_STORE_SAVED_FORMATS";
const LAYOUT: &str = "layout.txt";
const FORMAT: &str = "format";
const RECORD: &str = "ownership.record";
const RECORD_TITLE: &str = "ownership record";
const CPUID: &str = "CPUID";
const DEVICES: &str = "devices";
const LONGEST: &str = "longest data";
/// `tests/release_compat.rs` also uses this example.
const HOTPLUG: &str = "direct_hotplug.state";

const CALCULATED: &str = "CPUID that is calculated";

/// Names that are other ones now, as (old, new). What they mean has to be the same. The files of the
/// releases keep the old ones, because nobody changes these files. Both names of a field or a variant
/// have their type:
///
/// - `("SavedBy", "Program")` for a type
/// - `("SavedBy.text", "SavedBy.name")` for a field or a variant
/// - `("section 10.saved_by", "section 10.program")` for a section
const RENAMED: &[(&str, &str)] = &[];

/// A type of machine that was removed, whose VMs of the series before cannot be restored any more.
#[derive(Clone, Copy)]
struct RemovedMachine {
    /// Its title in the files of the releases, such as `machine 1 of version 3`.
    title: &'static str,
    /// The release whose changelog has announced this, with the same words as in `title`. It has to be
    /// of an earlier series than `removed`, so that users can start their VMs again before they update.
    announced: &'static str,
    /// The first version without it.
    removed: &'static str,
}

/// All of them, for as long as a release that knows one is in `tests/saved_formats/`.
const REMOVED_MACHINES: &[RemovedMachine] = &[];

/// The ID of the examples. All bytes are different, so that another order is noticed.
const ID: SavedId = SavedId([
    0xc1, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xcb, 0xcc, 0xcd, 0xce, 0xcf, 0xd0,
]);

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

fn directory() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/saved_formats")
}

/// What `layout.txt` says: a title such as `section 8` with its version, and the lines below it.
type Description = BTreeMap<String, (Option<u32>, Vec<String>)>;

fn to_text(description: &Description) -> String {
    let parts = description.iter().map(|(title, (version, lines))| {
        let version = version.map(|version| format!(", version {version}"));
        let lines: String = lines.iter().map(|line| format!("{line}\n")).collect();
        format!("[{title}{}]\n{lines}", version.unwrap_or_default())
    });
    parts.collect::<Vec<_>>().join("\n")
}

fn from_text(text: &str) -> Description {
    // The first store has no file to compare with.
    let parts = text.split("\n\n").filter(|part| !part.is_empty());
    let parts = parts.map(|part| {
        let mut lines = part.lines();
        let title = lines.next().unwrap();
        let title = title.strip_prefix('[').unwrap().strip_suffix(']').unwrap();
        let (title, version) = match title.split_once(", version ") {
            Some((title, version)) => (title, Some(version.parse().unwrap())),
            None => (title, None),
        };
        (title.into(), (version, lines.map(String::from).collect()))
    });
    parts.collect()
}

fn describe() -> Description {
    let mut all = Description::new();
    let sections = Contents::layouts();
    let names = sections.iter().map(|(section, ..)| {
        let SectionType { kind, name, .. } = section;
        let machines = if section.is_optional { ONLY_SOME } else { "" };
        format!("section {kind}: {name}{machines}")
    });
    let limits = [
        format!("{LONGEST}: {} bytes", format::MAX_LEN),
        // How it depends on the length.
        format!("memory: {} and {}", memory_for(0), memory_for(1 << 20)),
    ];
    let lines = names.chain(limits).collect();
    all.insert("format".into(), (Some(VERSION), lines));
    let (version, lines) = Record::describe();
    all.insert(RECORD_TITLE.into(), (Some(version), lines));
    for (section, content, layout) in &sections {
        let first = format!("content: {content}");
        let types = layout.lines().map(String::from);
        let lines = [first].into_iter().chain(types).collect();
        let title = format!("section {}", section.kind);
        all.insert(title, (Some(section.version.into()), lines));
    }
    for machine in MachineVersion::ALL {
        let (kind, version) = machine.numbers();
        // A machine keeps its version for ever, so this is not a version that replaces another.
        let title = format!("machine {kind} of version {version}");
        // Of its own, so that releases without these ports can be compared.
        let with_ports = format!("{title} with ports for hotplug");
        all.insert(title, (None, describe_machine(*machine, &[])));
        all.insert(with_ports, (None, describe_machine(*machine, &[3, 17, 30])));
    }
    all.insert(
        "file of the RAM".into(),
        (Some(ram::VERSION), describe_ram()),
    );
    all.insert(DEVICES.into(), (None, describe_devices()));
    all.insert(CPUID.into(), (None, describe_cpuid()));
    let calculated = crate::cpuid::tests::calculated();
    all.insert(CALCULATED.into(), (None, calculated));
    all
}

/// What the guest finds, for VMs with the same numbers on every host.
fn describe_machine(machine: MachineVersion, hotplug_ports: &[u8]) -> Vec<String> {
    let identity = SystemIdentity {
        uuid: Uuid::parse("d1d2d3d4-d5d6-d7d8-d9da-dbdcdddedfe0"),
        serial_number: SerialNumber::new("S/N 1"),
    };
    let nothing = SystemIdentity::default();
    let mut lines = Vec::new();
    for (name, topology, ram, bits, identity) in [
        ("small", Topology::one_package(1), 256 * MIB, 39, &nothing),
        ("medium", Topology::new(2, 3, 2), 5 * GIB, 46, &identity),
        (
            "large",
            Topology::one_package(255),
            1100 * GIB,
            46,
            &nothing,
        ),
    ] {
        let mut add = |what: &str, content: &[u8]| {
            lines.push(format!("{name}, {what}: {:#010x}", crc32(content)));
        };
        let map = match machine {
            MachineVersion::DirectBoot3 => AddressMap::direct_boot(ram, bits),
            MachineVersion::Uefi1 => AddressMap::uefi(ram, bits),
            MachineVersion::UefiVariables1 => AddressMap::uefi_with_variables(ram, bits),
        };
        let map = map.unwrap();
        let mut addresses = Vec::new();
        map.write(&mut addresses).unwrap();
        add("address ranges", &addresses);
        let ids: Vec<_> = (0..topology.vcpus()).map(|i| topology.apic_id(i)).collect();
        let hardware = Hardware {
            identity,
            topology: &topology,
            processor: [0x5_0657, 0xbfeb_fbff],
            map: &map,
        };
        match machine {
            MachineVersion::DirectBoot3 => {
                add("ACPI", &acpi::tables(&ids, &map, hotplug_ports));
                add("SMBIOS", &smbios::tables(&hardware));
                add("zero page", &linux::tests::zero_page(&map));
            }
            MachineVersion::Uefi1 | MachineVersion::UefiVariables1 => {
                let order = [2.into(), PciSlot::behind_port(5, 1)];
                let items = firmware::items(&ids, &hardware, &order, hotplug_ports);
                for (key, content) in items.finish() {
                    add(&format!("fw_cfg {key:#06x}"), &content);
                }
            }
        }
    }
    lines
}

/// Which bits of the CPUID a guest can see, whatever the CPU of the host is, and where a later version
/// may show more.
fn describe_cpuid() -> Vec<String> {
    let of_vendor = |(vendor, is_amd)| {
        let leaves = crate::cpuid::shown(is_amd).into_iter();
        leaves.flat_map(move |(leaf, subleaf, bits)| {
            let (more, is_optional) = crate::cpuid::may_grow(leaf, subleaf.unwrap_or(0));
            let subleaf = subleaf.map(|subleaf| format!(".{subleaf}"));
            let name = format!("{vendor} {leaf:#010x}{}", subleaf.unwrap_or_default());
            let registers = ["EAX", "EBX", "ECX", "EDX"].into_iter();
            let registers = registers.zip(bits.into_iter().zip(more));
            let is_new = if is_optional { ", or none" } else { "" };
            registers.map(move |(register, (bits, more))| {
                format!("{name} {register}: {bits:#010x}, more in {more:#010x}{is_new}")
            })
        })
    };
    [("Intel", false), ("AMD", true)]
        .into_iter()
        .flat_map(of_vendor)
        .collect()
}

/// A line of [`describe_cpuid`].
#[derive(Clone, Copy, Default)]
struct Shown {
    bits: u32,
    /// Where a VM may have had fewer.
    more: u32,
    /// A VM may have had nothing in the whole leaf.
    is_optional: bool,
}

fn parse_cpuid(lines: &[String]) -> BTreeMap<&str, Shown> {
    let number = |text: &str| u32::from_str_radix(text.strip_prefix("0x").unwrap(), 16).unwrap();
    let parse = |line: &'_ String| -> (usize, Shown) {
        let (register, values) = line.split_once(": ").unwrap();
        let (bits, more) = values.split_once(", more in ").unwrap();
        let optional = more.strip_suffix(", or none");
        let shown = Shown {
            bits: number(bits),
            more: number(optional.unwrap_or(more)),
            is_optional: optional.is_some(),
        };
        (register.len(), shown)
    };
    let lines = lines.iter().map(|line| {
        let (len, shown) = parse(line);
        (&line[..len], shown)
    });
    lines.collect()
}

/// Why a VM of the version `old` would be refused, although the CPU is the same.
fn cpuid_conflicts(old: &[String], new: &[String]) -> Vec<String> {
    let (old, new) = (parse_cpuid(old), parse_cpuid(new));
    let registers: BTreeSet<_> = old.keys().chain(new.keys()).copied().collect();
    let mut found = Vec::new();
    for register in registers {
        let before = old.get(register).copied();
        let now = new.get(register).copied().unwrap_or_default();
        let mut add = |bits: u32, what: &str| {
            if bits != 0 {
                found.push(format!("  - {register}: {bits:#010x} {what}"));
            }
        };
        let Some(before) = before else {
            if !now.is_optional {
                add(now.bits & !now.more, "is new, but has to be equal");
            }
            continue;
        };
        add(before.bits & !now.bits, "is hidden now");
        let added = now.bits & !before.bits;
        add(added & !now.more, "is new, but has to be equal");
        let stricter = before.more & now.bits & !now.more & !added;
        add(stricter, "has to be equal now");
        if before.is_optional && !now.is_optional {
            add(now.bits, "is not optional any more");
        }
    }
    found
}

fn describe_ram() -> Vec<String> {
    let maps = [
        ("direct, 2 MiB", AddressMap::direct_boot(2 * MIB, 46)),
        ("direct, 5 GiB", AddressMap::direct_boot(5 * GIB, 46)),
        ("UEFI, 1100 GiB", AddressMap::uefi(1100 * GIB, 46)),
    ];
    let lines = maps.into_iter().map(|(name, map)| {
        let (start, len) = ram::start_of_file(&map.unwrap(), HEADER.id);
        // With its own checksum at the end, the checksum of any data would be the same.
        let start = crc32(&start[..start.len() - 4]);
        format!("{name}: {len} bytes, start {start:#010x}")
    });
    lines.collect()
}

/// The devices of a new VM. A restore refuses a device with other registers than the saved one.
fn describe_devices() -> Vec<String> {
    let boot = BootSource::Firmware(Firmware::new(vec![0xf4; Firmware::IMAGE_SIZE as usize]));
    let mut config = Config::new(Topology::one_package(1), 256 * MIB, boot, Duration::ZERO);
    let masks = Arc::new(Mutex::new(Vec::new()));
    let found = Arc::clone(&masks);
    config.add_devices = Box::new(move |vm, root, _| {
        root.add(1, VirtioPci::rng(vm)?)?;
        root.add(2, VirtioPci::disk(vm, &empty_disk())?)?;
        root.add(3, VirtioPci::nic(vm, &unused_nic())?)?;
        root.add_behind_port(4, vec![VirtioPci::disk_behind_port(vm, &empty_disk())?])?;
        let discard = DiskOptions {
            discard: true,
            ..DiskOptions::default()
        };
        root.add(5, VirtioPci::disk(vm, &disk_with(discard))?)?;
        let read_only = DiskOptions {
            read_only: true,
            ..DiskOptions::default()
        };
        root.add(6, VirtioPci::disk(vm, &disk_with(read_only))?)?;
        root.add_hotplug_port(7, vec![])?;
        root.add_hotplug_port(8, vec![VirtioPci::disk_behind_port(vm, &empty_disk())?])?;
        *found.lock().unwrap() = masks_of(root);
        Ok(())
    });
    let guest = Running::new(config, |config| {
        Machine::new(Host::open().unwrap(), config).unwrap()
    });
    let start = std::time::Instant::now();
    while guest.handle.state() != VmState::Running {
        let result = guest.handle.result();
        assert!(result.is_none(), "{result:?}");
        assert!(start.elapsed() < LIMIT, "the VM does not run");
        std::thread::sleep(Duration::from_millis(1));
    }
    let files = [memory_file(), memory_file()];
    let [state, ram] = &files;
    let files = SaveFiles { state, ram };
    guest.handle.save(&files, LIMIT, &|| false).unwrap();
    guest.end();
    let contents = SavedState::read_from_file(state).unwrap().contents;

    let names = [
        "host bridge",
        "virtio-rng",
        "virtio-blk",
        "virtio-net",
        "root port",
        "virtio-blk behind a root port",
        "virtio-blk with discard",
        "virtio-blk for reading",
        "empty root port for hotplug",
        "root port for hotplug with a device",
        "virtio-blk behind a root port for hotplug",
        "LPC bridge",
    ];
    let functions = &contents.pci.functions;
    let masks = masks.lock().unwrap();
    assert_eq!((functions.len(), masks.len()), (names.len(), names.len()));
    let mut lines = Vec::new();
    for ((name, function), (slot, masks)) in names.iter().zip(functions).zip(&*masks) {
        assert_eq!(function.slot, *slot);
        let registers = crc32(&function.registers);
        let bars = function.bars.map(|bar| bar.map_or(0, |bar| bar.size));
        lines.push(format!(
            "{name}: registers {registers:#010x}, {masks}, BARs {bars:x?}"
        ));
        if let DeviceState::Virtio(state) = &function.device {
            let queues: Vec<_> = state.registers.queues.iter().map(|q| q.max_size).collect();
            let config = &state.registers.config;
            let vectors = state.vectors.len();
            lines.push(format!(
                "{name}: queues {queues:?}, {vectors} vectors, configuration {config:x?}"
            ));
            let features = state.registers.offered_features;
            lines.push(format!("{name}{FEATURES}{features:#018x}"));
        }
    }
    lines
}

const FEATURES: &str = ": features ";

/// What the guest can change in the registers of each function.
fn masks_of(root: &PciRoot) -> Vec<(PciSlot, String)> {
    let list = root.list();
    let functions = list.functions().map(|(slot, function)| {
        let space = function.saveable().unwrap().config_space().lock().unwrap();
        let (writable, cleared) = space.masks();
        let [writable, cleared] = [writable, cleared].map(crc32);
        (
            slot,
            format!("writable {writable:#010x}, cleared by ones {cleared:#010x}"),
        )
    });
    functions.collect()
}

/// An empty disk with these options.
fn disk_with(options: DiskOptions) -> Disk {
    let mut file = disk_file(|path| File::create_new(path).unwrap().set_len(MIB).unwrap());
    if options.read_only {
        // It also has to be open only for reading.
        let path = format!("/proc/self/fd/{}", file.as_raw_fd());
        let mut open = OpenOptions::new();
        file = open
            .read(true)
            .custom_flags(libc::O_DIRECT)
            .open(path)
            .unwrap();
    }
    Disk::new(file.into(), options).unwrap()
}

const LIMIT: Duration = Duration::from_secs(120);

fn memory_file() -> File {
    use std::os::fd::FromRawFd;
    // SAFETY: the name is a constant with a terminating zero.
    let file = unsafe { libc::memfd_create(c"formats".as_ptr(), libc::MFD_CLOEXEC) };
    assert!(file >= 0);
    // SAFETY: `file` was just created and has no other owner.
    unsafe { File::from_raw_fd(file) }
}

/// The states whose data are stored.
///
/// **After a release, nobody may change these.** The data of the release are compared with them, byte for
/// byte. For something new, add another example.
fn examples() -> [(&'static str, SavedState); 4] {
    let state = |machine, contents| SavedState {
        id: ID,
        machine,
        contents,
    };
    let direct = example::contents(3, 2, 8 * GIB);
    let mut uefi = example::uefi_contents(3, 2, 8 * GIB);
    example::add_root_port(&mut uefi);
    let variables = example::uefi_variables_contents(3, 2, 8 * GIB);
    let mut hotplug = example::contents(3, 2, 8 * GIB);
    example::add_hotplug_ports(&mut hotplug);
    [
        ("direct.state", state(MachineVersion::DirectBoot3, direct)),
        ("uefi.state", state(MachineVersion::Uefi1, uefi)),
        (
            "uefi_variables.state",
            state(MachineVersion::UefiVariables1, variables),
        ),
        (HOTPLUG, state(MachineVersion::DirectBoot3, hotplug)),
    ]
}

/// Where the image of the firmware is in the data of a VM that starts from it.
fn image_in(data: &[u8]) -> Option<std::ops::Range<usize>> {
    let number = |at: usize, len: usize| {
        let bytes = data[at..at + len].iter().rev();
        bytes.fold(0, |sum, &byte| sum << 8 | usize::from(byte))
    };
    // The type of the machine.
    if number(12, 2) == 1 {
        return None;
    }
    let mut at = HEADER_LEN;
    while number(at, 2) != 9 {
        at += 8 + number(at + 4, 4);
    }
    // After the header of the section and the flag that there is firmware.
    let start = at + 8 + 1;
    Some(start..start + Firmware::IMAGE_SIZE as usize)
}

/// The data without the image of the firmware, which is large and says nothing.
fn without_image(mut data: Vec<u8>) -> Vec<u8> {
    if let Some(image) = image_in(&data) {
        data.drain(image);
    }
    data
}

/// Reverts [`without_image`] for one of the examples.
fn with_image(mut data: Vec<u8>, example: &SavedState) -> Vec<u8> {
    if let Some(image) = image_in(&data) {
        let firmware = example.contents.firmware.as_ref().unwrap();
        data.splice(image.start..image.start, firmware.image.0.iter().copied());
    }
    data
}

/// All files as the source makes them now.
fn files_now(description: &Description) -> Vec<(&'static str, Vec<u8>)> {
    let mut files = vec![
        (LAYOUT, to_text(description).into_bytes()),
        (RECORD, ownership::tests::example_record()),
    ];
    for (name, state) in examples() {
        files.push((name, without_image(state.to_bytes().unwrap())));
        // The other examples would have the same file, or none.
        if name == "direct.state" {
            let map = &state.contents.configuration.addresses;
            files.push(("direct.ram", ram::start_of_file(map, state.id).0.into()));
        }
    }
    files
}

/// Replaces the names of types, fields, variants and sections in a line of a description.
fn rename(line: &str, names: &[(&str, &str)]) -> String {
    let find = |name: &str| names.iter().find(|(old, _)| *old == name);
    // Whole words.
    let types = |text: &str| {
        let is_end = |c: char| !c.is_alphanumeric() && c != '_';
        let parts = text.split_inclusive(is_end).map(|part| {
            let word = part.trim_end_matches(is_end);
            let new = find(word).map_or(word, |(_, new)| new);
            format!("{new}{}", &part[word.len()..])
        });
        parts.collect::<String>()
    };
    let member = |owner: &str, name: &str| {
        let new = find(&format!("{owner}.{name}")).map(|(_, new)| new.split_once('.').unwrap().1);
        String::from(new.unwrap_or(name))
    };
    if line.starts_with("section ") {
        let (number, name) = line.split_once(": ").unwrap();
        return format!("{number}: {}", member(number, name));
    }
    // `Type #1 field: type`
    if let Some((owner, rest)) = line.split_once(" #") {
        let (number, rest) = rest.split_once(' ').unwrap();
        let (field, kind) = rest.split_once(": ").unwrap();
        let field = member(owner, field);
        return format!("{} #{number} {field}: {}", types(owner), types(kind));
    }
    // `Type = 1: Variant, then type`
    if let Some((owner, rest)) = line.split_once(" = ") {
        let (number, rest) = rest.split_once(": ").unwrap();
        let (variant, data) = rest.split_at(rest.find(',').unwrap_or(rest.len()));
        let variant = member(owner, variant);
        return format!("{} = {number}: {variant}{}", types(owner), types(data));
    }
    types(line)
}

/// The directories of releases, with their descriptions.
fn releases() -> Vec<(PathBuf, Description)> {
    let entries = fs::read_dir(directory()).unwrap();
    let paths = entries.map(|entry| entry.unwrap().path());
    let mut paths: Vec<_> = paths.filter(|path| !path.ends_with("current")).collect();
    paths.sort();
    let read = |path: PathBuf| {
        let text = fs::read_to_string(path.join(LAYOUT)).unwrap();
        let mut description = from_text(&text);
        for (title, (_, lines)) in &mut description {
            if title.starts_with("section ") || [FORMAT, RECORD_TITLE].contains(&title.as_str()) {
                for line in lines {
                    *line = rename(line, RENAMED);
                }
            }
        }
        (path, description)
    };
    paths.into_iter().map(read).collect()
}

/// The parts of a file with their versions. A part whose version is the same must have the same bytes.
/// The first one is the file itself.
fn parts_of<'a>(name: &str, data: &'a [u8]) -> Vec<(String, u32, &'a [u8])> {
    let version = |at: usize| u32::from_le_bytes(data[at..at + 4].try_into().unwrap());
    // Each kind of file has its version after eight other bytes.
    if !name.ends_with(".state") {
        return vec![("[the file]".into(), version(8), data)];
    }
    // Without the length and what comes after it.
    let mut parts = vec![("[format]".into(), version(8), &data[..32])];
    let mut at = HEADER_LEN;
    while at + 4 < data.len() {
        let kind_and_version = version(at);
        let end = at + 8 + version(at + 4) as usize;
        let title = format!("[section {}]", kind_and_version & 0xffff);
        parts.push((title, kind_and_version >> 16, &data[at..end]));
        at = end;
    }
    parts
}

/// What `description` cannot show: other bytes for the same example.
fn conflicts_of_bytes(name: &str, old: &[u8], new: &[u8]) -> Vec<String> {
    let new = parts_of(name, new);
    let mut found = Vec::new();
    for (title, version, data) in parts_of(name, old) {
        let same = |(t, v, _): &&(String, u32, &[u8])| *t == title && *v == version;
        if let Some((_, _, other)) = new.iter().find(same).filter(|(_, _, other)| *other != data) {
            let same = data.iter().zip(*other).take_while(|(a, b)| a == b).count();
            found.push(format!(
                "{title} of {name} is still version {version}, but its byte {same} is another one"
            ));
        }
    }
    found
}

/// The CPUID of each case in the lines of [`calculated`](crate::cpuid::tests::calculated).
fn parse_calculated(lines: &[String]) -> BTreeMap<&str, CpuId> {
    let mut cases: BTreeMap<&str, Vec<kvm_cpuid_entry2>> = BTreeMap::new();
    for line in lines {
        let (case, leaf) = line.rsplit_once(", 0x").unwrap();
        let (number, values) = leaf.split_once(": ").unwrap();
        let (function, index) = number.split_once('.').unwrap();
        let (registers, flags) = values.split_once(" (flags ").unwrap();
        let hex = |text| u32::from_str_radix(text, 16).unwrap();
        let mut registers = registers.split(' ').map(hex);
        let [eax, ebx, ecx, edx] = [(); 4].map(|()| registers.next().unwrap());
        cases.entry(case).or_default().push(kvm_cpuid_entry2 {
            function: hex(function),
            index: index.parse().unwrap(),
            flags: flags.trim_end_matches(')').parse().unwrap(),
            eax,
            ebx,
            ecx,
            edx,
            ..Default::default()
        });
    }
    let cases = cases.into_iter();
    cases
        .map(|(case, leaves)| (case, CpuId::from_entries(&leaves).unwrap()))
        .collect()
}

/// Why the VMs of the version `old` would be refused, from the lines of
/// [`calculated`](crate::cpuid::tests::calculated). This is what a restore checks.
fn calculated_conflicts(old: &[String], new: &[String]) -> Vec<String> {
    let new = parse_calculated(new);
    let old = parse_calculated(old).into_iter();
    let conflict = |(case, saved): (&str, CpuId)| {
        let Some(host) = new.get(case) else {
            return Some(format!("  - {case}: this case is gone"));
        };
        let error = check_saved(&saved, host).err()?;
        Some(format!("  - {case}: {error}"))
    };
    old.filter_map(conflict).collect()
}

/// At the end of the line for a section that most machines do not have.
const ONLY_SOME: &str = ", only for some machines";

/// Before the name of a section in the list of all.
fn section_number(line: &str) -> Option<&str> {
    line.strip_prefix("section ")?.split(':').next()
}

/// What a line is about: a type or a device.
fn key<'a>(title: &str, line: &'a str) -> &'a str {
    let ends: &[char] = if title == DEVICES {
        &[':']
    } else {
        &[' ', ':']
    };
    line.split(ends).next().unwrap()
}

/// Whether both lines have the features of the same device, and `new` has all that `old` has.
fn has_more_features(old: &str, new: &str) -> bool {
    let parse = |line: &str| {
        let (device, features) = line.split_once(FEATURES)?;
        let features = features.strip_prefix("0x")?;
        Some((
            String::from(device),
            u64::from_str_radix(features, 16).ok()?,
        ))
    };
    let (Some((old_device, old)), Some((device, new))) = (parse(old), parse(new)) else {
        return false;
    };
    old_device == device && old & !new == 0
}

/// Why data with the description `old` could be misunderstood or refused by a version with the
/// description `new`, except for the machines that were removed on purpose.
fn conflicts(old: &Description, new: &Description, removed: &[RemovedMachine]) -> Vec<String> {
    let mut found = Vec::new();
    let lines_of = |d: &Description, title: &str| d.get(title).map(|(_, l)| l.clone());
    for (title, (version, lines)) in old {
        let is_section = title.starts_with("section ");
        let Some((new_version, new_lines)) = new.get(title) else {
            // The list in "format" has its own version.
            if !is_section && !removed.iter().any(|machine| machine.title == title) {
                found.push(format!("[{title}] is gone, but its VMs must be restorable"));
            }
            continue;
        };
        if new_version < version {
            found.push(format!("[{title}] has an older version"));
        }
        if new_version != version {
            continue;
        }
        if title == CPUID {
            let conflicts = cpuid_conflicts(lines, new_lines).join("\n");
            if !conflicts.is_empty() {
                found.push(format!("[{title}] has changed for guests:\n{conflicts}"));
            }
            continue;
        }
        if title == CALCULATED {
            let conflicts = calculated_conflicts(lines, new_lines).join("\n");
            if !conflicts.is_empty() {
                found.push(format!("[{title}] has changed:\n{conflicts}"));
            }
            continue;
        }
        // More numbers and more devices do no harm, because older versions refuse them. A restored
        // device only uses the features that it had, so there can be more.
        let known: BTreeSet<_> = lines.iter().map(|line| key(title, line)).collect();
        let has_codes = is_section || title == RECORD_TITLE;
        let is_harmless = |line: &str| {
            let is_new = !known.contains(key(title, line));
            // An older version refuses the machine that has it.
            if title == "format" {
                return line.ends_with(ONLY_SOME)
                    && !lines
                        .iter()
                        .any(|old| section_number(old) == section_number(line));
            }
            let has_more = || lines.iter().any(|old| has_more_features(old, line));
            (has_codes && (is_new || line.contains(" = ")))
                || (title == DEVICES && (is_new || has_more()))
        };
        let has_all = |old: &String| {
            let mut new = new_lines.iter();
            new.any(|new| new == old || (title == DEVICES && has_more_features(old, new)))
        };
        let missing = lines.iter().filter(|line| !has_all(line));
        let missing = missing.map(|line| format!("  - {line}"));
        let added = new_lines.iter().filter(|line| !lines.contains(line));
        let added = added.filter(|line| !is_harmless(line));
        let added = added.map(|line| format!("  + {line}"));
        let changes: Vec<_> = missing.chain(added).collect();
        if !changes.is_empty() {
            let name = version.map(|version| format!(" is still version {version}, but it"));
            let name = name.unwrap_or_default();
            found.push(format!(
                "[{title}]{name} has changed:\n{}",
                changes.join("\n")
            ));
        }
    }
    // Nor can a new version read data that are longer than its limit.
    let longest = |description: &Description, title: &str| {
        let lines = lines_of(description, title).unwrap_or_default();
        let mut limits = lines.iter().filter_map(|l| l.strip_prefix(LONGEST));
        let limit = limits.next().map(|limit| limit.trim_matches([':', ' ']));
        limit.map(|limit| limit.split(' ').next().unwrap().parse::<u64>().unwrap())
    };
    for title in ["format", RECORD_TITLE] {
        if longest(new, title) < longest(old, title) {
            found.push(format!("[{title}] has a lower limit for the length"));
        }
    }
    // A number must not get another meaning, whatever the versions are.
    let sections = lines_of(old, "format").into_iter().flatten();
    let sections = sections.filter(|line| line.starts_with("section "));
    let new_sections = lines_of(new, "format").unwrap_or_default();
    for section in sections {
        let (number, _) = section.split_once(": ").unwrap();
        let same = |line: &&String| line.split_once(": ").unwrap().0 == number;
        if let Some(other) = new_sections.iter().find(same).filter(|o| **o != section) {
            found.push(format!("{section:?} has become {other:?}"));
        }
    }
    found
}

const WHAT_TO_DO: &str = "\
Data of this release would be misunderstood or refused. Undo the change if it was not on purpose.
Otherwise raise the version, and keep the code that reads the old one:
- a section: its version in the list `sections!` in src/saved/mod.rs. A type can be in several sections
- [format]: VERSION in src/saved/format.rs
- [file of the RAM]: VERSION in src/saved/ram.rs
- a machine: add a new one to `MachineVersion`, and keep the old one for its VMs
- [ownership record]: VERSION in src/ownership/record.rs
- [devices]: there is no version. A device of an old VM has to stay as it was
- [CPUID] and [CPUID that is calculated]: there is no version. A restore refuses a VM that has a feature
  which is hidden now, and one that has another value where `rules` in src/cpuid/saved.rs wants the same
Never change the files of a release. If only the name of a field or type is another one, and its meaning is
the same, add both names to `RENAMED` in this file. If a type of machine was removed after an
announcement, add it to `REMOVED_MACHINES`. If you have changed an example, undo that, and add
another example.
See chapter 1.3 of docs/spec/01-vm-execution/04-saved-state.md";

/// Fails if a version has stayed the same although something else has not.
#[track_caller]
fn agrees_with_releases(description: &Description, files: &[(&'static str, Vec<u8>)]) {
    let examples = examples();
    let example = |name: &str| examples.iter().find(|(other, _)| *other == name);
    let complete = |name: &str, data: Vec<u8>| match example(name) {
        Some((_, state)) => with_image(data, state),
        None => data,
    };
    for (path, old) in releases() {
        let mut found = conflicts(&old, description, REMOVED_MACHINES);
        for (name, data) in files.iter().filter(|(name, _)| *name != LAYOUT) {
            // An older release does not have every example.
            if path.join(name).exists() {
                let old = complete(name, fs::read(path.join(name)).unwrap());
                let new = complete(name, data.clone());
                found.extend(conflicts_of_bytes(name, &old, &new));
            }
        }
        let found = found.join("\n");
        assert!(
            found.is_empty(),
            "{}:\n{found}\n\n{WHAT_TO_DO}",
            path.display()
        );
    }
}

/// The stored files are those that the source makes.
#[test]
fn a_change_of_the_format_is_noticed() {
    let description = describe();
    let files = files_now(&description);
    // First, so that nobody stores a wrong description.
    agrees_with_releases(&description, &files);
    let current = directory().join("current");
    if env::var_os(STORE).is_some() {
        fs::create_dir_all(&current).unwrap();
        for (name, content) in &files {
            fs::write(current.join(name), content).unwrap();
        }
        return;
    }
    let read = |name: &str| fs::read(current.join(name)).unwrap_or_default();
    let text = String::from_utf8(read(LAYOUT)).unwrap();
    let old: BTreeSet<_> = titled_lines(&from_text(&text)).collect();
    let new: BTreeSet<_> = titled_lines(&description).collect();
    let minus = old.difference(&new).map(|line| format!("- {line}"));
    let changes: Vec<_> = minus
        .chain(new.difference(&old).map(|line| format!("+ {line}")))
        .collect();
    let others = files
        .iter()
        .filter(|(name, content)| read(name) != *content);
    let others: Vec<_> = others.map(|(name, _)| *name).collect();
    assert!(
        others.is_empty(),
        "What is in a saved VM has changed. Other files in {}: {others:?}\n{}\n\n\
         1. Is this on purpose? If you did not want to change saved VMs, or what a VM finds, undo it.\n\
         2. Does a version have to change? Read chapter 1.3 of\n   \
         docs/spec/01-vm-execution/04-saved-state.md. Raise it if a release has the version that you \
         have\n   changed. This test found no such conflict with {} releases, but it cannot see that \
         only the\n   meaning of a value has changed, or that data are refused now that were accepted.\n\
         3. Is all of that done, also in the document? Then store the new files, and look at the \
         difference:\n   {STORE}=1 cargo test -p tivisor --lib a_change_of_the_format_is_noticed",
        current.display(),
        changes.join("\n"),
        releases().len(),
    );
}

/// The lines, each with the title of its part. The version of a part is a line of its own.
fn titled_lines(description: &Description) -> impl Iterator<Item = String> {
    description.iter().flat_map(|(title, (version, lines))| {
        let version = version.map(|version| format!("version {version}"));
        let lines = version.into_iter().chain(lines.iter().cloned());
        let lines = lines.map(move |line| format!("[{title}] {line}"));
        lines.collect::<Vec<_>>()
    })
}

/// If a version was raised, but nothing reads the old one, this fails.
#[test]
fn the_data_of_each_release_can_be_read() {
    let paths = releases().into_iter().map(|(path, _)| path);
    for path in paths.chain([directory().join("current")]) {
        let record = Record::from_bytes(&fs::read(path.join(RECORD)).unwrap());
        record.unwrap_or_else(|e| panic!("{}/{RECORD}: {e}", path.display()));
        for (name, state) in examples() {
            if !path.join(name).exists() {
                // The example is newer.
                continue;
            }
            let data = with_image(fs::read(path.join(name)).unwrap(), &state);
            let read = SavedState::from_bytes(&data).unwrap_or_else(|e| {
                panic!(
                    "{}/{name}: {e}.\nEach release has to restore the VMs of the one before. \
                     See chapter 1.3 of docs/spec/01-vm-execution/04-saved-state.md",
                    path.display()
                )
            });
            assert_eq!(read.machine, state.machine);
            // What was read can be saved again.
            assert_eq!(
                SavedState::from_bytes(&read.to_bytes().unwrap()),
                Ok(read.clone())
            );
            if state.machine == MachineVersion::DirectBoot3 {
                let start = fs::read(path.join("direct.ram")).unwrap();
                let ram = memory_file();
                ram.write_all_at(&start, 0).unwrap();
                let map = &read.contents.configuration.addresses;
                ram.set_len(ram::start_of_file(map, read.id).1).unwrap();
                read.check_ram(&ram).unwrap();
            }
        }
    }
}

/// Changes one thing after the other in the description, as an author could do it.
#[test]
fn conflicts_with_a_release_are_found() {
    let old = describe();
    let conflicts = |old: &Description, new: &Description| conflicts(old, new, &[]);
    assert_eq!(from_text(&to_text(&old)), old);
    assert_eq!(conflicts(&old, &old), [""; 0]);
    let with = |title: &str, change: &dyn Fn(&mut Option<u32>, &mut Vec<String>)| {
        let mut new = old.clone();
        let (version, lines) = new.get_mut(title).unwrap();
        change(version, lines);
        conflicts(&old, &new)
    };
    let raise = |version: &mut Option<u32>| *version = version.map(|v| v + 1);
    for title in old
        .keys()
        .filter(|title| ![CPUID, CALCULATED].contains(&title.as_str()))
    {
        let has_version = old[title].0.is_some();
        // A line that is gone, is another one, or is new at the end of a known type.
        for change in [
            (|l: &mut Vec<String>| drop(l.pop())) as fn(&mut Vec<String>),
            |l| l[0].push('1'),
            |l| {
                let line = l.last().unwrap();
                l.push(format!("{}: more", key(DEVICES, line)));
                let word = key("", l.last().unwrap()).to_string();
                l.push(format!("{word} #99 more: u8"));
            },
        ] {
            let found = with(title, &|_, lines| change(lines));
            let is_named = found
                .first()
                .is_some_and(|f| f.starts_with(&format!("[{title}]")));
            assert!(is_named, "{title}: {found:?}");
            if has_version && title != "format" {
                let raised = |version: &mut _, lines: &mut Vec<_>| {
                    raise(version);
                    change(lines);
                };
                assert_eq!(with(title, &raised), [""; 0]);
            }
        }
        if has_version {
            let found = with(title, &|version, _| *version = Some(0));
            assert_eq!(found.len(), 1, "{found:?}");
        }
        let mut new = old.clone();
        new.remove(title);
        let is_section = title.starts_with("section ");
        assert_eq!(conflicts(&old, &new).is_empty(), is_section, "{title}");
    }

    let set_bits = |register: &str, change: &dyn Fn(u32) -> u32| {
        with(CPUID, &|_, lines| {
            let mut lines = lines.iter_mut();
            let line = lines.find(|line| line.starts_with(register)).unwrap();
            let bits = parse_cpuid(std::slice::from_ref(line))[register].bits;
            let [old, new] = [bits, change(bits)].map(|bits| format!(": {bits:#010x},"));
            *line = line.replace(&old, &new);
        })
    };
    let conflict = |line: &str| [format!("[CPUID] has changed for guests:\n  - {line}")];
    let features = "Intel 0x00000001 ECX";
    assert_eq!(set_bits(features, &|bits| bits | 1 << 2), [""; 0]);
    assert_eq!(
        set_bits(features, &|bits| bits & !1),
        conflict("Intel 0x00000001 ECX: 0x00000001 is hidden now")
    );
    // The last two registers of this leaf have no rule.
    assert_eq!(
        set_bits("AMD 0x80000008 EDX", &|bits| bits | 1 << 8),
        conflict("AMD 0x80000008 EDX: 0x00000100 is new, but has to be equal")
    );
    let add_leaf = |line: &str| with(CPUID, &|_, lines| lines.push(line.into()));
    let leaf = "Intel 0x00000005 EAX: 0xffffffff, more in";
    assert_eq!(add_leaf(&format!("{leaf} 0x00000000")).len(), 1);
    assert_eq!(add_leaf(&format!("{leaf} 0x00000000, or none")), [""; 0]);
    assert_eq!(add_leaf(&format!("{leaf} 0xffffffff")), [""; 0]);
    let stricter = |lines: &mut Vec<String>| {
        for line in lines {
            *line = line.replace("more in 0xffffffff", "more in 0x7fffffff");
        }
    };
    let found = with(CPUID, &|_, lines| stricter(lines));
    assert!(found[0].contains("has to be equal now"), "{found:?}");
    let found = with(CPUID, &|_, lines| {
        for line in lines {
            *line = line.replace(", or none", "");
        }
    });
    assert!(found[0].contains("is not optional any more"), "{found:?}");
    assert_eq!(with(CPUID, &|_, lines| lines.clear()).len(), 1);

    // The CPUID of one vCPU, of which one leaf changes.
    let calculated = |leaf: &str, old: &str, new: &str| {
        let lines = |values: &str| {
            let mut leaves = vec![
                String::from("0x00000000.0: 00000024 00000001 00000002 00000003 (flags 0)"),
                String::from("0x80000000.0: 80000022 00000001 00000002 00000003 (flags 0)"),
            ];
            if !values.is_empty() {
                leaves.push(format!("{leaf}: {values})"));
            }
            let lines = leaves
                .iter()
                .map(|leaf| format!("AuthenticAMD, vCPU 0 of 1, {leaf}"));
            lines.collect::<Vec<_>>()
        };
        calculated_conflicts(&lines(old), &lines(new)).len()
    };
    let zero = "00000000 00000000 00000000 00000000 (flags 1";
    let one = "00000000 00000000 00000001 00000000 (flags 1";
    let two = "00000000 00000000 00000003 00000000 (flags 1";
    let other_flags = "00000000 00000000 00000001 00000000 (flags 0";
    // Features can be new, but no features may be lost.
    let features = "0x00000007.1";
    for (old, new) in [("", one), (zero, one), (one, two)] {
        assert_eq!(calculated(features, old, new), 0, "{old} {new}");
    }
    for (old, new) in [(two, one), (one, zero), (one, ""), (one, other_flags)] {
        assert_eq!(calculated(features, old, new), 1, "{old} {new}");
    }
    // A leaf that can be missing, but only as a whole. Then one that has to be equal.
    assert_eq!(calculated("0x0000000d.10", "", one), 0);
    assert_eq!(calculated("0x0000000d.10", one, two), 1);
    assert_eq!(calculated("0x0000001f.0", "", one), 1);
    assert_eq!(calculated("0x80000006.0", one, zero), 1);
    // Another case can be new, but none can go.
    let case = "AuthenticAMD, new host, UEFI, vCPU 0 of 1";
    let without = |lines: &mut Vec<String>| lines.retain(|line| !line.starts_with(case));
    let found = with(CALCULATED, &|_, lines| without(lines));
    assert!(found[0].ends_with("this case is gone"), "{found:?}");
    let mut before = old.clone();
    without(&mut before.get_mut(CALCULATED).unwrap().1);
    assert_eq!(conflicts(&before, &old), [""; 0]);

    let change_line = |title: &str, start: &str, change: &dyn Fn(&str) -> String| {
        with(title, &|version, lines| {
            // Another version is no excuse for a lower limit.
            *version = version.map(|version| version + 1);
            let line = lines.iter_mut().find(|line| line.starts_with(start));
            let line = line.unwrap();
            *line = change(line);
        })
    };
    let virtio = format!("virtio-rng{FEATURES}");
    let set_features =
        |features: u64| change_line(DEVICES, &virtio, &|_| format!("{virtio}{features:#018x}"));
    assert_eq!(set_features(u64::MAX), [""; 0]);
    assert_eq!(set_features(0).len(), 1);
    for title in ["format", RECORD_TITLE] {
        let set_limit =
            |limit: u64| change_line(title, LONGEST, &|_| format!("{LONGEST}: {limit} bytes"));
        assert_eq!(set_limit(1 << 40), [""; 0]);
        let expected = format!("[{title}] has a lower limit for the length");
        assert_eq!(set_limit(10), [expected]);
    }

    let add = |lines: &[&str]| {
        let new = lines.iter().map(|line| String::from(*line));
        with("section 8", &|_, lines| lines.extend(new.clone()))
    };
    let more = [
        "BackendState = 9: Tape, then TapeState",
        "TapeState #1 x: u8",
    ];
    assert_eq!(add(&more), [""; 0]);
    assert_eq!(add(&["BackendState #9 x: u8"]).len(), 1);
    let device = |lines: &mut Vec<String>| lines.push("virtio-scsi: registers 1".into());
    assert_eq!(with("devices", &|_, lines| device(lines)), [""; 0]);
    let mut new = old.clone();
    new.insert("machine 9 of version 1".into(), (None, Vec::new()));
    new.insert("section 99".into(), (Some(1), Vec::new()));
    let (version, sections) = new.get_mut("format").unwrap();
    raise(version);
    sections.push("section 99: more".into());
    assert_eq!(conflicts(&old, &new), [""; 0]);
    new.get_mut("format").unwrap().1[0] = "section 1: other".into();
    assert_eq!(conflicts(&old, &new).len(), 1);

    // In the same version, there can only be sections that the machines of that version do not have.
    assert_eq!(
        with("format", &|_, lines| lines
            .push(format!("section 99: more{ONLY_SOME}"))),
        [""; 0]
    );
    for line in [
        "section 99: more",
        "section 1: more, only for some machines",
    ] {
        let found = with("format", &|_, lines| lines.push(line.into()));
        assert_eq!(found.len(), 1, "{line}: {found:?}");
    }
}

/// Two bytes in another order, which no description shows.
#[test]
fn other_bytes_of_the_same_version_are_found() {
    let [(name, state), ..] = examples();
    let old = state.to_bytes().unwrap();
    assert_eq!(conflicts_of_bytes(name, &old, &old), [""; 0]);
    let mut at = HEADER_LEN;
    let mut number = 0;
    while at + 4 < old.len() {
        number += 1;
        let len = u32::from_le_bytes(old[at + 4..at + 8].try_into().unwrap()) as usize;
        let kind = old[at];
        let mut new = old.clone();
        new[at + 8 + len - 1] ^= 1;
        let found = conflicts_of_bytes(name, &old, &new);
        let start = format!("[section {kind}] of direct.state is still version");
        assert!(
            found.len() == 1 && found[0].starts_with(&start),
            "{found:?}"
        );
        // With another version, the bytes can be other ones.
        new[at + 2] += 1;
        assert_eq!(conflicts_of_bytes(name, &old, &new), [""; 0]);
        at += 8 + len;
    }
    let required = Contents::TYPES.iter().filter(|t| !t.is_optional);
    assert_eq!(number, required.count());
    let mut new = old.clone();
    new[16] ^= 1;
    assert_eq!(conflicts_of_bytes(name, &old, &new).len(), 1);
    let record = ownership::tests::example_record();
    let mut new = record.clone();
    new[20] ^= 1;
    assert_eq!(conflicts_of_bytes(RECORD, &record, &new).len(), 1);
    new[8] += 1;
    assert_eq!(conflicts_of_bytes(RECORD, &record, &new), [""; 0]);
}

/// A name in a type is another one than the same name in another type.
#[test]
fn only_the_named_type_is_renamed() {
    let names = [
        ("SavedBy.text", "SavedBy.name"),
        ("Usage.Stopped", "Usage.Ended"),
        ("Usage", "Use"),
        ("section 10.saved_by", "section 10.program"),
    ];
    for (old, new) in [
        (
            "SavedBy #1 text: up to 64 of u8",
            "SavedBy #1 name: up to 64 of u8",
        ),
        ("SerialNumber #1 text: up to 255 of u8", ""),
        ("Contents #4 Usage: Usage", "Contents #4 Usage: Use"),
        ("Usage = 2: Stopped", "Use = 2: Ended"),
        ("Usage: one of these u8", "Use: one of these u8"),
        ("Other = 1: Usage, then Usage", "Other = 1: Usage, then Use"),
        ("Time = 2: Stopped, then i64", ""),
        ("content: up to 2 of Usage", "content: up to 2 of Use"),
        ("Usages #1 x: list of my_Usage", ""),
        ("section 10: saved_by", "section 10: program"),
        ("section 1: saved_by", ""),
    ] {
        let new = if new.is_empty() { old } else { new };
        assert_eq!(rename(old, &names), new);
        assert_eq!(rename(old, &[]), old);
    }
}

/// The number of the series of a version 0.N.M.
fn series(version: &str) -> u32 {
    let mut numbers = version.split('.');
    assert_eq!(numbers.next(), Some("0"), "{version}");
    numbers.next().unwrap().parse().unwrap()
}

/// Why this list of removed machines is not allowed in the version `this`.
fn wrong_removals(
    removed: &[RemovedMachine],
    now: &Description,
    this: &str,
    changelog: &str,
) -> Vec<String> {
    let mut found = Vec::new();
    for machine in removed {
        let title = machine.title;
        if !title.starts_with("machine ") || now.contains_key(title) {
            found.push(format!("[{title}] is not a machine that was removed"));
        }
        if series(machine.announced) >= series(machine.removed) {
            found.push(format!(
                "the removal of [{title}] was not announced in the series before"
            ));
        }
        let mut sections = changelog.split("\n## ");
        let announced = sections.find(|s| s.split_whitespace().next() == Some(machine.announced));
        if !announced.is_some_and(|section| section.contains(title)) {
            found.push(format!(
                "the changelog of {} does not contain {title:?}",
                machine.announced
            ));
        }
        if series(machine.removed) > series(this) {
            found.push(format!("[{title}] is removed too early"));
        }
    }
    found
}

/// The only exception of the promise in chapter 1.3 of the document.
#[test]
fn removed_machines_were_announced() {
    let now = describe();
    let this = env!("CARGO_PKG_VERSION");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let changelog = fs::read_to_string(root.join("CHANGELOG.md")).unwrap();
    assert_eq!(
        wrong_removals(REMOVED_MACHINES, &now, this, &changelog),
        [""; 0]
    );

    let title = "machine 1 of version 3";
    let machine = |announced, removed| RemovedMachine {
        title,
        announced,
        removed,
    };
    let mut without = now.clone();
    without.remove(title).unwrap();
    assert_eq!(conflicts(&now, &without, &[]).len(), 1);
    let right = [machine("0.2.3", "0.3.0")];
    assert_eq!(conflicts(&now, &without, &right), [""; 0]);
    let changelog = format!(
        "# Changelog\n\n## 0.4.0 (2027-03-01)\n\n- {title}\n\n## 0.3.0 (2027-02-01)\n\n- {title}\n\n\
         ## 0.2.3 (2027-01-02)\n\n- The next series removes {title}.\n\n## 0.2.2 (2027-01-01)\n"
    );
    let wrong =
        |machine, description, this| wrong_removals(&[machine], description, this, &changelog);
    assert_eq!(wrong(right[0], &without, "0.3.0"), [""; 0]);
    assert_eq!(wrong(right[0], &without, "0.4.1"), [""; 0]);
    for (machine, description, this) in [
        // It is still there, no announcement in time, not in the changelog, and too early.
        (right[0], &now, "0.3.0"),
        (machine("0.3.0", "0.3.1"), &without, "0.3.1"),
        (machine("0.4.0", "0.3.0"), &without, "0.4.0"),
        (machine("0.2.2", "0.3.0"), &without, "0.3.0"),
        (machine("0.2.4", "0.3.0"), &without, "0.3.0"),
        (right[0], &without, "0.2.9"),
    ] {
        let found = wrong(machine, description, this);
        assert_eq!(found.len(), 1, "{found:?}");
    }
}

/// `scripts/release-compat.sh` tries the programs of the same releases. Only the last one can be missing
/// there, because its archive has a checksum only after its commit.
#[test]
fn the_script_has_the_same_releases() {
    let script = include_str!("../../../../../scripts/release-compat.sh");
    let (_, table) = script.split_once("\nreleases='\n").unwrap();
    let (table, _) = table.split_once('\'').unwrap();
    let mut in_script: Vec<_> = table
        .lines()
        .map(|line| line.split(' ').next().unwrap().to_string())
        .collect();
    let paths = releases().into_iter().map(|(path, _)| path);
    let stored: Vec<_> = paths
        .map(|path| path.file_name().unwrap().to_str().unwrap().to_string())
        .collect();
    let this = env!("CARGO_PKG_VERSION").to_string();
    if stored.contains(&this) && !in_script.contains(&this) {
        in_script.push(this);
    }
    in_script.sort();
    assert_eq!(in_script, stored, "see docs/releasing.md");
}
