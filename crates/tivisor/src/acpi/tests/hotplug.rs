//! Runs the AML code for hotplug with `acpiexec` of ACPICA, which simulates the registers with memory. It
//! is in the package `acpica-tools`. In `src/machine/tests/hotplug_linux.rs`, Linux runs the same code.

use std::fs;
use std::io::ErrorKind;
use std::process::Command;

use super::*;
use crate::directory::Directory;
use crate::saved::MAX_VCPUS;

/// Slots whose bits and names need all lengths of integers and both digits.
const PORTS: [u8; 6] = [1, 9, 10, 16, 29, 31];
/// Not among them.
const NO_PORT: u8 = 11;

/// What a VM with these ports has in the registers.
#[derive(Clone, Copy, Default)]
struct Registers {
    check: u32,
    eject: u32,
    present: u32,
}

/// Runs the commands, and returns the output of each. `None` if the host has no `acpiexec`. Each few of
/// them are a run of their own, because the program has a limit for their length.
fn run(registers: Registers, commands: &[String]) -> Option<Vec<String>> {
    let parts = commands.chunks(6);
    let output: Option<Vec<_>> = parts.map(|part| run_few(registers, part)).collect();
    Some(output?.concat())
}

fn run_few(registers: Registers, commands: &[String]) -> Option<Vec<String>> {
    let directory = Directory::new_in(&std::env::temp_dir());
    let (code, start) = (
        directory.0.join("dsdt.aml"),
        directory.0.join("registers.txt"),
    );
    fs::write(&code, dsdt(&map(), &PORTS)).unwrap();
    let Registers {
        check,
        eject,
        present,
    } = registers;
    let values = [("CHEK", check), ("EJCT", eject), ("PRES", present)];
    let values = values.map(|(name, value)| format!("\\_SB.{name} {value:#x}\n"));
    fs::write(&start, values.concat()).unwrap();
    let mut command = Command::new("acpiexec");
    command.current_dir(&directory.0).arg("-fi").arg(&start);
    let commands: Vec<_> = commands.iter().map(|c| format!("evaluate {c}")).collect();
    command.arg("-b").arg(commands.join(";")).arg(&code);
    let output = match command.output() {
        Err(e) if e.kind() == ErrorKind::NotFound => {
            println!("NOT TESTED: this host has no acpiexec");
            return None;
        }
        output => output.unwrap(),
    };
    let text = String::from_utf8(output.stdout).unwrap() + &String::from_utf8_lossy(&output.stderr);
    for bad in ["Error", "error", "failed", "Abort"] {
        assert!(!text.contains(bad), "{text}");
    }
    let parts: Vec<_> = text.split("Evaluating ").skip(1).map(Into::into).collect();
    assert_eq!(parts.len(), commands.len(), "{text}");
    Some(parts)
}

/// The integer in the output of a command.
#[track_caller]
fn integer(output: &str) -> u64 {
    let (_, value) = output.split_once("[Integer] = ").expect(output);
    u64::from_str_radix(value.split_whitespace().next().unwrap(), 16).unwrap()
}

fn behind(slot: u8, method: &str) -> String {
    format!("\\_SB.PCI0.HP{slot:02X}.DEV0.{method}")
}

#[test]
fn each_port_has_its_place_and_its_bits() {
    let present = 1 << 9 | 1 << 29 | 1 << 31;
    let mut commands = Vec::new();
    for slot in PORTS {
        commands.push(format!("\\_SB.PCI0.HP{slot:02X}._ADR"));
        commands.extend(["_ADR", "_SUN", "_STA"].map(|name| behind(slot, name)));
        commands.push(format!("{} 1", behind(slot, "_EJ0")));
        commands.push("\\_SB.RMOV".into());
    }
    let registers = Registers {
        present,
        ..Registers::default()
    };
    let Some(output) = run(registers, &commands) else {
        return;
    };
    for (slot, output) in PORTS.into_iter().zip(output.chunks(6)) {
        let status = if present & 1 << slot == 0 { 0 } else { 0xf };
        let place = u64::from(slot) << 16;
        let found = [0, 1, 2, 3, 5].map(|i| integer(&output[i]));
        assert_eq!(found, [place, 0, slot.into(), status, 1 << slot]);
        assert!(output[4].contains("No object was returned"), "{output:?}");
    }
}

/// The method takes exactly the bits away that it has read, and passes each on. Bits without a port do
/// nothing.
#[test]
fn the_event_passes_all_requests_on() {
    let nothing = 1 << NO_PORT;
    let all = PORTS.iter().fold(nothing, |bits, slot| bits | 1 << slot);
    for (check, eject) in [
        (0, 0),
        (nothing, nothing),
        (1 << 31, 0),
        (0, 1 << 1),
        (1 << 9 | 1 << 29, 1 << 29),
        (all, all),
    ] {
        let registers = Registers {
            check,
            eject,
            ..Registers::default()
        };
        let commands = ["\\_GPE._E01", "\\_SB.CHEK", "\\_SB.EJCT"].map(String::from);
        let Some(output) = run(registers, &commands) else {
            return;
        };
        // The program can pass them on a little later.
        let output = output.concat();
        let count = |text: &str| output.matches(text).count() as u32;
        assert_eq!(count("(Device Check)"), (check & !nothing).count_ones());
        assert_eq!(count("(Eject Request)"), (eject & !nothing).count_ones());
        // The memory still has what the method has written there.
        for (name, value) in [("CHEK", check), ("EJCT", eject)] {
            let (_, output) = output.split_once(&format!("\\_SB.{name}\n")).unwrap();
            assert_eq!(integer(output), value.into());
        }
    }
}

/// The guest gets nothing, whatever it asks for, and learns why. No buffer from it is a mistake that ends
/// the method.
#[test]
fn osc_gives_the_guest_nothing() {
    const HOST_BRIDGE: &str = "5B 4D DB 33 F7 1F 1C 40 96 57 74 41 C0 3D D7 66";
    const OTHER: &str = "5B 4D DB 33 F7 1F 1C 40 96 57 74 41 C0 3D D7 67";
    let cases: [(&str, u8, &[u8], &[u8]); 12] = [
        // Supported features stay, and all wishes are masked.
        (
            HOST_BRIDGE,
            1,
            &[0, 0, 0, 0, 0x1f, 1, 0, 0, 0x1d, 1, 0, 0],
            &[0x10, 0, 0, 0, 0x1f, 1, 0, 0, 0, 0, 0, 0],
        ),
        // A question, without any effect here.
        (
            HOST_BRIDGE,
            1,
            &[1, 0, 0, 0, 0x1f, 1, 0, 0, 1, 0, 0, 0x80],
            &[0x11, 0, 0, 0, 0x1f, 1, 0, 0, 0, 0, 0, 0],
        ),
        // It wants nothing.
        (HOST_BRIDGE, 1, &[0; 12], &[0; 12]),
        (
            HOST_BRIDGE,
            1,
            &[0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 7],
            &[0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 7],
        ),
        (
            HOST_BRIDGE,
            2,
            &[0; 12],
            &[8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        ),
        (OTHER, 1, &[0; 12], &[4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
        ("5B", 1, &[0; 4], &[4, 0, 0, 0]),
        // Too short.
        (HOST_BRIDGE, 1, &[1; 11], &[3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1]),
        (HOST_BRIDGE, 1, &[0; 4], &[2, 0, 0, 0]),
        (HOST_BRIDGE, 1, &[9; 3], &[9; 3]),
        (OTHER, 1, &[9], &[9]),
        (HOST_BRIDGE, 1, &[0; 8], &[2, 0, 0, 0, 0, 0, 0, 0]),
    ];
    let bytes = |data: &[u8]| {
        let data = data.iter().map(|byte| format!("{byte:02X}"));
        data.collect::<Vec<_>>().join(" ")
    };
    let commands = cases.map(|(uuid, revision, data, _)| {
        let count = data.len() / 4;
        format!(
            "\\_SB.PCI0._OSC ({uuid}) {revision} {count} ({})",
            bytes(data)
        )
    });
    let Some(output) = run(Registers::default(), &commands) else {
        return;
    };
    for ((.., expected), output) in cases.into_iter().zip(output) {
        let length = format!("[Buffer] Length {:02X} = ", expected.len());
        let (_, found) = output.split_once(&length).expect(&output);
        let (_, found) = found.split_once("0000: ").unwrap();
        let (found, _) = found.split_once("//").unwrap();
        assert_eq!(found.trim(), bytes(expected));
    }
}

/// Direct boot refuses tables that do not fit, but only when the VM exists already. So all that a user
/// can ask for must fit.
#[test]
fn the_tables_of_the_largest_vm_fit() {
    let ids: Vec<_> = (0..MAX_VCPUS as u32).collect();
    let ports: Vec<_> = (1..32).collect();
    let map = AddressMap::direct_boot(5 << 30, 46).unwrap();
    let len = tables(&ids, &map, &ports).len() as u64;
    assert!(START + len <= crate::smbios::START, "{len}");
}
