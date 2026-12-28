//! Linux writes to a disk all the time, while it is saved and restored again and again (S-Q9).
//!
//! `cargo test` runs a short version. To run the long one:
//!
//! ```text
//! cargo test --test restore_disk -- --ignored --nocapture
//! ```

use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use tivisor::api::client::{self, Identity, Operation};
use tivisor::clock::GuestTime;
use tivisor::control::Event;
use tivisor::host::Host;
use tivisor::isolation::{Isolation, Uses};
use tivisor::linux::Kernel;
use tivisor::machine::{BootSource, Config, End, Machine, MachineError, SavedVm};
use tivisor::pci::{DeviceNotRestored, PciNotRestored, PciSlot};
use tivisor::restore::VmNotRestored;
use tivisor::save::SaveFiles;
use tivisor::saved::{DeviceKind, SavedState};
use tivisor::topology::Topology;
use tivisor::virtio::{DeviceThread, Disk, DiskOptions, VirtioPci, WriteErrors};
use tivisor::vmgenid::OnRestore;

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/busy_linux.rs"]
mod busy_linux;
#[path = "common/directory.rs"]
mod directory;
#[path = "common/linux_events.rs"]
mod linux_events;
#[path = "common/remote.rs"]
mod remote;
#[path = "common/stuck.rs"]
mod stuck;
#[path = "common/wait.rs"]
mod wait;
use busy_linux::{Files, VCPUS, assert_no_problems, text, wait_for_all_cpus};
use directory::Directory;
use remote::{Output, TIMEOUT};

const RAM: u64 = 128 << 20;
/// The device for random numbers and the disk have the places that they have in `tivisor run`.
const RNG_SLOT: u8 = 1;
const SLOT: u8 = 2;
const PCI_SLOT: PciSlot = PciSlot::on_bus_0(SLOT);
const COMMAND_LINE: &str = "console=ttyS0 panic=-1";
/// Each process has as many blocks of 4 KiB for itself.
const BLOCKS: usize = 64;
const BLOCK: usize = 4096;
const SIZE: usize = VCPUS as usize * BLOCKS * BLOCK;
/// After so many writes, a process prints its letter.
const LETTER: u64 = 16;

// Four processes, each with its own blocks. Each writes the numbers from 1, one after another, to
// its next block, and reads the last block again. The first one has none before it: after a reset, the
// disk still has the numbers from before. Every eighth write is flushed. If a system call fails or a
// number is wrong, the process prints an `X` and stops.
machine_code!(
    writing_init,
    "sub rsp, 32768",
    "mov eax, 83", // mkdir
    "lea rdi, [rip + 20f]",
    "xor esi, esi",
    "syscall",      // may exist
    "mov eax, 165", // mount
    "lea rdi, [rip + 21f]",
    "lea rsi, [rip + 20f]",
    "lea rdx, [rip + 21f]",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "call 4f",
    "mov eax, 2", // open
    "lea rdi, [rip + 22f]",
    "mov esi, 0x4002", // O_RDWR | O_DIRECT
    "call 4f",
    "mov r12d, eax",
    "mov ebx, 3",
    "2: mov eax, 57", // fork
    "call 4f",
    "test eax, eax",
    "jz 3f",
    "dec ebx",
    "jnz 2b",
    "3: lea r15, [rsp + 8192]",
    "and r15, -4096",
    "mov r14d, 1",
    "8: mov rdi, r15",
    "mov rax, r14",
    "mov ecx, 512",
    "rep stosq",
    "mov rcx, r14",
    "call 9f",
    "mov eax, 18", // pwrite64
    "mov rsi, r15",
    "call 5f",
    "test r14d, 7",
    "jnz 3f",
    "mov eax, 74", // fsync
    "mov edi, r12d",
    "call 4f",
    "3: cmp r14, 1",
    "je 3f",
    "lea rcx, [r14 - 1]",
    "call 9f",
    "mov eax, 17", // pread64
    "lea rsi, [r15 + 4096]",
    "call 5f",
    "lea rdi, [r15 + 4096]",
    "lea rax, [r14 - 1]",
    "mov ecx, 512",
    "repe scasq",
    "jne 6f",
    "test r14d, 15",
    "jnz 3f",
    "lea eax, [rbx + 0x61]",
    "call 7f",
    "3: inc r14",
    "jmp 8b",
    // The position of the block for the number in `rcx`.
    "9: and ecx, 63",
    "mov r10d, ebx",
    "shl r10d, 6",
    "add r10d, ecx",
    "shl r10d, 12",
    "ret",
    // Reads or writes a block.
    "5: mov edi, r12d",
    "mov edx, 4096",
    "syscall",
    "cmp rax, 4096",
    "jne 6f",
    "ret",
    // Makes a system call.
    "4: syscall",
    "test rax, rax",
    "js 6f",
    "ret",
    "6: mov eax, 0x58",
    "call 7f",
    "3: mov eax, 34", // pause
    "syscall",
    "jmp 3b",
    // Prints the letter in `al`.
    "7: mov [r15 + 8192], al",
    "mov eax, 1", // write
    "mov edi, 1",
    "lea rsi, [r15 + 8192]",
    "mov edx, 1",
    "syscall",
    "ret",
    "20: .asciz \"/dev\"",
    "21: .asciz \"devtmpfs\"",
    "22: .asciz \"/dev/vda\"",
);

/// Opens the file again, as the process of the next VM does.
fn open(path: &Path) -> Disk {
    let mut options = OpenOptions::new();
    options.read(true).write(true).custom_flags(libc::O_DIRECT);
    let options_of_disk = DiskOptions {
        write_errors: WriteErrors::Report,
        ..DiskOptions::default()
    };
    Disk::new(options.open(path).unwrap().into(), options_of_disk).unwrap()
}

fn config(disk: Disk, output: &Output) -> Config {
    let boot = BootSource::Kernel(Kernel {
        image: boot::kernel(),
        initramfs: boot::cpio("init", &boot::elf(writing_init())),
        command_line: COMMAND_LINE.into(),
    });
    let mut config = Config::new(Topology::one_package(VCPUS), RAM, boot, Duration::ZERO);
    config.serial = Box::new(output.clone());
    config.add_devices = Box::new(move |vm, root, _| {
        let thread = DeviceThread::new()?;
        root.add(RNG_SLOT, VirtioPci::rng(vm, &thread)?)?;
        root.add(SLOT, VirtioPci::disk(vm, &thread, &disk)?)?;
        Ok(())
    });
    config.on_event = Box::new(|_, event| {
        let is_wrong = matches!(event, Event::DiskError { .. } | Event::DeviceFailed { .. });
        assert!(!is_wrong, "{event:?}");
    });
    config
}

/// Runs the machine until every process has written, and saves it. Returns what it printed.
fn run_and_save(mut machine: Machine, output: &Output, files: Option<&Files>) -> String {
    let handle = machine.handle();
    let thread = thread::spawn(move || {
        let result = machine.run();
        // Before that, writes can still be on their way.
        machine.wait_until_unused(TIMEOUT).unwrap();
        result
    });
    wait_for_all_cpus(output, 0, || format!("{:?}", handle.result()));
    if let Some(files) = files {
        let files = SaveFiles {
            state: &files.state,
            ram: &files.ram,
        };
        let result = handle.save(&files, TIMEOUT, &|| false);
        result.unwrap_or_else(|e| panic!("{e}:\n{}", text(output, 0)));
    }
    assert!(handle.end());
    assert_eq!(wait::join(thread, TIMEOUT).unwrap(), End::Requested);
    let text = text(output, 0);
    assert_no_problems(&text);
    text
}

fn restore(config: Config, files: &Files) -> Result<Machine, MachineError> {
    restore_on(Host::open().unwrap(), config, files)
}

fn restore_on(host: Host, config: Config, files: &Files) -> Result<Machine, MachineError> {
    let saved = SavedVm {
        state: SavedState::read_from_file(&files.state).unwrap(),
        ram: &files.ram,
        generation_id: OnRestore::New,
        waits: false,
        time: GuestTime::Saved,
    };
    Machine::restore(host, config, saved, &|| false)
}

/// Every write before the last one of its process is on the disk. Returns the last number of each.
fn check_disk(path: &Path) -> Vec<u64> {
    let content = fs::read(path).unwrap();
    assert_eq!(content.len(), SIZE);
    let processes = content.chunks(BLOCKS * BLOCK).map(|blocks| {
        let numbers = blocks.chunks(BLOCK).map(|block| {
            let mut numbers = block.as_chunks().0.iter().map(|n| u64::from_le_bytes(*n));
            let first = numbers.next().unwrap();
            assert!(numbers.all(|n| n == first), "a part of a block is old");
            first
        });
        let numbers: Vec<_> = numbers.collect();
        let last = *numbers.iter().max().unwrap();
        for back in 0..BLOCKS as u64 {
            let expected = last.saturating_sub(back);
            assert_eq!(numbers[(expected % BLOCKS as u64) as usize], expected);
        }
        last
    });
    processes.collect()
}

/// A wait can begin at any time. The rest of a message of the kernel is not from the processes.
#[test]
fn a_wait_can_begin_in_a_message_of_the_kernel() {
    let old = "abcd[    0.000000] Linux version 6.8.0";
    let output = Output::default();
    let add = |text: &str| output.0.lock().unwrap().extend(text.as_bytes());
    add(old);
    add("-31-generic (buildd@lcy02-amd64-080)\n[    0.1");
    let (sender, is_over) = mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(|| {
            wait_for_all_cpus(&output, old.len(), || "the test ends".into());
            sender.send(()).unwrap();
        });
        let wait = |ms| is_over.recv_timeout(Duration::from_millis(ms));
        assert!(wait(100).is_err());
        add("23456] a CPU dies: abcd\nbca");
        assert!(wait(100).is_err());
        add("d");
        wait(10_000).unwrap();
    });
}

fn move_often(moves: usize) {
    let directory = Directory::new_in(Path::new(env!("CARGO_TARGET_TMPDIR")));
    let path = directory.0.join("disk");
    fs::write(&path, vec![0; SIZE]).unwrap();
    let files = Files::in_memory();
    let output = Output::default();
    let machine = Machine::new(Host::open().unwrap(), config(open(&path), &output)).unwrap();
    let mut letters = [0; VCPUS as usize];
    let mut count = |text: &str| {
        let output = boot::program_output(text);
        for (letter, count) in (b'a'..).zip(&mut letters) {
            *count += output.bytes().filter(|&b| b == letter).count() as u64;
        }
    };
    count(&run_and_save(machine, &output, Some(&files)));
    let first = check_disk(&path);
    let mut last = first.clone();
    for round in 1..=moves {
        let output = Output::default();
        let machine = restore(config(open(&path), &output), &files);
        let machine = machine.unwrap_or_else(|e| panic!("{round}: {e}"));
        assert_eq!(
            check_disk(&path),
            last,
            "the disk has changed before the start"
        );
        let next = (round != moves).then_some(&files);
        count(&run_and_save(machine, &output, next));
        let now = check_disk(&path);
        // The letters can be from before the save, so a slow host has perhaps written nothing yet.
        assert!(now.iter().zip(&last).all(|(now, last)| now >= last));
        last = now;
    }
    for (last, letters) in last.iter().zip(letters) {
        assert!(letters > 0 && *last >= letters * LETTER, "{last} {letters}");
    }
    assert!(last.iter().zip(&first).all(|(last, first)| last > first));
    println!("{moves} moves, writes of each process: {last:?}");
}

#[test]
fn linux_writes_across_moves() {
    move_often(5);
}

#[test]
#[ignore = "takes half a minute"]
fn linux_writes_across_100_moves() {
    move_often(100);
}

/// Linux continues in `tivisor restore`, writes to its disk, and starts again from the arguments.
#[test]
fn linux_writes_after_the_command() {
    let directory = Directory::new_in(Path::new(env!("CARGO_TARGET_TMPDIR")));
    let path = directory.0.join("disk");
    fs::write(&path, vec![0; SIZE]).unwrap();
    let saved = directory.0.join("saved");
    fs::create_dir(&saved).unwrap();
    let create = |name| File::create_new(saved.join(name)).unwrap();
    let files = Files {
        state: create("state"),
        ram: create("ram"),
        directory: None,
    };
    let output = Output::default();
    let machine = Machine::new(Host::open().unwrap(), config(open(&path), &output)).unwrap();
    run_and_save(machine, &output, Some(&files));
    let first = check_disk(&path);

    let (kernel, initramfs) = (directory.0.join("kernel"), directory.0.join("initramfs"));
    fs::write(&kernel, boot::kernel()).unwrap();
    fs::write(&initramfs, boot::cpio("init", &boot::elf(writing_init()))).unwrap();
    let sockets = Directory::for_sockets();
    let socket = sockets.0.join("api");
    let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
    command.arg("restore").arg(&saved);
    command.arg("--kernel").arg(&kernel);
    command.arg("--initramfs").arg(&initramfs);
    command.arg("--cmdline").arg(COMMAND_LINE);
    command.arg("--disk").arg(&path).arg("--api").arg(&socket);
    let errors = directory.0.join("errors");
    command.stderr(File::create(&errors).unwrap());
    let mut process = Vmm(command.stdout(Stdio::piped()).spawn().unwrap());
    let output = Output::default();
    let mut serial = process.0.stdout.take().unwrap();
    let mut to = output.clone();
    let reader = thread::spawn(move || std::io::copy(&mut serial, &mut to));
    let messages = || fs::read_to_string(&errors).unwrap();
    while !messages().contains("restored the saved VM") {
        assert!(process.0.try_wait().unwrap().is_none(), "{}", messages());
        thread::sleep(Duration::from_millis(1));
    }
    wait_for_all_cpus(&output, 0, messages);
    let is_new = |from| text(&output, from).contains("Linux version");
    assert!(!is_new(0));
    // Each process prints at least one more letter every time. Then it has used all of its blocks, so
    // after the reset, it finds other numbers in all of them.
    for _ in 0..BLOCKS as u64 / LETTER {
        let from = output.0.lock().unwrap().len();
        wait_for_all_cpus(&output, from, messages);
    }

    let identity = Identity::new(&socket, None, None).unwrap();
    client::operate(&socket, Operation::Pause, &identity).unwrap();
    // The devices of a paused VM go on, so a write can still come. It does not matter which.
    let start = Instant::now();
    let last = loop {
        let last = check_disk(&path);
        if last == check_disk(&path) && last.iter().zip(&first).all(|(last, first)| last > first) {
            break last;
        }
        assert!(start.elapsed() < TIMEOUT, "{last:?} {first:?}");
        thread::sleep(Duration::from_millis(1));
    };
    println!("the last writes before the save {first:?} and after it {last:?}");
    assert!(last.iter().all(|&last| last >= BLOCKS as u64), "{last:?}");

    let from = output.0.lock().unwrap().len();
    for operation in [Operation::Reset, Operation::Resume] {
        let identity = Identity::new(&socket, None, None).unwrap();
        client::operate(&socket, operation, &identity).unwrap();
    }
    let start = Instant::now();
    while !is_new(from) {
        assert!(start.elapsed() < TIMEOUT, "{}", messages());
        thread::sleep(Duration::from_millis(1));
    }
    let from = output.0.lock().unwrap().len();
    wait_for_all_cpus(&output, from, messages);
    client::terminate(&socket, None, None).unwrap();
    assert_eq!(process.0.wait().unwrap().code(), Some(0), "{}", messages());
    reader.join().unwrap().unwrap();
    assert_no_problems(&text(&output, 0));
}

/// Ends with the test, also if that fails.
struct Vmm(Child);

impl Drop for Vmm {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Linux writes all the time, while one command after another runs, saves and restores it. Everything
/// is as a user does it, with all restrictions.
#[test]
fn linux_writes_across_run_save_and_restore() {
    const MOVES: usize = 3;
    let directory = Directory::new_in(Path::new(env!("CARGO_TARGET_TMPDIR")));
    let sockets = Directory::for_sockets();
    let socket = sockets.0.join("api");
    let place = |name: &str| directory.0.join(name);
    let path = place("disk");
    fs::write(&path, vec![0; SIZE]).unwrap();
    fs::write(place("kernel"), boot::kernel()).unwrap();
    let initramfs = boot::cpio("init", &boot::elf(writing_init()));
    fs::write(place("initramfs"), initramfs).unwrap();
    let mut last = Vec::new();
    for round in 0..=MOVES {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
        if round == 0 {
            command.arg("run").arg(format!("--cpus={VCPUS}"));
            command.arg(format!("--memory-mib={}", RAM >> 20));
        } else {
            command.arg("restore").arg(place(&format!("saved-{round}")));
        }
        command.arg("--kernel").arg(place("kernel"));
        command.arg("--initramfs").arg(place("initramfs"));
        command.arg("--cmdline").arg(COMMAND_LINE);
        command.arg("--disk").arg(&path).arg("--api").arg(&socket);
        let errors = place("errors");
        command.stderr(File::create(&errors).unwrap());
        let mut process = Vmm(command.stdout(Stdio::piped()).spawn().unwrap());
        let output = Output::default();
        let mut serial = process.0.stdout.take().unwrap();
        let mut to = output.clone();
        let reader = thread::spawn(move || std::io::copy(&mut serial, &mut to));
        let messages = || fs::read_to_string(&errors).unwrap();
        wait_for_all_cpus(&output, 0, messages);
        // Later than the letters that were only in the serial port.
        let from = output.0.lock().unwrap().len();
        wait_for_all_cpus(&output, from, messages);

        let saved = place(&format!("saved-{}", round + 1));
        let mut save = Command::new(env!("CARGO_BIN_EXE_tivisor"));
        save.arg("save").arg("--api").arg(&socket).arg(&saved);
        // A slow host is no reason to fail.
        save.args(["--terminate", "--timeout-seconds=600"]);
        let result = save.output().unwrap();
        let text_of_save = String::from_utf8(result.stderr).unwrap();
        assert_eq!(result.status.code(), Some(0), "{text_of_save}");
        assert_eq!(process.0.wait().unwrap().code(), Some(0), "{}", messages());
        reader.join().unwrap().unwrap();
        let text = text(&output, 0);
        assert_no_problems(&text);
        // It is the same guest from the start to the end.
        assert_eq!(text.contains("Linux version"), round == 0, "{text}");
        let now = check_disk(&path);
        if round > 0 {
            assert!(now.iter().zip(&last).all(|(now, last)| now > last));
            fs::remove_dir_all(place(&format!("saved-{round}"))).unwrap();
        }
        last = now;
    }
}

/// The place of the files for [`linux_writes_with_restrictions`].
const DIRECTORY: &str = "TIVISOR_TEST_RESTORE_DISK_DIRECTORY";

/// The restrictions of a VM with a disk that is restored allow everything that such a VM does.
/// One system call too few would end the process.
#[test]
fn linux_writes_with_restrictions_in_another_process() {
    let directory = Directory::new_in(Path::new(env!("CARGO_TARGET_TMPDIR")));
    let path = directory.0.join("disk");
    fs::write(&path, vec![0; SIZE]).unwrap();
    let create = |name| File::create_new(directory.0.join(name)).unwrap();
    let files = Files {
        state: create("state"),
        ram: create("ram"),
        directory: None,
    };
    let output = Output::default();
    let machine = Machine::new(Host::open().unwrap(), config(open(&path), &output)).unwrap();
    run_and_save(machine, &output, Some(&files));

    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args([
        "--exact",
        "linux_writes_with_restrictions",
        "--ignored",
        "--nocapture",
    ]);
    command.env(DIRECTORY, &directory.0);
    let output = command.output().unwrap();
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let (out, err) = (text(&output.stdout), text(&output.stderr));
    assert!(output.status.success(), "{}\n{out}\n{err}", output.status);
    assert!(out.contains("the VM has ended"), "{out}\n{err}");
}

/// Linux continues, is saved again, continues, is reset, and ends. The threads of the VM have the
/// restrictions. The one that writes the saved data does not.
#[test]
#[ignore = "only for another test"]
fn linux_writes_with_restrictions() {
    let Some(directory) = std::env::var_os(DIRECTORY) else {
        return;
    };
    let directory = Path::new(&directory);
    let path = directory.join("disk");
    let open_file = |name| File::open(directory.join(name)).unwrap();
    let files = Files {
        state: open_file("state"),
        ram: open_file("ram"),
        directory: None,
    };
    let output = Output::default();
    let config = config(open(&path), &output);
    let (sender, handle) = mpsc::channel();
    // The machine creates all its threads from here.
    let running = thread::spawn(move || {
        let uses = Uses {
            disks: true,
            restore: true,
            ..Uses::default()
        };
        let isolation = Isolation::begin(&uses).unwrap();
        let mut host = Host::open().unwrap();
        isolation.restrict(&mut host).unwrap();
        let error = File::open("/dev/null").unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EACCES));
        let mut machine = restore_on(host, config, &files).unwrap();
        sender.send(machine.handle()).unwrap();
        let result = machine.run();
        machine.wait_until_unused(TIMEOUT).unwrap();
        result
    });
    let handle = handle.recv_timeout(TIMEOUT).unwrap();
    let len = || output.0.lock().unwrap().len();
    let all_cpus_run = |from| {
        wait_for_all_cpus(&output, from, || format!("{:?}", handle.result()));
    };
    all_cpus_run(0);
    let files = Files::in_memory();
    let files = SaveFiles {
        state: &files.state,
        ram: &files.ram,
    };
    handle.save(&files, TIMEOUT, &|| false).unwrap();
    check_disk(&path);
    let from = len();
    handle.resume(TIMEOUT).unwrap();
    all_cpus_run(from);
    let is_new = |from| text(&output, from).contains("Linux version");
    assert!(!is_new(0));

    let from = len();
    assert_eq!(handle.reset(), Ok(1));
    // Something of the last VM can come first.
    let start = Instant::now();
    while !is_new(from) {
        assert!(start.elapsed() < TIMEOUT, "Linux does not start again");
        thread::sleep(Duration::from_millis(1));
    }
    let from = len();
    all_cpus_run(from);
    assert!(handle.end());
    assert_eq!(wait::join(running, TIMEOUT).unwrap(), End::Requested);
    assert_no_problems(&text(&output, 0));
    println!("the VM has ended");
}

/// Whoever continues with the disk makes the saved data useless for it. Linux has only written for a
/// moment here.
#[test]
fn a_disk_that_linux_has_used_after_the_save_is_refused() {
    let directory = Directory::new_in(Path::new(env!("CARGO_TARGET_TMPDIR")));
    let [path, copy] = ["disk", "copy"].map(|name| directory.0.join(name));
    fs::write(&path, vec![0; SIZE]).unwrap();
    let files = Files::in_memory();
    let output = Output::default();
    let machine = Machine::new(Host::open().unwrap(), config(open(&path), &output)).unwrap();
    run_and_save(machine, &output, Some(&files));
    fs::copy(&path, &copy).unwrap();
    // The saved VM itself goes on.
    let output = Output::default();
    let machine = restore(config(open(&path), &output), &files).unwrap();
    run_and_save(machine, &output, None);

    let used = fs::read(&path).unwrap();
    assert!(used != fs::read(&copy).unwrap(), "Linux has not written");
    let output = Output::default();
    let mut machine = restore(config(open(&path), &output), &files).unwrap();
    let error = machine.run().unwrap_err();
    assert!(
        matches!(
            error,
            MachineError::NotRestored(VmNotRestored::Pci(PciNotRestored::Device {
                slot: PCI_SLOT,
                error: DeviceNotRestored::OtherContent { .. },
            }))
        ),
        "{error}"
    );
    assert!(fs::read(&path).unwrap() == used, "the disk has changed");
    // The data are still good for the disk as it was.
    let machine = restore(config(open(&copy), &output), &files).unwrap();
    run_and_save(machine, &output, None);
    assert_no_problems(&text(&output, 0));
}

/// The error of a whole restore names the slot and both sizes.
#[test]
fn a_disk_with_another_size_is_refused() {
    let directory = Directory::new_in(Path::new(env!("CARGO_TARGET_TMPDIR")));
    let path = directory.0.join("disk");
    fs::write(&path, vec![0; SIZE]).unwrap();
    let files = Files::in_memory();
    let output = Output::default();
    let machine = Machine::new(Host::open().unwrap(), config(open(&path), &output)).unwrap();
    run_and_save(machine, &output, Some(&files));
    let state = SavedState::read_from_file(&files.state).unwrap();
    let devices = state.contents.configuration.devices.iter();
    let kinds: Vec<_> = devices.map(|device| device.kind).collect();
    assert_eq!(kinds, [DeviceKind::VirtioRng, DeviceKind::VirtioDisk]);

    let content = fs::read(&path).unwrap();
    for size in [SIZE + 512, SIZE - 512] {
        let file = File::options().write(true).open(&path).unwrap();
        file.set_len(size as u64).unwrap();
        let output = Output::default();
        let error = restore(config(open(&path), &output), &files).unwrap_err();
        let text = error.to_string();
        let expected = format!(
            "the size of the disk differs: it was {SIZE} bytes when the VM was saved, and is \
             {size} bytes now"
        );
        assert!(
            text.contains(&expected) && text.contains("slot 2"),
            "{text}"
        );
        let MachineError::NotRestored(VmNotRestored::Pci(PciNotRestored::Device {
            slot: PCI_SLOT,
            ..
        })) = error
        else {
            panic!("{error:?}");
        };
        let common = SIZE.min(size);
        assert_eq!(fs::read(&path).unwrap()[..common], content[..common]);
    }
}
