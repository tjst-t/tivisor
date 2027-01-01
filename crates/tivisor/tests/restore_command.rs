//! The command `tivisor restore`, as a process. The library saves the VMs.

use std::ffi::OsString;
use std::fs::{self, File, FileType, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use tivisor::address_map::AddressMap;
use tivisor::api::client::{self, ConsoleConnection, Format, Identity, Operation};
use tivisor::clock::{ClockError, ClockState};
use tivisor::firmware::Firmware;
use tivisor::host::Host;
use tivisor::linux::Kernel;
use tivisor::machine::{BootSource, Config, End, Machine};
use tivisor::pci::PciSlot;
use tivisor::save::SaveFiles;
use tivisor::saved::{DeviceKind, DeviceSlot, FirmwareState, SavedState};
use tivisor::serial::SerialInput;
use tivisor::topology::Topology;
use tivisor::virtio::{Disk, DiskOptions, VirtioPci};
use tivisor::vm::{HugePageSize, RamAllocation, VmBuilder};

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/directory.rs"]
mod directory;
#[path = "common/only_descriptors.rs"]
mod only_descriptors;
#[path = "common/pass.rs"]
mod pass;
#[path = "common/refuse.rs"]
mod refuse;
#[path = "common/stuck.rs"]
mod stuck;
#[path = "common/uefi.rs"]
mod uefi;
#[path = "common/unlocked.rs"]
mod unlocked;
use directory::Directory;
use refuse::refuse;
use unlocked::{can_lock, wait_until_unlocked};

/// Only for something that has gone wrong, also on a busy host.
const TIMEOUT: Duration = Duration::from_secs(600);

const RAM: u64 = 64 << 20;
/// Firmware needs at least this much.
const FIRMWARE_RAM: u64 = 256 << 20;
const DISK: usize = 8192;
const NOTHING_CHANGED: &str = "tivisor: this attempt has not run the guest, and has changed \
                               nothing in the saved data and on the disks\n";
const DO_NOT_REPEAT: &str = "do not restore the same saved data again";

// Prints "ready." and sends back every byte, with a letter that counts them: `A` after the first one.
// So the output tells whether the guest continues or begins again. Ctrl+D turns the power off, Ctrl+R
// restarts the VM, and Ctrl+X ends the guest with an error.
machine_code!(
    echo,
    "mov esp, 0x1fff000",
    "mov ebx, 0x41",
    "mov edx, 0x3fa",
    "mov al, 1",
    "out dx, al",
    "lea rsi, [rip + 6f]",
    "mov edx, 0x3f8",
    "mov ecx, 7",
    "rep outsb",
    "1: mov edx, 0x3fd",
    "in al, dx",
    "test al, 1",
    "jnz 2f",
    "pause",
    "jmp 1b",
    "2: mov edx, 0x3f8",
    "in al, dx",
    "cmp al, 4",
    "je 3f",
    "cmp al, 18",
    "je 4f",
    "cmp al, 24",
    "je 5f",
    "out dx, al",
    "mov al, bl",
    "out dx, al",
    "inc ebx",
    "jmp 1b",
    "3: mov edx, 0x605",
    "mov al, 0x20",
    "out dx, al",
    "7: hlt",
    "jmp 7b",
    "4: mov al, 0xfe",
    "out 0x64, al",
    "jmp 7b",
    "5: mov eax, 0xd0000000", // there is no RAM
    "jmp rax",
    "6: .ascii \"ready.\\n\"",
);
// The same as an image of firmware, in real mode. It has no error that ends the guest.
machine_code!(
    echo_firmware,
    ".code16",
    "cli",
    "mov bl, 0x41",
    "mov dx, 0x3fa",
    "mov al, 1",
    "out dx, al",
    "mov dx, 0x3f8",
    ".byte 0xbe", // `mov si`, which the assembler does not take with an address like this one
    ".word 0xf000 + (6f - tivisor_test_echo_firmware_start)",
    "mov cx, 7",
    "8: mov al, cs:[si]",
    "out dx, al",
    "inc si",
    "loop 8b",
    "1: mov dx, 0x3fd",
    "in al, dx",
    "test al, 1",
    "jnz 2f",
    "pause",
    "jmp 1b",
    "2: mov dx, 0x3f8",
    "in al, dx",
    "cmp al, 4",
    "je 3f",
    "cmp al, 18",
    "je 4f",
    "out dx, al",
    "mov al, bl",
    "out dx, al",
    "inc bl",
    "jmp 1b",
    "3: mov dx, 0x605",
    "mov al, 0x20",
    "out dx, al",
    "7: hlt",
    "jmp 7b",
    "4: mov al, 0xfe",
    "out 0x64, al",
    "jmp 7b",
    "6: .ascii \"ready.\\n\"",
);
const POWER_OFF: &[u8] = b"\x04";
const RESTART: &[u8] = b"\x12";
const FAIL: &[u8] = b"\x18";

#[track_caller]
fn wait_until(what: &str, mut is_true: impl FnMut() -> bool) {
    let start = Instant::now();
    while !is_true() {
        assert!(start.elapsed() < TIMEOUT, "not true in time: {what}");
        thread::sleep(Duration::from_millis(1));
    }
}

#[derive(Clone, Default)]
struct Bytes(Arc<Mutex<Vec<u8>>>);

impl Write for Bytes {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Bytes {
    fn collect(&self, mut from: impl Read + Send + 'static) -> thread::JoinHandle<()> {
        let mut bytes = self.clone();
        thread::spawn(move || {
            let _ = std::io::copy(&mut from, &mut bytes);
        })
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }

    #[track_caller]
    fn wait_for(&self, text: &str) {
        let start = Instant::now();
        while !self.text().contains(text) {
            assert!(start.elapsed() < TIMEOUT, "{text:?}: {:?}", self.text());
            thread::sleep(Duration::from_millis(1));
        }
    }
}

fn open_disk(path: &Path, read_only: bool, discard: bool) -> Disk {
    let mut options = OpenOptions::new();
    options.read(true).write(!read_only);
    let file = options.custom_flags(libc::O_DIRECT).open(path).unwrap();
    let options = DiskOptions {
        read_only,
        discard: discard && !read_only,
        ..DiskOptions::default()
    };
    Disk::new(file.into(), options).unwrap()
}

/// The options of `--disk-with`, with a comma after each.
fn disk_with(options: &str, path: &Path) -> OsString {
    let mut value = OsString::from(format!("--disk-with={options}file="));
    value.push(path);
    value
}

type Content = (FileType, u64, SystemTime, Vec<u8>);

/// The files of a saved guest, which has sent one byte back.
struct Saved {
    directory: Directory,
    /// Each with whether it is read-only.
    disks: Vec<(PathBuf, bool)>,
    /// Whether the guest was started as firmware, and not as a kernel.
    has_firmware: bool,
    /// Whether the guest can give back space of the disks that it can write.
    discard: bool,
    /// The bytes of RAM, and how they were allocated for the save.
    ram: (u64, RamAllocation),
}

impl Saved {
    /// `disks` tells for each disk whether it is read-only.
    fn new(disks: &[bool]) -> Self {
        Self::with_start(disks, false, false)
    }

    /// The only copy of its firmware is in the saved data.
    fn with_firmware(disks: &[bool]) -> Self {
        Self::with_start(disks, true, false)
    }

    fn with_start(disks: &[bool], has_firmware: bool, discard: bool) -> Self {
        let ram = if has_firmware { FIRMWARE_RAM } else { RAM };
        let allocation = RamAllocation::default();
        Self::with_ram(disks, has_firmware, discard, (ram, allocation))
    }

    fn with_ram(
        disks: &[bool],
        has_firmware: bool,
        discard: bool,
        ram: (u64, RamAllocation),
    ) -> Self {
        // The directory for temporary files can be on a file system without direct I/O.
        let directory = Directory::new_in(Path::new(env!("CARGO_TARGET_TMPDIR")));
        let disks = disks.iter().enumerate().map(|(i, read_only)| {
            let path = directory.0.join(format!("disk{i}"));
            fs::write(&path, vec![i as u8; DISK]).unwrap();
            (path, *read_only)
        });
        let saved = Self {
            disks: disks.collect(),
            directory,
            has_firmware,
            discard,
            ram,
        };
        fs::write(saved.kernel(), boot::bzimage(echo())).unwrap();
        fs::create_dir(saved.path()).unwrap();
        saved.save();
        saved
    }

    fn save(&self) {
        let boot = if self.has_firmware {
            BootSource::Firmware(Firmware {
                image: uefi::image_with(echo_firmware()).into(),
                boot_order: (2..).take(self.disks.len()).map(PciSlot::from).collect(),
                variables: None,
                info: [].into(),
            })
        } else {
            BootSource::Kernel(Kernel::new(boot::bzimage(echo())))
        };
        let (ram, allocation) = self.ram;
        let mut config = Config::new(Topology::one_package(2), ram, boot, Duration::ZERO);
        let (output, input) = (Bytes::default(), SerialInput::new());
        config.serial = Box::new(output.clone());
        config.serial_input = input.clone();
        config.ram_allocation = allocation;
        let disks = self.disks.iter();
        let disks = disks.map(|(path, ro)| open_disk(path, *ro, self.discard));
        let disks: Vec<_> = disks.collect();
        config.add_devices = Box::new(move |vm, root, _| {
            // The places are those of `tivisor run`.
            root.add(1, VirtioPci::rng(vm)?)?;
            for (slot, disk) in (2..).zip(&disks) {
                root.add(slot, VirtioPci::disk(vm, disk)?)?;
            }
            Ok(())
        });
        let mut machine = Machine::new(Host::open().unwrap(), config).unwrap();
        let handle = machine.handle();
        let running = thread::spawn(move || {
            let end = machine.run().unwrap();
            // The files can be used again only after that.
            machine.wait_until_unused(TIMEOUT).unwrap();
            end
        });
        output.wait_for("ready.\n");
        wait_until("the guest takes the byte", || input.send(b"a") == 1);
        output.wait_for("aA");
        let create = |name| File::create(self.path().join(name)).unwrap();
        let (state, ram) = (create("state"), create("ram"));
        let files = SaveFiles {
            state: &state,
            ram: &ram,
        };
        handle.save(&files, TIMEOUT, &|| false).unwrap();
        assert!(handle.end());
        assert_eq!(running.join().unwrap(), End::Requested);
    }

    fn path(&self) -> PathBuf {
        self.directory.0.join("saved")
    }

    fn kernel(&self) -> PathBuf {
        self.directory.0.join("kernel")
    }

    fn state(&self) -> SavedState {
        let file = File::open(self.path().join("state")).unwrap();
        SavedState::read_from_file(&file).unwrap()
    }

    /// Changes the state in its file.
    fn change(&self, change: impl FnOnce(&mut SavedState)) {
        let mut state = self.state();
        change(&mut state);
        fs::write(self.path().join("state"), state.to_bytes().unwrap()).unwrap();
    }

    fn change_clocks(&self, change: impl FnOnce(&mut ClockState)) {
        self.change(|state| change(&mut state.contents.clocks));
    }

    /// `tivisor restore` with the right arguments.
    fn command(&self) -> Command {
        let mut command = self.command_without_disks();
        for (path, read_only) in &self.disks {
            command.arg(disk_with(
                match (read_only, self.discard) {
                    (true, _) => "read-only,",
                    (false, false) => "",
                    (false, true) => "discard,",
                },
                path,
            ));
        }
        command
    }

    fn command_without_disks(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
        command.arg("restore").arg(self.path());
        if !self.has_firmware {
            command.arg("--kernel").arg(self.kernel());
        }
        command
    }

    fn restore(&self, arguments: &[&str]) -> Restored {
        Restored::start(self, self.command().args(arguments))
    }

    /// Fails if this does not end with an error that leaves everything as it was. Returns the
    /// messages.
    #[track_caller]
    fn is_refused(&self, command: &mut Command, message: &str) -> String {
        let before = self.content();
        command.stdin(Stdio::null());
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut process = Guard(command.spawn().unwrap());
        let (output, errors) = (Bytes::default(), Bytes::default());
        let readers = [
            output.collect(process.0.stdout.take().unwrap()),
            errors.collect(process.0.stderr.take().unwrap()),
        ];
        wait_until("the end", || {
            // The guest would never end.
            let errors = errors.text();
            let is_restored = errors.contains("restored the saved VM ");
            assert!(!is_restored, "{message}: {errors}");
            process.0.try_wait().unwrap().is_some()
        });
        let _ = readers.map(|reader| reader.join().unwrap());
        let errors = errors.text();
        let code = process.0.wait().unwrap().code();
        assert_eq!(code, Some(1), "{message}: {errors}");
        assert_eq!(output.text(), "", "{message}");
        assert!(errors.contains("tivisor: error: cannot restore the VM: "));
        assert!(errors.contains(message), "{message}: {errors}");
        assert!(errors.ends_with(NOTHING_CHANGED), "{message}: {errors}");
        // The beginning of the error is not there twice.
        assert_eq!(
            errors.matches("cannot restore the VM").count(),
            1,
            "{errors}"
        );
        assert!(self.content() == before, "{message}");
        errors
    }

    /// `tivisor saved show`: the exit code, the output and the messages. The process has no access to
    /// KVM or a tap, and cannot lock or write a file. It ends at once in any case.
    fn show(&self) -> (Option<i32>, String, String) {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
        command.args(["saved", "show"]).arg(self.path());
        for call in [
            libc::SYS_ioctl,
            libc::SYS_flock,
            libc::SYS_pwrite64,
            libc::SYS_ftruncate,
        ] {
            refuse(&mut command, call, None);
        }
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let before = self.content();
        let mut process = Guard(command.spawn().unwrap());
        wait_until("the command ends", || {
            process.0.try_wait().unwrap().is_some()
        });
        assert!(self.content() == before);
        let (mut output, mut errors) = (String::new(), String::new());
        let (stdout, stderr) = (process.0.stdout.take(), process.0.stderr.take());
        stdout.unwrap().read_to_string(&mut output).unwrap();
        stderr.unwrap().read_to_string(&mut errors).unwrap();
        (process.0.wait().unwrap().code(), output, errors)
    }

    #[track_caller]
    fn is_not_shown(&self, message: &str) {
        let (code, output, errors) = self.show();
        assert_eq!((code, &*output), (Some(1), ""), "{message}: {errors}");
        assert!(
            errors.starts_with("tivisor: error: cannot ")
                || errors.starts_with("tivisor: error: the file "),
            "{errors}"
        );
        assert!(errors.contains(message), "{message}: {errors}");
    }

    /// The disks and the saved data: what kind of file each is, its size, when it was changed, and
    /// what is in it. Some of the files are missing, no files, or too large to read.
    fn content(&self) -> Vec<Option<Content>> {
        let saved = ["state", "ram"].map(|name| self.path().join(name));
        let disks = self.disks.iter().map(|(path, _)| path);
        let content = |path: &PathBuf| {
            let file = path.symlink_metadata().ok()?;
            let is_readable = file.is_file() && file.len() <= 2 * FIRMWARE_RAM;
            let data = is_readable.then(|| fs::read(path).unwrap());
            let changed = file.modified().unwrap();
            Some((
                file.file_type(),
                file.len(),
                changed,
                data.unwrap_or_default(),
            ))
        };
        disks.chain(&saved).map(content).collect()
    }
}

/// A process with a VM, which is killed if the test fails.
struct Restored {
    process: Child,
    output: Bytes,
    errors: Bytes,
    readers: Vec<thread::JoinHandle<()>>,
    socket: PathBuf,
    _directory: Directory,
}

impl Restored {
    /// Adds a socket to the arguments, and waits until the guest runs.
    fn start(saved: &Saved, command: &mut Command) -> Self {
        let directory = Directory::for_sockets();
        let socket = directory.0.join("api");
        let command = command.arg("--api").arg(&socket);
        Self::start_with_socket(saved, command, directory, socket)
    }

    /// The same if the arguments have the socket already, which is in the directory.
    fn start_with_socket(
        saved: &Saved,
        command: &mut Command,
        directory: Directory,
        socket: PathBuf,
    ) -> Self {
        command.stdin(Stdio::null());
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut process = command.spawn().unwrap();
        let (output, errors) = (Bytes::default(), Bytes::default());
        let readers = vec![
            output.collect(process.stdout.take().unwrap()),
            errors.collect(process.stderr.take().unwrap()),
        ];
        let mut restored = Self {
            process,
            output,
            errors,
            readers,
            socket,
            _directory: directory,
        };
        wait_until("the VM runs", || {
            let ended = restored.process.try_wait().unwrap();
            assert!(ended.is_none(), "{ended:?}: {}", restored.errors.text());
            restored.errors.text().contains("restored the saved VM ")
        });
        assert!(saved.path().is_dir());
        restored
    }

    /// Waits for the start of the guest, which follows the message that `start` waits for.
    fn status(&self) -> String {
        let start = Instant::now();
        loop {
            let status = client::status(&self.socket, Format::Text);
            match status {
                Ok(status) if !status.contains("State:          prepared\n") => return status,
                status => assert!(start.elapsed() < TIMEOUT, "{status:?}"),
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn console(&self) -> Console {
        let start = Instant::now();
        loop {
            match client::open_console(&self.socket, None, 0, true) {
                Ok(connection) => return Console::new(connection),
                Err(e) => assert!(start.elapsed() < TIMEOUT, "{e:?}"),
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Returns the exit code, the output of the guest, and the messages.
    fn wait(mut self) -> (Option<i32>, String, String) {
        wait_until("the end", || self.process.try_wait().unwrap().is_some());
        for reader in self.readers.drain(..) {
            reader.join().unwrap();
        }
        let code = self.process.wait().unwrap().code();
        assert!(!self.socket.exists());
        (code, self.output.text(), self.errors.text())
    }

    /// Lets the guest turn its power off, and returns the messages.
    fn turn_off(self) -> String {
        self.console().send(POWER_OFF);
        let (code, _, errors) = self.wait();
        assert_eq!(code, Some(0), "{errors}");
        errors
    }
}

impl Drop for Restored {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

struct Console {
    stream: UnixStream,
    output: Bytes,
}

impl Console {
    fn new(connection: ConsoleConnection) -> Self {
        let mut output = Bytes::default();
        output.write_all(&connection.received).unwrap();
        connection.stream.set_nonblocking(false).unwrap();
        connection.stream.set_read_timeout(None).unwrap();
        connection.stream.set_write_timeout(None).unwrap();
        output.collect(connection.stream.try_clone().unwrap());
        Self {
            stream: connection.stream,
            output,
        }
    }

    fn send(&self, bytes: &[u8]) {
        (&self.stream).write_all(bytes).unwrap();
    }
}

fn operate(socket: &Path, operation: Operation) {
    let identity = Identity::new(socket, None, None).unwrap();
    client::operate(socket, operation, &identity).unwrap();
}

/// The guest continues in another process, with disks, the API and its console, and with the usual
/// isolation. One system call too few would end the process.
#[test]
fn a_saved_guest_continues_with_everything() {
    let saved = Saved::new(&[false, true]);
    let restored = saved.restore(&[]);
    let status = restored.status();
    for expected in [
        "State:          running\n",
        "RAM:            64 MiB\n",
        "vCPUs:          2\n",
        "rng/rng0 (slot 1)",
        "disks/disk0 (slot 2)",
        "disks/disk1 (slot 3)",
        "Isolation:      on, seccomp: all",
    ] {
        assert!(status.contains(expected), "{expected}: {status}");
    }
    // This attempt has changed nothing, but that does not make the data useful again.
    saved.is_refused(&mut saved.command(), "somebody else uses it");
    let console = restored.console();
    console.send(b"b");
    console.output.wait_for("bB");
    operate(&restored.socket, Operation::Pause);
    console.send(b"c");
    operate(&restored.socket, Operation::Resume);
    console.output.wait_for("cC");
    // From here on, the guest is a new one.
    console.send(RESTART);
    console.output.wait_for("ready.\n");
    console.send(b"d");
    console.output.wait_for("dA");
    operate(&restored.socket, Operation::Reset);
    wait_until("another start", || {
        console.output.text().matches("ready.\n").count() == 2
    });
    console.send(b"e");
    console.output.wait_for("eA");
    console.send(POWER_OFF);
    let (code, output, errors) = restored.wait();
    assert_eq!(code, Some(0), "{errors}");
    assert_eq!(output, "bBcCready.\ndAready.\neA");
    for expected in [
        "its VM Generation ID is ",
        "advanced by 0.000 s; its TSC has ",
        "tivisor: the guest restarts the VM\n",
    ] {
        assert!(errors.contains(expected), "{expected}: {errors}");
    }
    let stopped = number_before(&errors, " s before the save");
    assert!((0.0..600.0).contains(&stopped), "{errors}");
    assert!(!errors.contains(DO_NOT_REPEAT), "{errors}");
}

/// Lets one test after the other use the pages of the host, or says that nothing is tested.
fn pages_for_tests() -> Option<MutexGuard<'static, ()>> {
    static LOCK: Mutex<()> = Mutex::new(());
    if std::env::var_os("TIVISOR_HUGE_PAGES").is_none() {
        println!("NOT TESTED, because TIVISOR_HUGE_PAGES is not set");
        return None;
    }
    Some(LOCK.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Takes pages of 2 MiB from the host until only `left` of them are free. They come back when the
/// mapping is gone.
struct TakenPages(*mut libc::c_void, usize);

impl TakenPages {
    fn all_but(left: usize) -> Self {
        let directory = Path::new("/sys/kernel/mm/hugepages/hugepages-2048kB");
        let number = |name| -> usize {
            let text = fs::read_to_string(directory.join(name)).unwrap();
            text.trim().parse().unwrap()
        };
        let free = number("free_hugepages") - number("resv_hugepages");
        let length = (free - left) << 21;
        // SAFETY: a new mapping at an address that the kernel chooses changes no other memory.
        let start = unsafe {
            let access = libc::PROT_READ | libc::PROT_WRITE;
            let flags =
                libc::MAP_SHARED | libc::MAP_ANONYMOUS | libc::MAP_HUGETLB | libc::MAP_HUGE_2MB;
            libc::mmap(std::ptr::null_mut(), length, access, flags, -1, 0)
        };
        assert_ne!(
            start,
            libc::MAP_FAILED,
            "{}",
            std::io::Error::last_os_error()
        );
        Self(start, length)
    }
}

impl Drop for TakenPages {
    fn drop(&mut self) {
        // SAFETY: the mapping belongs to this value, and nobody has used it.
        unsafe { libc::munmap(self.0, self.1) };
    }
}

#[test]
fn a_restore_needs_enough_reserved_pages() {
    let Some(_pages) = pages_for_tests() else {
        return;
    };
    let ram = 64 << 20;
    let saved = Saved::with_ram(&[], false, false, (ram, RamAllocation::OnDemand));
    let taken = TakenPages::all_but(31);
    let pages = ["--memory-allocation", "hugetlb-2m"];
    let mut command = saved.command();
    let errors = saved.is_refused(
        command.args(pages),
        "the host has available in reserved pages of 2 MiB only 62 MiB",
    );
    assert!(errors.contains("can reserve more pages"), "{errors}");
    // The limit of the user is not a promise.
    let mut command = saved.command();
    command.args(pages).arg("--max-memory-mib=64");
    let errors = saved.is_refused(&mut command, "did not reserve 32 pages of 2 MiB");
    assert!(errors.contains("can reserve more pages"), "{errors}");
    drop(taken);
    let _taken = TakenPages::all_but(32);
    let restored = saved.restore(&pages);
    let console = restored.console();
    console.send(POWER_OFF);
    let (code, _, errors) = restored.wait();
    assert_eq!(code, Some(0), "{errors}");
}

/// The saved data do not depend on the pages of the RAM, so the host of a restore can use others.
#[test]
fn a_guest_continues_in_other_pages() {
    let Some(_pages) = pages_for_tests() else {
        return;
    };
    let two_mib = RamAllocation::Reserved(HugePageSize::TwoMib);
    let one_gib = RamAllocation::Reserved(HugePageSize::OneGib);
    for (has_firmware, allocation) in [
        (false, RamAllocation::OnDemand),
        (false, two_mib),
        (false, one_gib),
        (true, two_mib),
    ] {
        let saved = Saved::with_ram(&[], has_firmware, false, (1 << 30, allocation));
        for name in ["on-demand", "prepared", "hugetlb-2m", "hugetlb-1g"] {
            println!("{has_firmware}, {allocation:?}, {name}");
            let restored = saved.restore(&["--memory-allocation", name]);
            let console = restored.console();
            console.send(b"b");
            console.output.wait_for("bB");
            console.send(RESTART);
            console.output.wait_for("ready.\n");
            console.send(b"d");
            console.output.wait_for("dA");
            console.send(POWER_OFF);
            let (code, output, errors) = restored.wait();
            assert_eq!((code, &*output), (Some(0), "bBready.\ndA"), "{errors}");
        }
    }
}

/// The VM has everything that is necessary after a reset, although the process cannot open files then.
#[test]
fn the_directory_is_not_used_after_the_start() {
    let saved = Saved::new(&[]);
    let restored = saved.restore(&["--memory-allocation=prepared"]);
    fs::remove_dir_all(saved.path()).unwrap();
    fs::remove_file(saved.kernel()).unwrap();
    let console = restored.console();
    console.send(b"b");
    console.output.wait_for("bB");
    console.send(RESTART);
    console.output.wait_for("ready.\n");
    restored.turn_off();
}

/// After that, the disks can have changed.
#[test]
fn a_restored_vm_that_fails_must_not_be_restored_again() {
    let saved = Saved::new(&[]);
    let restored = saved.restore(&["--isolation=off"]);
    restored.console().send(FAIL);
    let (code, _, errors) = restored.wait();
    assert_eq!(code, Some(3), "{errors}");
    assert!(
        errors.contains("error: the VM cannot continue: "),
        "{errors}"
    );
    assert!(errors.contains(DO_NOT_REPEAT), "{errors}");
    assert!(!errors.contains("has changed nothing"), "{errors}");
    assert!(errors.contains("warning: --isolation off"), "{errors}");
}

/// The ID can be compared before anything uses the files.
#[test]
fn saved_data_can_be_shown_without_a_restore() {
    for (saved, start, ram) in [
        (Saved::new(&[false]), "kernel", "64"),
        (Saved::with_firmware(&[]), "uefi", "256"),
    ] {
        saved.change(|state| state.contents.clocks.real_time = 951_868_799_999_999_999);
        let id = saved.state().id;
        let expected = format!(
            "Saved VM:       {id}\n\
             Saved at:       2000-02-29T23:59:59Z\n\
             Saved by:       {}\n\
             Start:          {start}\n\
             RAM:            {ram} MiB\n\
             Files:          belong together (the content of the RAM was not checked)\n",
            concat!("tivisor ", env!("CARGO_PKG_VERSION")),
        );
        for _ in 0..2 {
            assert_eq!(saved.show(), (Some(0), expected.clone(), String::new()));
        }
        // It is the one that a restore shows.
        let restored = saved.restore(&[]);
        restored
            .errors
            .wait_for(&format!("restored the saved VM {id}"));
        restored.turn_off();
    }
}

/// The files can come from an attacker, so the process that reads them has restrictions, and other
/// processes of the user get nothing through it.
#[test]
fn the_process_that_shows_saved_data_has_restrictions() {
    use std::os::unix::fs::MetadataExt;
    let saved = Saved::new(&[]);
    // It waits at its last step, because its output is full.
    let (mut reader, mut writer) = std::io::pipe().unwrap();
    // SAFETY: the call has no memory operand.
    let size = unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_SETPIPE_SZ, 4096) };
    let full = vec![b' '; usize::try_from(size).unwrap()];
    writer.write_all(&full).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
    command.args(["saved", "show"]).arg(saved.path());
    command.stdout(writer);
    let mut process = Guard(command.spawn().unwrap());
    // It has the other end of the pipe.
    drop(command);
    // Every process can have some already, for example in a container.
    let filters = |place: &Path| -> u32 {
        let status = fs::read_to_string(place.join("status")).unwrap();
        let count = status
            .lines()
            .find_map(|l| l.strip_prefix("Seccomp_filters:"));
        count.unwrap().trim().parse().unwrap()
    };
    let inherited = filters(Path::new("/proc/thread-self"));
    let place = PathBuf::from(format!("/proc/{}", process.0.id()));
    wait_until("the process has a filter", || {
        assert_eq!(process.0.try_wait().unwrap(), None);
        filters(&place) == inherited + 1
    });
    let status = fs::read_to_string(place.join("status")).unwrap();
    assert!(status.contains("NoNewPrivs:\t1\n"), "{status}");
    // The files of a process that nobody else can use belong to root.
    assert_eq!(fs::metadata(place.join("fd")).unwrap().uid(), 0);
    let mut output = String::new();
    reader.read_to_string(&mut output).unwrap();
    assert!(output.contains("Saved VM:"), "{output}");
    assert!(process.0.wait().unwrap().success());
}

/// The number of each system call of a program, and its first argument.
fn system_calls(command: &mut Command) -> Vec<(i64, u64)> {
    const STOP: i32 = libc::SIGTRAP | 0x80;
    // SAFETY: only `ptrace` is called, which has no memory operand here.
    unsafe {
        command.pre_exec(|| match libc::ptrace(libc::PTRACE_TRACEME) {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        });
    }
    // `ptrace` only works in the thread that has started the process.
    let process = Guard(command.spawn().unwrap());
    let id = process.0.id() as i32;
    let wait = || {
        let mut status = 0;
        // SAFETY: the status is a valid integer.
        assert_eq!(unsafe { libc::waitpid(id, &mut status, 0) }, id);
        status
    };
    assert!(
        libc::WIFSTOPPED(wait()),
        "it stops when it starts the program"
    );
    // So that system calls and signals can be told apart, and nothing stays after a failure.
    let options = libc::PTRACE_O_TRACESYSGOOD | libc::PTRACE_O_EXITKILL;
    // SAFETY: the options are no pointer.
    let result = unsafe { libc::ptrace(libc::PTRACE_SETOPTIONS, id, 0, options) };
    assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    let mut calls = Vec::new();
    let mut is_entry = true;
    loop {
        // SAFETY: there is no memory operand.
        let result = unsafe { libc::ptrace(libc::PTRACE_SYSCALL, id, 0, 0) };
        assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
        let status = wait();
        if libc::WIFEXITED(status) {
            assert_eq!(libc::WEXITSTATUS(status), 0);
            return calls;
        }
        assert!(libc::WIFSTOPPED(status), "{status:#x}");
        assert_eq!(libc::WSTOPSIG(status), STOP, "{calls:?}");
        if is_entry {
            // SAFETY: all of its fields are integers.
            let mut registers: libc::user_regs_struct = unsafe { std::mem::zeroed() };
            // SAFETY: the kernel writes this structure.
            let result = unsafe { libc::ptrace(libc::PTRACE_GETREGS, id, 0, &mut registers) };
            assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
            calls.push((registers.orig_rax.cast_signed(), registers.rdi));
        }
        is_entry = !is_entry;
    }
}

/// The files can come from anybody. So all restrictions are there before the first byte of them is read,
/// and nothing is opened after that.
#[test]
fn saved_data_are_only_read_with_all_restrictions() {
    let saved = Saved::new(&[]);
    let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
    command.args(["saved", "show"]).arg(saved.path());
    command.stdout(Stdio::null());
    let calls = system_calls(&mut command);
    let last = |expected: &[i64]| {
        let found = calls.iter().rposition(|(call, _)| expected.contains(call));
        found.unwrap_or_else(|| panic!("none of {expected:?}: {calls:?}"))
    };
    let opened = last(&[libc::SYS_open, libc::SYS_openat, libc::SYS_openat2]);
    let restrictions = [
        last(&[libc::SYS_capset]),
        last(&[libc::SYS_landlock_restrict_self]),
        last(&[libc::SYS_seccomp]),
    ];
    let reads = [libc::SYS_read, libc::SYS_pread64, libc::SYS_mmap];
    let after = &calls[opened..];
    let read = after.iter().position(|(call, _)| reads.contains(call));
    let read = opened + read.expect("the files are read");
    for restriction in restrictions {
        assert!(opened < restriction && restriction < read, "{calls:?}");
    }
}

/// Whatever is wrong with the files, the process ends soon, with a reason and without damage.
#[test]
fn unusable_saved_data_are_refused() {
    type Change = fn(&Path);
    fn cut(path: &Path, by: u64) {
        let file = File::options().write(true).open(path).unwrap();
        file.set_len(file.metadata().unwrap().len() - by).unwrap();
    }
    fn flip(path: &Path, at: usize) {
        let mut data = fs::read(path).unwrap();
        data[at] ^= 1;
        fs::write(path, data).unwrap();
    }
    fn make_pipe(path: &Path) {
        use std::os::unix::ffi::OsStrExt;
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: the name is a valid string.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    }
    fn replace(path: &Path, make: impl FnOnce(&Path)) {
        fs::remove_file(path).unwrap();
        make(path);
    }
    let changes: [(&str, Change, &str); 17] = [
        ("", |p| fs::remove_dir_all(p).unwrap(), "No such file"),
        (
            "",
            |p| {
                fs::remove_dir_all(p).unwrap();
                fs::write(p, b"").unwrap();
            },
            "this is not a directory",
        ),
        (
            "state",
            |p| replace(p, |_| {}),
            "state\" of the saved VM: No such file",
        ),
        (
            "ram",
            |p| replace(p, |_| {}),
            "ram\" of the saved VM: No such file",
        ),
        (
            "state",
            |p| replace(p, |p| symlink("/dev/zero", p).unwrap()),
            "a symbolic link",
        ),
        (
            "ram",
            |p| replace(p, |p| symlink("/dev/zero", p).unwrap()),
            "a symbolic link",
        ),
        (
            "state",
            |p| replace(p, |p| fs::create_dir(p).unwrap()),
            "not a regular file",
        ),
        ("state", |p| replace(p, make_pipe), "not a regular file"),
        ("ram", |p| replace(p, make_pipe), "not a regular file"),
        ("state", |p| fs::write(p, b"").unwrap(), "is not complete"),
        ("state", |p| cut(p, 1), "is not complete"),
        ("state", |p| flip(p, 200), "is damaged"),
        (
            "state",
            |p| fs::write(p, vec![0; 1 << 20]).unwrap(),
            "not a saved state",
        ),
        // Most of it is a hole. All of it would not fit into the memory.
        (
            "state",
            |p| {
                File::options()
                    .write(true)
                    .open(p)
                    .unwrap()
                    .set_len(1 << 42)
                    .unwrap()
            },
            "more data after the saved state",
        ),
        (
            "ram",
            |p| fs::write(p, b"").unwrap(),
            "has 0 bytes instead of",
        ),
        ("ram", |p| cut(p, 4096), "bytes instead of"),
        (
            "ram",
            |p| flip(p, 20),
            "the header of the file with the RAM is damaged",
        ),
    ];
    let saved = Saved::new(&[false]);
    let good = ["state", "ram"].map(|name| fs::read(saved.path().join(name)).unwrap());
    let put_back = || {
        let _ = fs::remove_dir_all(saved.path());
        let _ = fs::remove_file(saved.path());
        fs::create_dir(saved.path()).unwrap();
        for (name, data) in ["state", "ram"].iter().zip(&good) {
            fs::write(saved.path().join(name), data).unwrap();
        }
    };
    for (name, change, message) in changes {
        put_back();
        let path = match name {
            "" => saved.path(),
            name => saved.path().join(name),
        };
        change(&path);
        saved.is_refused(&mut saved.command(), message);
        saved.is_not_shown(message);
    }
    // The two files are good, but not from the same save.
    put_back();
    let other = Saved::new(&[false]);
    fs::copy(other.path().join("ram"), saved.path().join("ram")).unwrap();
    saved.is_refused(&mut saved.command(), "belongs to the saved state");
    saved.is_not_shown("belongs to the saved state");
    saved.is_refused(
        &mut saved.command(),
        "hint: both files have to be from the same save",
    );
    // None of this has changed anything, so the data still work.
    put_back();
    let restored = saved.restore(&[]);
    let console = restored.console();
    console.send(b"b");
    console.output.wait_for("bB");
    restored.turn_off();
}

/// The saved data have the firmware, so the VM needs no other file, also for its restarts.
#[test]
fn a_guest_with_firmware_continues_and_restarts_without_the_image() {
    let mut saved = Saved::with_firmware(&[false, true]);
    let firmware = |saved: &Saved| saved.state().contents.firmware.unwrap();
    let first = firmware(&saved);
    assert_eq!(first.boot_order, [2, 3].map(PciSlot::from));
    // A VM that was restored can be saved again.
    for (byte, letter) in [(b'b', 'B'), (b'c', 'B')] {
        let restored = saved.restore(&[]);
        let console = restored.console();
        console.send(&[byte]);
        console
            .output
            .wait_for(&format!("{}{letter}", byte as char));
        console.send(RESTART);
        console.output.wait_for("ready.\n");
        console.send(b"d");
        console.output.wait_for("dA");
        assert!(restored.status().contains("running"));
        let next = saved.directory.0.join("next");
        let mut save = Command::new(env!("CARGO_BIN_EXE_tivisor"));
        save.arg("save")
            .arg(&next)
            .arg("--api")
            .arg(&restored.socket);
        let output = save.arg("--terminate").output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(restored.wait().0, Some(0));
        fs::remove_dir_all(saved.path()).unwrap();
        fs::rename(&next, saved.path()).unwrap();
        // This guest does not use the configuration device. So all is as at the start, also the order
        // of the disks, which the guest cannot show.
        assert!(firmware(&saved) == first);
    }
    saved.restore(&[]).turn_off();
    saved.disks.clear();
    saved.is_refused(
        &mut saved.command(),
        "the saved VM has 2 disks and 0 network interfaces, but the arguments have 0 disks",
    );
}

/// This is only known after the devices were opened.
#[test]
fn another_way_to_start_is_refused() {
    let firmware = Saved::with_firmware(&[false]);
    let kernel = Saved::new(&[false]);
    // Its files are good, and the VM would not use them.
    firmware.is_refused(
        firmware.command().arg("--kernel").arg(kernel.kernel()),
        "error: cannot restore the VM: the saved VM was started with firmware, but the arguments \
         have --kernel\ntivisor: hint: leave out --kernel,",
    );
    let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
    command.arg("restore").arg(kernel.path());
    command.arg("--disk").arg(&kernel.disks[0].0);
    kernel.is_refused(
        &mut command,
        "error: cannot restore the VM: the saved VM was started with a kernel, but the arguments \
         have none\ntivisor: hint: give the same --kernel,",
    );
    // Nothing of this has changed the data.
    firmware.restore(&[]).turn_off();
    kernel.restore(&[]).turn_off();
}

/// A VM with a kernel can have one device more than one with firmware. Without --kernel, both look the
/// same until the data are read.
#[test]
fn as_many_devices_as_possible_do_not_hide_that_the_kernel_is_missing() {
    let kernel = Saved::new(&[false; 30]);
    let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
    command.arg("restore").arg(kernel.path());
    for (disk, _) in &kernel.disks {
        command.arg("--disk").arg(disk);
    }
    kernel.is_refused(
        &mut command,
        "the saved VM was started with a kernel, but the arguments have none\ntivisor: hint: give \
         the same --kernel,",
    );
    // With firmware, one of them is too many, and it is not ignored.
    let firmware = Saved::with_firmware(&[false; 29]);
    let last = &kernel.disks[29].0;
    firmware.is_refused(
        firmware.command().arg("--disk").arg(last),
        "the saved VM has 29 disks and 0 network interfaces, but the arguments have 30 disks and 0 \
         network interfaces\ntivisor: hint: give the same --disk",
    );
    firmware.restore(&[]).turn_off();
}

/// The arguments cannot change the devices that every VM has.
#[test]
fn a_difference_in_a_device_of_every_vm_is_not_blamed_on_the_arguments() {
    let firmware = Saved::with_firmware(&[false]);
    let kernel = Saved::new(&[false]);
    for (saved, slot) in [
        (&firmware, 0),
        (&firmware, 1),
        // The arguments can change which disk this is, but not its device ID.
        (&firmware, 2),
        (&firmware, 31),
        (&kernel, 0),
        (&kernel, 1),
        (&kernel, 2),
    ] {
        let path = saved.path().join("state");
        let state = fs::read(&path).unwrap();
        saved.change(|state| {
            let functions = &mut state.contents.pci.functions;
            let function = functions
                .iter_mut()
                .find(|f| f.slot == slot.into())
                .unwrap();
            // The device ID.
            function.registers[2] ^= 1;
        });
        let hint = "use the version of TiVisor that has saved the VM\n";
        let message = format!("the device in PCI slot {slot} is not the saved one: the device ID");
        let errors = saved.is_refused(&mut saved.command(), &message);
        assert!(
            errors.contains(&format!("\ntivisor: hint: {hint}")),
            "{errors}"
        );
        fs::write(&path, state).unwrap();
    }
}

/// Another version of TiVisor could give the devices of every VM other places.
#[test]
fn other_places_of_the_devices_are_not_blamed_on_the_arguments() {
    let saved = Saved::new(&[false]);
    let path = saved.path().join("state");
    let state = fs::read(&path).unwrap();
    type Change = fn(&mut DeviceSlot);
    let changes: [(Change, u8, &str); 2] = [
        (
            |device| device.kind = DeviceKind::VirtioDisk,
            1,
            "the saved VM has no device for random numbers in PCI slot 1",
        ),
        (
            |device| device.slot = 3.into(),
            2,
            "the saved VM has its devices in other PCI slots than the VMs of this command",
        ),
    ];
    for (change, slot, message) in changes {
        saved.change(|state| {
            let contents = &mut state.contents;
            let devices = &mut contents.configuration.devices;
            let device = devices.iter_mut().find(|d| d.slot == slot.into()).unwrap();
            change(device);
            // Both lists have to agree.
            let functions = &mut contents.pci.functions;
            functions
                .iter_mut()
                .find(|f| f.slot == slot.into())
                .unwrap()
                .slot = device.slot;
        });
        let hint = "use the version of TiVisor that has saved the VM\n";
        saved.is_refused(
            &mut saved.command(),
            &format!("{message}\ntivisor: hint: {hint}"),
        );
        fs::write(&path, &state).unwrap();
    }
}

/// Another version of TiVisor can describe the VM in another way. The firmware must not read a mixture
/// of both.
#[test]
fn another_description_for_the_firmware_is_refused() {
    let saved = Saved::with_firmware(&[false]);
    let state = fs::read(saved.path().join("state")).unwrap();
    let firmware = |change: fn(&mut FirmwareState)| {
        fs::write(saved.path().join("state"), &state).unwrap();
        saved.change(|state| change(state.contents.firmware.as_mut().unwrap()));
    };
    let message = |item: &str| {
        format!(
            "error: cannot restore the VM: this version of TiVisor describes the VM to its firmware \
             in another way than when it was saved ({item})\ntivisor: hint: use the version of \
             TiVisor that has saved the VM\n"
        )
    };
    firmware(|f| f.items.last_mut().unwrap().checksum ^= 1);
    saved.is_refused(&mut saved.command(), &message("etc/smbios/smbios-tables"));
    firmware(|f| f.items[0].checksum ^= 1);
    saved.is_refused(&mut saved.command(), &message("item 0x0"));
    // The list of the disks is made from this.
    firmware(|f| f.boot_order = vec![3.into()]);
    saved.is_refused(&mut saved.command(), &message("bootorder"));
    firmware(|f| f.device.position = 100);
    saved.is_refused(
        &mut saved.command(),
        "the state of the firmware configuration device has an impossible value: position",
    );
    fs::write(saved.path().join("state"), &state).unwrap();
    saved.restore(&[]).turn_off();
}

/// The data can come from anywhere, so they do not decide alone how much memory is used.
#[test]
fn the_ram_has_a_limit() {
    let saved = Saved::new(&[]);
    saved.is_refused(
        saved.command().arg("--max-memory-mib=63"),
        "the saved VM has 64 MiB of RAM, but --max-memory-mib allows only 63 MiB\n\
         tivisor: hint: increase --max-memory-mib\n",
    );
    // The kernel is read before anything looks at the state, but its error would not tell how much
    // the VM needs.
    let kernel = File::options().write(true).open(saved.kernel()).unwrap();
    let small = kernel.metadata().unwrap().len();
    kernel.set_len(80 << 20).unwrap();
    saved.is_refused(
        saved.command().arg("--max-memory-mib=63"),
        "the saved VM has 64 MiB of RAM, but --max-memory-mib allows only 63 MiB\n",
    );
    // A larger limit does not help here, and restore has no argument for the size of the RAM.
    let advice = "; use the kernel and the initramfs of the saved VM\n";
    let errors = saved.is_refused(saved.command().arg("--max-memory-mib=64"), advice);
    assert!(errors.contains("does not fit into the 64 MiB"), "{errors}");
    assert!(!errors.contains("-memory-mib"), "{errors}");
    kernel.set_len(small).unwrap();
    saved.restore(&["--max-memory-mib=64"]).turn_off();
    // More than any host has.
    saved.change(|state| {
        let map = AddressMap::direct_boot(16 << 40, 48).unwrap();
        state.contents.configuration.addresses = map;
    });
    let message = "the saved VM has 16777216 MiB of RAM, but the host has available only ";
    saved.is_refused(&mut saved.command(), message);
}

/// What the user gives again has to be what the guest had.
#[test]
fn other_devices_are_refused() {
    let saved = Saved::new(&[false, true]);
    let [first, second] = [0, 1].map(|i| saved.disks[i].0.as_os_str());
    let disks = |arguments: &[(&str, _)]| {
        let mut command = saved.command_without_disks();
        for (name, path) in arguments {
            command.arg(name).arg(path);
        }
        command
    };
    for (arguments, message) in [
        (
            &[("--disk", first)][..],
            "the saved VM has 2 disks and 0 network interfaces, but the arguments have 1 disk and 0 \
             network interfaces\ntivisor: hint: give the same --disk",
        ),
        (
            &[],
            "the saved VM has 2 disks and 0 network interfaces, but the arguments have 0 disks",
        ),
        (
            &[
                ("--disk", first),
                ("--read-only-disk", second),
                ("--disk", saved.kernel().as_os_str()),
            ],
            "but the arguments have 3 disks",
        ),
        (
            &[("--read-only-disk", second), ("--disk", first)],
            "device in PCI slot 2: the access of the disk differs: it was writable when",
        ),
        (
            &[("--disk", first), ("--disk", second)],
            "device in PCI slot 3: the access of the disk differs: it was read-only when",
        ),
    ] {
        // The kernel has no size that a disk can have.
        let file = File::options().write(true).open(saved.kernel()).unwrap();
        file.set_len(DISK as u64).unwrap();
        saved.is_refused(&mut disks(arguments), message);
    }
    let file = File::options().write(true).open(first).unwrap();
    file.set_len(2 * DISK as u64).unwrap();
    saved.is_refused(
        &mut saved.command(),
        "it was 8192 bytes when the VM was saved, and is 16384 bytes now",
    );
    file.set_len(DISK as u64).unwrap();
    // The file is small, but its header asks for more RAM than the VM has.
    let mut image = boot::bzimage(echo());
    image[0x260..0x264].copy_from_slice(&(64_u32 << 20).to_le_bytes());
    fs::write(saved.kernel(), image).unwrap();
    let advice = "\ntivisor: hint: use the kernel and the initramfs of the saved VM\n";
    let errors = saved.is_refused(&mut saved.command(), advice);
    assert!(
        errors.contains("the kernel needs 0x4000000 bytes"),
        "{errors}"
    );
    // The next reset needs it, so this is found now.
    fs::write(saved.kernel(), b"no kernel").unwrap();
    saved.is_refused(&mut saved.command(), "hint: --kernel needs a bzImage");
    fs::remove_file(saved.kernel()).unwrap();
    saved.is_refused(&mut saved.command(), "cannot read --kernel");
}

/// Two disks of the same size have changed places, or one was used after the save.
#[test]
fn a_disk_with_another_content_is_refused() {
    let hint =
        "\ntivisor: hint: the disks can be in another order than for the saved VM, or somebody";
    for has_firmware in [false, true] {
        let saved = Saved::with_start(&[false, false, true, true], has_firmware, false);
        for (order, slot) in [([1, 0, 2, 3], 2), ([0, 1, 3, 2], 4)] {
            let mut command = saved.command_without_disks();
            for disk in order {
                let (path, read_only) = &saved.disks[disk];
                let name = ["--disk", "--read-only-disk"][usize::from(*read_only)];
                command.arg(name).arg(path);
            }
            let message = format!(
                "cannot restore the device in PCI slot {slot}: the content of the disk is not the \
                 one with which the VM was saved: 2 of 2 compared blocks differ{hint}"
            );
            saved.is_refused(&mut command, &message);
        }
        let used = &saved.disks[1].0;
        let old = fs::read(used).unwrap();
        let mut new = old.clone();
        new[DISK - 1] ^= 1;
        fs::write(used, &new).unwrap();
        let message = format!("1 of 2 compared blocks differ{hint}");
        // The disks are compared before the time since the save is known.
        let mut command = saved.command();
        saved.is_refused(command.arg("--time=real"), &message);

        // Copies with the same content are the same disks.
        fs::write(used, &old).unwrap();
        let mut command = saved.command_without_disks();
        for (path, read_only) in &saved.disks {
            let copy = path.with_extension("copy");
            fs::copy(path, &copy).unwrap();
            let name = ["--disk", "--read-only-disk"][usize::from(*read_only)];
            command.arg(name).arg(copy);
        }
        Restored::start(&saved, &mut command).turn_off();
    }
}

/// The saved data do not tell how the VM got its disks. What a failed attempt leaves in the open files
/// is no problem for the next one.
#[test]
fn received_disks_can_replace_files() {
    let saved = Saved::new(&[false, true]);
    let disks = [0, 1].map(|i| {
        let (path, read_only) = &saved.disks[i];
        let mut options = File::options();
        options.read(true).write(!read_only).open(path).unwrap()
    });
    let kernel = File::open(saved.kernel()).unwrap();
    let command = |arguments: [&str; 2]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
        command.arg("restore").arg(saved.path());
        command.args(["--kernel", "/dev/fd/970"]);
        for argument in arguments {
            command.arg("--disk-with").arg(argument);
        }
        pass::pass(&mut command, &kernel, 970);
        pass::pass(&mut command, &disks[0], 971);
        pass::pass(&mut command, &disks[1], 972);
        command
    };
    let right = ["fd=971", "read-only,fd=972"];
    saved.is_refused(
        &mut command(["discard,fd=971", "read-only,fd=972"]),
        "slot 2",
    );
    saved.is_refused(
        &mut command(["fd=971", "fd=972"]),
        "cannot use the disk fd=972: the file must be open for reading and writing",
    );
    let path = &saved.disks[0].0;
    let old = fs::read(path).unwrap();
    let mut new = old.clone();
    new[DISK - 1] ^= 1;
    fs::write(path, &new).unwrap();
    saved.is_refused(&mut command(right), "1 of 2 compared blocks differ");
    fs::write(path, &old).unwrap();
    // The files have to stay open for this test, so nobody else can have them now.
    saved.is_refused(&mut saved.command(), "somebody else uses it");
    let errors = Restored::start(&saved, &mut command(right)).turn_off();
    for line in [
        "PCI slot 2 of the guest has --disk-with fd=971",
        "PCI slot 3 of the guest has --disk-with read-only,fd=972",
    ] {
        assert!(errors.contains(line), "{errors}");
    }
}

/// The numbers of the descriptors that the tests of `--saved-with` use.
const RAM_FD: i32 = 980;
const STATE_FD: i32 = 981;

/// `tivisor restore` with these files as the RAM and the state.
fn command_with_files(saved: &Saved, ram: &impl AsRawFd, state: &impl AsRawFd) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
    command.arg("restore");
    command.arg(format!("--saved-with=ram-fd={RAM_FD},state-fd={STATE_FD}"));
    for (path, _) in &saved.disks {
        command.arg(disk_with("", path));
    }
    command.arg("--kernel").arg(saved.kernel());
    pass::pass(&mut command, ram, RAM_FD);
    pass::pass(&mut command, state, STATE_FD);
    command
}

/// The process opens nothing of the VM, so its user needs no access to the memory of the guest.
#[test]
fn a_saved_vm_can_come_from_descriptors_alone() {
    let saved = Saved::new(&[false]);
    let disk = File::options()
        .read(true)
        .write(true)
        .open(&saved.disks[0].0);
    let disk = disk.unwrap();
    let kernel = File::open(saved.kernel()).unwrap();
    let mut files = ["ram", "state"].map(|name| File::open(saved.path().join(name)).unwrap());
    // Whoever has opened them can have read them.
    for file in &mut files {
        file.seek(SeekFrom::Start(1000)).unwrap();
        // The lock belongs to the open file, so it shows whether anybody still has it.
        assert!(can_lock(file, libc::F_RDLCK));
    }
    let with_names = |restricted| {
        let mut command = command_with_files(&saved, &files[0], &files[1]);
        if restricted {
            only_descriptors::restrict(&mut command);
        }
        command
    };
    // The names of the kernel and the disk do not work, so the restriction does.
    saved.is_refused(&mut with_names(true), "Permission denied");

    let directory = Directory::for_sockets();
    let socket = directory.0.join("api");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
    command.arg("restore");
    command.arg(format!("--saved-with=state-fd={STATE_FD},ram-fd={RAM_FD}"));
    command.args(["--kernel=/dev/fd/971", "--disk-with=fd=972", "--api-fd=973"]);
    pass::pass(&mut command, &files[0], RAM_FD);
    pass::pass(&mut command, &files[1], STATE_FD);
    pass::pass(&mut command, &kernel, 971);
    pass::pass(&mut command, &disk, 972);
    pass::pass(&mut command, &listener, 973);
    only_descriptors::restrict(&mut command);
    let restored = Restored::start_with_socket(&saved, &mut command, directory, socket);
    let expected = format!("the saved VM of --saved-with ram-fd={RAM_FD},state-fd={STATE_FD} has");
    assert!(restored.errors.text().contains(&expected));
    let console = restored.console();
    console.send(b"b");
    console.output.wait_for("bB");
    // The process does not keep the memory of the guest at the save.
    let others = ["ram", "state"].map(|name| {
        let mut options = File::options();
        let path = saved.path().join(name);
        options.read(true).write(true).open(path).unwrap()
    });
    for other in &others {
        assert!(!can_lock(other, libc::F_WRLCK));
    }
    drop(files);
    for other in &others {
        wait_until_unlocked(other);
    }
    // The next VM needs none of the files.
    console.send(RESTART);
    console.output.wait_for("ready.");
    fs::remove_file(&restored.socket).unwrap();
    console.send(POWER_OFF);
    let (code, _, errors) = restored.wait();
    assert_eq!(code, Some(0), "{errors}");
}

/// Nothing is changed before all of the descriptors are right, also not the record of the VM.
#[test]
fn wrong_descriptors_of_a_saved_vm_are_refused() {
    let saved = Saved::new(&[false]);
    let other = Saved::new(&[false]);
    let record = saved.directory.0.join("ownership");
    let mut create = Command::new(env!("CARGO_BIN_EXE_tivisor"));
    let created = create.args(["ownership", "create"]).arg(&record).output();
    assert!(created.unwrap().status.success());
    let content = || fs::read(record.join("record")).unwrap();
    let before = content();
    let open = |vm: &Saved, name: &str| File::open(vm.path().join(name)).unwrap();
    let good = || (open(&saved, "ram"), open(&saved, "state"));
    let start = |ram: &File, state: &File| {
        let mut command = command_with_files(&saved, ram, state);
        command.arg("--ownership").arg(&record);
        // The new record does not know this save.
        command.arg("--ownership-claim=rolled-back");
        command
    };
    let is_refused = |ram: &File, state: &File, message: &str| {
        saved.is_refused(&mut start(ram, state), message);
        assert_eq!(content(), before, "{message}");
    };
    let (ram, state) = good();
    is_refused(&state, &ram, "not a saved state");
    let hint = "hint: both files have to be from the same save";
    is_refused(&open(&other, "ram"), &state, hint);
    is_refused(&ram, &open(&other, "state"), hint);
    // The other numbers are not those of the arguments.
    let same = "both descriptors are for the same file";
    is_refused(&ram, &ram, same);
    is_refused(&open(&saved, "state"), &state, same);
    for (at, name) in ["ram", "state"].into_iter().enumerate() {
        let pick = |file: File| match at {
            0 => (file, open(&saved, "state")),
            _ => (open(&saved, "ram"), file),
        };
        let path = saved.path().join(name);
        let mut options = File::options();
        let (one, two) = pick(options.read(true).write(true).open(&path).unwrap());
        is_refused(&one, &two, "and not for writing");
        let (one, two) = pick(File::from(std::os::fd::OwnedFd::from(
            std::io::pipe().unwrap().0,
        )));
        is_refused(&one, &two, "this is not a regular file");
        let mut options = File::options();
        let named = options.read(true).custom_flags(libc::O_PATH).open(&path);
        let (one, two) = pick(named.unwrap());
        is_refused(&one, &two, "this descriptor only names a file");
    }
    let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
    command.args(["restore", "--saved-with=ram-fd=980,state-fd=981"]);
    command.arg("--kernel").arg(saved.kernel());
    saved.is_refused(&mut command, "ram-fd=980: this descriptor is not open");

    // So the same saved VM still works.
    let restored = Restored::start(&saved, &mut start(&ram, &state));
    let console = restored.console();
    console.send(b"b");
    console.output.wait_for("bB");
    assert_ne!(content(), before);
    restored.turn_off();
}

/// The guest does not ask again whether it can give back space.
#[test]
fn the_choice_to_give_back_space_is_the_one_of_the_saved_vm() {
    for discard in [false, true] {
        let saved = Saved::with_start(&[false, true], false, discard);
        let command = |options: &str| {
            let mut command = saved.command_without_disks();
            command.arg(disk_with(options, &saved.disks[0].0));
            command.arg("--read-only-disk").arg(&saved.disks[1].0);
            command
        };
        let [right, wrong] = match discard {
            true => ["discard,", ""],
            false => ["", "discard,"],
        };
        let word = |enabled| if enabled { "enabled" } else { "disabled" };
        let message = format!(
            "cannot restore the device in PCI slot 2: the option for DISCARD of the disk differs: it \
             was {} when the VM was saved, and is {} now\ntivisor: hint: if the order of the disks is \
             right, give this one with --disk-with discard,file=FILE if DISCARD was enabled",
            word(discard),
            word(!discard)
        );
        saved.is_refused(&mut command(wrong), &message);
        let errors = Restored::start(&saved, &mut command(right)).turn_off();
        let line = match discard {
            true => "PCI slot 2 of the guest has --disk-with discard,file=\"",
            false => "PCI slot 2 of the guest has --disk \"",
        };
        assert!(errors.contains(line), "{errors}");
    }
}

/// The number of threads is a choice of the new host. If it cannot create them, the saved VM is as
/// before.
#[test]
fn a_restored_disk_can_have_another_number_of_threads() {
    let saved = Saved::new(&[false, true]);
    let command = || {
        let mut command = saved.command_without_disks();
        for ((path, _), options) in
            (saved.disks.iter()).zip(["io-threads=64,", "read-only,io-threads=10,"])
        {
            command.arg(disk_with(options, path));
        }
        command
    };
    let mut without_threads = command();
    // The stacks need more addresses than there are. Those of the other threads fit.
    without_threads.env("RUST_MIN_STACK", (1 << 30).to_string());
    without_threads.env("MALLOC_ARENA_MAX", "1");
    let addresses = (32 << 30) + (512 << 20);
    let limit = libc::rlimit {
        rlim_cur: addresses,
        rlim_max: addresses,
    };
    // SAFETY: the function only makes one system call, which is allowed after a fork, and the
    // pointer is valid.
    unsafe {
        without_threads.pre_exec(move || match libc::setrlimit(libc::RLIMIT_AS, &limit) {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        });
    }
    // Not the threads that come later, for which there are not enough addresses either.
    let message = "cannot restore the VM: cannot add a device: cannot create the thread `disk`: \
         Resource temporarily unavailable";
    let errors = saved.is_refused(&mut without_threads, message);
    assert!(!errors.contains("panicked"), "{errors}");

    let errors = Restored::start(&saved, &mut command()).turn_off();
    for line in [
        "slot 2 of the guest has --disk-with io-threads=64,file=\"",
        "slot 3 of the guest has --disk-with read-only,io-threads=10,file=\"",
    ] {
        assert!(errors.contains(line), "{errors}");
    }
}

/// The errors about a disk only have its slot.
#[test]
fn the_user_sees_which_disk_is_in_which_slot() {
    let saved = Saved::new(&[false, false, true]);
    // A terminal must not get the characters of a name as they are.
    let strange = saved.disks[0].0.with_extension("\u{1b}[31m\ntivisor: x");
    fs::hard_link(&saved.disks[0].0, &strange).unwrap();
    let paths = [&strange, &saved.disks[1].0, &saved.disks[2].0];
    let mut command = saved.command_without_disks();
    for (name, disk) in [("--disk", 0), ("--disk", 1), ("--read-only-disk", 2)] {
        command.arg(name).arg(paths[disk]);
    }
    let line = |slot, name, disk: usize| {
        let path = paths[disk];
        format!("tivisor: PCI slot {slot} of the guest has {name} {path:?}\n")
    };
    // Also before an error, which can be the result of a wrong order.
    let mut other = saved.command_without_disks();
    let larger = saved.disks[1].0.with_extension("larger");
    let file = fs::File::create(&larger).unwrap();
    file.set_len(fs::metadata(paths[1]).unwrap().len() * 2)
        .unwrap();
    drop(file);
    other.arg("--disk").arg(paths[0]).arg("--disk").arg(&larger);
    other.arg("--read-only-disk").arg(paths[2]);
    let output = other.output().unwrap();
    let errors = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(1), "{errors}");
    let (before, _) = errors.split_once("cannot restore the VM: ").unwrap();
    assert!(before.contains(&line(2, "--disk", 0)), "{errors}");
    assert!(before.contains(&format!("{larger:?}")), "{errors}");
    for path in [&strange, &larger] {
        // The other ones are deleted with the saved VM.
        assert!(path.exists());
    }

    let errors = Restored::start(&saved, &mut command).turn_off();
    assert!(!errors.contains('\u{1b}'), "{errors}");
    fs::remove_file(&strange).unwrap();
    fs::remove_file(&larger).unwrap();
    let expected = [
        line(2, "--disk", 0),
        line(3, "--disk", 1),
        line(4, "--read-only-disk", 2),
    ]
    .concat();
    let (before, _) = errors.split_once("tivisor: restored the saved VM").unwrap();
    assert!(before.contains(&expected), "{errors}");
    // Also which data these are.
    let (path, id) = (saved.path(), saved.state().id);
    let version = env!("CARGO_PKG_VERSION");
    let line = format!(
        "tivisor: the saved VM in {path:?} has the ID {id}, and was saved by tivisor {version}\n"
    );
    assert!(before.contains(&line), "{errors}");
}

fn now() -> u64 {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    now.unwrap().as_nanos() as u64
}

const SECOND: u64 = 1_000_000_000;

/// The number before `after` in the text.
#[track_caller]
fn number_before(text: &str, after: &str) -> f64 {
    let (before, _) = text
        .split_once(after)
        .unwrap_or_else(|| panic!("{after}: {text}"));
    let number = before.rsplit(' ').next().unwrap();
    number.parse().unwrap()
}

#[test]
fn the_user_decides_about_the_time() {
    let saved = Saved::new(&[]);
    let set = |passed: u64, stopped: u64| {
        saved.change_clocks(|clocks| {
            clocks.real_time = now() - passed * SECOND;
            clocks.stopped = stopped * SECOND;
        });
    };
    set(300, 100);
    for arguments in [&[][..], &["--time=saved"]] {
        let errors = saved.restore(arguments).turn_off();
        assert!(
            errors.contains("stopped for 100.000 s before the save"),
            "{errors}"
        );
        assert!(errors.contains("were advanced by 0.000 s; "), "{errors}");
    }
    // Not at the limit, because a busy host needs some time.
    set(300, 100);
    let errors = saved.restore(&["--time=real"]).turn_off();
    let advanced = number_before(&errors, " s, which leaves them");
    assert!((300.0..500.0).contains(&advanced), "{errors}");
    assert!(
        !errors.contains("warning: the guest was stopped"),
        "{errors}"
    );

    set(300, 301);
    let mut command = saved.command();
    let message = " s have passed since the VM was saved, and it had already been stopped for 301.000 s \
                   then, but its guest may only miss 600 s in total\ntivisor: hint: check that";
    let errors = saved.is_refused(command.arg("--time=real"), message);
    let passed = number_before(&errors, " s have passed since");
    assert!((300.0..900.0).contains(&passed), "{errors}");
    let more = ["--time=real", "--max-stopped-seconds=3000"];
    let errors = saved.restore(&more).turn_off();
    // Once in the whole process, also after the restart.
    let warning = "warning: the guest was stopped for ";
    assert_eq!(errors.matches(warning).count(), 1, "{errors}");

    // This is long without an advance too.
    set(0, 700);
    let restored = saved.restore(&[]);
    let console = restored.console();
    console.send(RESTART);
    console.output.wait_for("ready.\n");
    let errors = restored.turn_off();
    assert_eq!(errors.matches(warning).count(), 1, "{errors}");
    let (_, after) = errors.split_once(warning).unwrap();
    let stopped: u64 = after.split(' ').next().unwrap().parse().unwrap();
    assert!((700..1300).contains(&stopped), "{errors}");

    saved.change_clocks(|clocks| {
        clocks.real_time = now() + 1000 * SECOND;
        clocks.stopped = 0;
    });
    let errors = saved.restore(&["--time", "real"]).turn_off();
    assert!(
        errors.contains("warning: the clock of this host is 9"),
        "{errors}"
    );
    assert!(errors.contains("were advanced by 0.000 s"), "{errors}");
}

#[test]
fn the_generation_id_is_new_unless_the_user_keeps_it() {
    let saved = Saved::new(&[]);
    let id = |arguments: &[&str]| {
        let errors = saved.restore(arguments).turn_off();
        let (_, id) = errors.split_once("its VM Generation ID is ").unwrap();
        id.lines().next().unwrap().to_owned()
    };
    let kept = id(&["--generation-id=keep"]);
    assert_eq!(id(&["--generation-id", "keep"]), kept);
    let new = [id(&[]), id(&["--generation-id=new"])];
    assert!(new[0] != kept && new[1] != kept && new[0] != new[1]);
}

/// Most MSRs have to be there, so this looks for one that does not.
#[test]
fn missing_msrs_are_a_warning() {
    let saved = Saved::new(&[]);
    let path = saved.path().join("state");
    let state = fs::read(&path).unwrap();
    let mut index = 0;
    loop {
        fs::write(&path, &state).unwrap();
        let mut removed = None;
        saved.change(|state| {
            let msrs = &mut state.contents.vcpus[1].msrs;
            removed = (index < msrs.len()).then(|| msrs.remove(index).index);
        });
        let Some(msr) = removed else {
            println!("NOT TESTED, all MSRs of this host have to be there");
            return;
        };
        index += 1;
        let mut command = saved.command();
        command.stdin(Stdio::null()).stderr(Stdio::piped());
        let mut child = Guard(command.spawn().unwrap());
        let errors = Bytes::default();
        let reader = errors.collect(child.0.stderr.take().unwrap());
        wait_until("a result", || {
            errors.text().contains("restored the saved VM") || child.0.try_wait().unwrap().is_some()
        });
        if child.0.try_wait().unwrap().is_none() {
            // With this, the process still writes all of its messages.
            // SAFETY: nobody has waited for the end of the process, so the ID is still its own.
            unsafe { libc::kill(child.0.id() as libc::pid_t, libc::SIGTERM) };
        }
        wait_until("the end", || child.0.try_wait().unwrap().is_some());
        reader.join().unwrap();
        let errors = errors.text();
        if errors.contains("lacks MSR") {
            continue;
        }
        let warning = format!(
            "warning: the saved state has no values for some MSRs, which have their initial ones \
             now: {msr:#x} of vCPU 1\n"
        );
        assert!(errors.contains(&warning), "{errors}");
        return;
    }
}

/// The socket is there while the saved data are read, but nobody knows the size of the RAM yet.
#[test]
fn a_restore_can_be_ended_while_it_waits() {
    use std::os::unix::ffi::OsStrExt;
    let saved = Saved::new(&[]);
    fs::remove_file(saved.kernel()).unwrap();
    let kernel = saved.kernel();
    let name = std::ffi::CString::new(kernel.as_os_str().as_bytes()).unwrap();
    // SAFETY: the name is a valid string.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let directory = Directory::for_sockets();
    let socket = directory.0.join("api");
    let mut command = saved.command();
    let child = command.arg("--api").arg(&socket).spawn().unwrap();
    let mut child = Guard(child);
    let start = Instant::now();
    let status = loop {
        match client::status(&socket, Format::Text) {
            Ok(status) => break status,
            Err(e) => assert!(start.elapsed() < TIMEOUT, "{e}"),
        }
        thread::sleep(Duration::from_millis(1));
    };
    assert!(status.contains("State:          creating\n"), "{status}");
    assert!(
        status.contains("RAM:            not known yet\n"),
        "{status}"
    );
    client::terminate(&socket, None, None).unwrap();
    wait_until("the end", || child.0.try_wait().unwrap().is_some());
    assert_eq!(child.0.wait().unwrap().code(), Some(0));
}

struct Guard(Child);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A guest with a TSC frequency that this host has to scale. `None` if it cannot.
fn with_another_frequency() -> Option<Saved> {
    const KHZ: u32 = 2_900_000;
    let host = Host::open().unwrap();
    let bits = host.guest_address_bits().unwrap();
    let map = AddressMap::direct_boot(RAM, bits).unwrap();
    let vm = VmBuilder::new(&host, &map, Topology::one_package(1));
    let frequency = vm.unwrap().set_tsc_khz(KHZ);
    let can_scale = match frequency {
        Ok(frequency) => frequency.host_khz().abs_diff(KHZ) > KHZ / 1000,
        Err(ClockError::NoScaling { .. }) => false,
        Err(e) => panic!("{e}"),
    };
    if !can_scale {
        println!("NOT TESTED, this host cannot scale the TSC to {KHZ} kHz");
        return None;
    }
    let saved = Saved::new(&[]);
    saved.change_clocks(|clocks| (clocks.tsc_khz, clocks.tsc_was_scaled) = (KHZ, true));
    Some(saved)
}

/// Its vCPUs run once before they get their state, which needs a thread and system calls after the
/// restrictions.
#[test]
fn a_guest_with_another_tsc_frequency_continues() {
    let Some(saved) = with_another_frequency() else {
        return;
    };
    let restored = saved.restore(&[]);
    assert!(restored.status().contains("seccomp: all"));
    let console = restored.console();
    console.send(b"b");
    console.output.wait_for("bB");
    console.send(RESTART);
    console.output.wait_for("ready.\n");
    console.send(b"c");
    console.output.wait_for("cA");
    let errors = restored.turn_off();
    assert!(errors.contains("its TSC has 2900000 kHz"), "{errors}");
}

/// A signal can also come while the vCPUs run for the first time. The process always ends soon, and
/// says what is left of the saved data.
#[test]
fn a_restore_can_be_ended_at_any_time() {
    let Some(saved) = with_another_frequency() else {
        return;
    };
    let mut codes = [0; 2];
    for i in 0..60 {
        let mut command = saved.command();
        command.stdin(Stdio::null());
        command.stdout(Stdio::null()).stderr(Stdio::piped());
        let mut process = Guard(command.spawn().unwrap());
        let errors = Bytes::default();
        let reader = errors.collect(process.0.stderr.take().unwrap());
        thread::sleep(Duration::from_millis(i));
        let id = process.0.id() as libc::pid_t;
        // The guest does not know the power button, so this also ends without it.
        for _ in 0..2 {
            // SAFETY: the process is a child that nobody has waited for.
            assert_eq!(unsafe { libc::kill(id, libc::SIGTERM) }, 0);
        }
        wait_until("the end", || process.0.try_wait().unwrap().is_some());
        reader.join().unwrap();
        let status = process.0.wait().unwrap();
        let errors = errors.text();
        // Without a handler yet, the signal itself ends the process.
        let was_early = status.signal() == Some(libc::SIGTERM);
        assert!(
            was_early || status.code() == Some(143),
            "{status}: {errors}"
        );
        let was_restored = errors.contains("restored the saved VM ");
        codes[usize::from(was_restored)] += 1;
    }
    println!("ended before and after the restore: {codes:?}");
    assert!(codes[0] > 0);
}

/// The saved data do not have this time, so it is the one of this command.
#[test]
fn the_user_decides_how_long_a_restored_guest_can_take_to_end() {
    fn signal(vm: &Restored) {
        let process = vm.process.id() as i32;
        // SAFETY: nobody has waited for the process yet, so the ID is still its own.
        assert_eq!(unsafe { libc::kill(process, libc::SIGTERM) }, 0);
    }
    const USUAL: Duration = Duration::from_secs(30);

    // The guest does not know the power button.
    let saved = Saved::new(&[false]);
    let vm = saved.restore(&["--shutdown-timeout=2"]);
    vm.status();
    let start = Instant::now();
    signal(&vm);
    let (code, _, errors) = vm.wait();
    let took = start.elapsed();
    assert_eq!(code, Some(143), "{errors}");
    assert!(
        errors.contains("did not turn its power off within 2 seconds"),
        "{errors}"
    );
    assert!(took >= Duration::from_secs(2) && took < USUAL, "{took:?}");

    let saved = Saved::new(&[false]);
    let vm = saved.restore(&["--shutdown-timeout=3600"]);
    vm.status();
    signal(&vm);
    thread::sleep(USUAL + Duration::from_secs(4));
    // Fails if the VM has ended.
    let errors = vm.turn_off();
    assert!(errors.contains("waiting up to 3600 seconds"), "{errors}");
    assert!(!errors.contains("did not turn its power off"), "{errors}");
}

#[test]
fn wrong_arguments_are_explained() {
    for (arguments, message) in [
        (
            &["--kernel=k"][..],
            "the directory with the saved VM is missing",
        ),
        (
            &["d", "--saved-with=ram-fd=3,state-fd=4"],
            "are both a saved VM; give only one of them",
        ),
        (
            &["--saved-with=ram-fd=3,state-fd=3"],
            "the descriptor 3 is given twice",
        ),
        (&["d", "--cmdline=c"], "--cmdline needs --kernel"),
        (&["d", "--initramfs=i"], "--initramfs needs --kernel"),
        (&["d", "e", "--kernel=k"], "\"e\" is a second directory"),
        (&["d", "--kernel=k", "--cpus=1"], "restore has no --cpus"),
        (
            &["d", "--kernel=k", "--memory-mib=1"],
            "--max-memory-mib sets a limit",
        ),
        (&["d", "--firmware=f"], "restore has no --firmware,"),
        (
            &["d", "--firmware-info=i"],
            "restore has no --firmware-info,",
        ),
        (
            &["-d", "--kernel=k"],
            "unknown argument \"-d\"; write \"./-d\" if this is the directory",
        ),
        (
            &["--kernel=k", "--", "-d"],
            "\"--\"; it does not separate arguments here. If the name of the directory begins with \
             \"-\", write \"./\"",
        ),
        (
            &["d", "--kernel=k", "--cpu=1"],
            "unknown argument \"--cpu=1\"",
        ),
    ] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
        let output = command.arg("restore").args(arguments).output().unwrap();
        let errors = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(2), "{errors}");
        assert!(errors.contains(message), "{errors}");
    }
}
