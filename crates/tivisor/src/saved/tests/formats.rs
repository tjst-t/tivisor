//! Finds a change of what is in a saved VM whose version has stayed the same.
//!
//! `tests/saved_formats/` has a directory for each release that has to be readable, and `current`
//! for the source as it is. Each has the same files, which say how the data are made:
//!
//! - `layout.txt`: every section, type of machine and device in words, and all their versions
//! - `direct.state`, `uefi.state`, `direct.ram`: the state of a VM that only exists here, for each type
//!   of machine, and the start of a file with RAM. The second one does not contain its image of the
//!   firmware
//!
//! `docs/spec/01-vm-execution/04-saved-state.md` says when a version changes, and what these tests
//! cannot find.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{env, fs};

use super::*;
use crate::address_map::AddressMap;
use crate::firmware::{self, Firmware};
use crate::host::Host;
use crate::machine::{BootSource, Config, Machine, VmState};
use crate::pci::DeviceState;
use crate::save::SaveFiles;
use crate::smbios::{Hardware, SerialNumber, Uuid};
use crate::uefi::{Running, empty_disk};
use crate::virtio::tests::net::unused_nic;
use crate::virtio::{BackendState, VirtioPci};
use crate::{acpi, linux, smbios};

/// Setting this replaces the files in `current`.
const STORE: &str = "TIVISOR_STORE_SAVED_FORMATS";
const LAYOUT: &str = "layout.txt";
const CPUID: &str = "CPUID";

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
        format!("section {kind}: {name}")
    });
    all.insert("format".into(), (Some(VERSION), names.collect()));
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
        all.insert(title, (None, describe_machine(*machine)));
    }
    all.insert(
        "file of the RAM".into(),
        (Some(ram::VERSION), describe_ram()),
    );
    all.insert("devices".into(), (None, describe_devices()));
    all.insert(CPUID.into(), (None, describe_cpuid()));
    all
}

/// What the guest finds, for VMs with the same numbers on every host.
fn describe_machine(machine: MachineVersion) -> Vec<String> {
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
                add("ACPI", &acpi::tables(&ids, &map));
                add("SMBIOS", &smbios::tables(&hardware));
                add("zero page", &linux::tests::zero_page(&map));
            }
            MachineVersion::Uefi1 => {
                let order = [2.into(), PciSlot::behind_port(5, 1)];
                let items = firmware::items(&ids, &hardware, &order);
                for (key, content) in items.finish() {
                    add(&format!("fw_cfg {key:#06x}"), &content);
                }
            }
        }
    }
    lines
}

/// Which bits of the CPUID a guest can see, whatever the CPU of the host is.
fn describe_cpuid() -> Vec<String> {
    let leaves = crate::cpuid::shown()
        .iter()
        .flat_map(|(leaf, subleaf, bits)| {
            let subleaf = subleaf.map(|subleaf| format!(".{subleaf}"));
            let name = format!("{leaf:#010x}{}", subleaf.unwrap_or_default());
            let registers = ["EAX", "EBX", "ECX", "EDX"].into_iter().zip(bits);
            registers.map(move |(register, bits)| format!("{name} {register}: {bits:#010x}"))
        });
    leaves.collect()
}

/// The bits that `new` does not show any more, for each register.
fn hidden_bits(old: &[String], new: &[String]) -> Vec<String> {
    let parse = |line: &str| {
        let (register, bits) = line.split_once(": 0x").unwrap();
        (
            String::from(register),
            u32::from_str_radix(bits, 16).unwrap(),
        )
    };
    let new: BTreeMap<_, _> = new.iter().map(|line| parse(line)).collect();
    let hidden = old.iter().map(|line| {
        let (register, bits) = parse(line);
        let hidden = bits & !new.get(&register).copied().unwrap_or(0);
        (hidden != 0).then(|| format!("  - {register}: {hidden:#010x}"))
    });
    hidden.flatten().collect()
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

/// The devices of a new VM. A restore refuses a device with other registers than the saved one. The
/// features are not here: a restored device keeps those that it had, so there can be more.
fn describe_devices() -> Vec<String> {
    let boot = BootSource::Firmware(Firmware::new(vec![0xf4; Firmware::IMAGE_SIZE as usize]));
    let mut config = Config::new(Topology::one_package(1), 256 * MIB, boot, Duration::ZERO);
    config.add_devices = Box::new(|vm, root, _| {
        root.add(1, VirtioPci::rng(vm)?)?;
        root.add(2, VirtioPci::disk(vm, &empty_disk())?)?;
        root.add(3, VirtioPci::nic(vm, &unused_nic())?)?;
        root.add_behind_port(4, vec![VirtioPci::disk_behind_port(vm, &empty_disk())?])?;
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
        "LPC bridge",
    ];
    let functions = &contents.pci.functions;
    assert_eq!(functions.len(), names.len());
    let mut lines = Vec::new();
    for (name, function) in names.iter().zip(functions) {
        let registers = crc32(&function.registers);
        let bars = function.bars.map(|bar| bar.map_or(0, |bar| bar.size));
        lines.push(format!(
            "{name}: registers {registers:#010x}, BARs {bars:x?}"
        ));
        if let DeviceState::Virtio(state) = &function.device {
            let queues: Vec<_> = state.registers.queues.iter().map(|q| q.max_size).collect();
            let mut config = state.registers.config.clone();
            if let BackendState::Disk(_) = state.backend {
                // The size of the blocks, and more about them. It depends on the file system.
                config[20..36].fill(0);
            }
            let vectors = state.vectors.len();
            lines.push(format!(
                "{name}: queues {queues:?}, {vectors} vectors, configuration {config:x?}"
            ));
        }
    }
    lines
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
fn examples() -> [(&'static str, SavedState); 2] {
    let state = |machine, contents| SavedState {
        id: HEADER.id,
        machine,
        contents,
    };
    let direct = example::contents(3, 2, 8 * GIB);
    let uefi = example::uefi_contents(3, 2, 8 * GIB);
    [
        ("direct.state", state(MachineVersion::DirectBoot3, direct)),
        ("uefi.state", state(MachineVersion::Uefi1, uefi)),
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

/// All files as the source makes them now.
fn files_now(description: &Description) -> Vec<(&'static str, Vec<u8>)> {
    let mut files = vec![(LAYOUT, to_text(description).into_bytes())];
    for (name, state) in examples() {
        let mut data = state.to_bytes().unwrap();
        if let Some(image) = image_in(&data) {
            data.drain(image);
        }
        files.push((name, data));
        if state.machine == MachineVersion::DirectBoot3 {
            let map = &state.contents.configuration.addresses;
            files.push(("direct.ram", ram::start_of_file(map, state.id).0.into()));
        }
    }
    files
}

/// The directories of releases, with their descriptions.
fn releases() -> Vec<(PathBuf, Description)> {
    let entries = fs::read_dir(directory()).unwrap();
    let paths = entries.map(|entry| entry.unwrap().path());
    let mut paths: Vec<_> = paths.filter(|path| !path.ends_with("current")).collect();
    paths.sort();
    let read = |path: PathBuf| {
        let text = fs::read_to_string(path.join(LAYOUT)).unwrap();
        (path, from_text(&text))
    };
    paths.into_iter().map(read).collect()
}

/// Why data with the description `old` could be misunderstood or refused by a version with the
/// description `new`.
fn conflicts(old: &Description, new: &Description) -> Vec<String> {
    let mut found = Vec::new();
    let lines_of = |d: &Description, title: &str| d.get(title).map(|(_, l)| l.clone());
    for (title, (version, lines)) in old {
        let is_section = title.starts_with("section ");
        let Some((new_version, new_lines)) = new.get(title) else {
            // The list in "format" has its own version.
            if !is_section {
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
            let hidden = hidden_bits(lines, new_lines).join("\n");
            if !hidden.is_empty() {
                found.push(format!("[{title}] hides what guests have:\n{hidden}"));
            }
            continue;
        }
        // More numbers and more devices do no harm, because older versions refuse them.
        let first_word = |line: &str| line.split([' ', ':']).next().map(String::from);
        let known: BTreeSet<_> = lines.iter().map(|line| first_word(line)).collect();
        let is_harmless = |line: &str| {
            let is_new = !known.contains(&first_word(line));
            (is_section && (is_new || line.contains(" = "))) || (title == "devices" && is_new)
        };
        let missing = lines.iter().filter(|line| !new_lines.contains(line));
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
    // A number must not get another meaning, whatever the versions are.
    let sections = lines_of(old, "format").into_iter().flatten();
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
- [devices]: there is no version. A device of an old VM has to stay as it was
- [CPUID]: there is no version. A restore refuses a VM that has a feature which is hidden now
If only the name of a field or type is another one, and its meaning is the same, change the name in the
layout.txt of the releases too.
See chapter 1.3 of docs/spec/01-vm-execution/04-saved-state.md";

/// Fails if a version has stayed the same although something else has not.
#[track_caller]
fn agrees_with_releases(description: &Description) {
    for (path, old) in releases() {
        let found = conflicts(&old, description).join("\n");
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
    // First, so that nobody stores a wrong description.
    agrees_with_releases(&description);
    let current = directory().join("current");
    let files = files_now(&description);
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
        for (name, state) in examples() {
            let mut data = fs::read(path.join(name)).unwrap();
            if let Some(image) = image_in(&data) {
                let firmware = state.contents.firmware.as_ref().unwrap();
                data.splice(image.start..image.start, firmware.image.0.iter().copied());
            }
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
    assert_eq!(from_text(&to_text(&old)), old);
    assert_eq!(conflicts(&old, &old), [""; 0]);
    let with = |title: &str, change: &dyn Fn(&mut Option<u32>, &mut Vec<String>)| {
        let mut new = old.clone();
        let (version, lines) = new.get_mut(title).unwrap();
        change(version, lines);
        conflicts(&old, &new)
    };
    let raise = |version: &mut Option<u32>| *version = version.map(|v| v + 1);
    for title in old.keys().filter(|title| *title != CPUID) {
        let has_version = old[title].0.is_some();
        // A line that is gone, is another one, or is new at the end of a known type.
        for change in [
            (|l: &mut Vec<String>| drop(l.pop())) as fn(&mut Vec<String>),
            |l| l[0].push('1'),
            |l| {
                let line = l.last().unwrap();
                let word = line.split([' ', ':']).next().unwrap();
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

    let change_bits = |change: &dyn Fn(u32) -> u32| {
        with(CPUID, &|_, lines| {
            let is_changed = |line: &&mut String| line.starts_with("0x00000001 ECX: ");
            let line = lines.iter_mut().find(is_changed).unwrap();
            let bits = u32::from_str_radix(&line[line.len() - 8..], 16).unwrap();
            line.replace_range(line.len() - 8.., &format!("{:08x}", change(bits)));
        })
    };
    assert_eq!(change_bits(&|bits| bits | 1 << 2), [""; 0]);
    let expected = "[CPUID] hides what guests have:\n  - 0x00000001 ECX: 0x00000001";
    assert_eq!(change_bits(&|bits| bits & !1), [expected]);
    assert_eq!(with(CPUID, &|_, lines| lines.clear()).len(), 1);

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
}
