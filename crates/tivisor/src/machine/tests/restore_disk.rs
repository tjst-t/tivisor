//! A VM with a disk that is saved and restored, with a host whose I/O the test controls (S-J3,
//! S-J5, S-L5, S-Q9).

use std::cell::Cell;
use std::fs::File;
use std::rc::Rc;
use std::sync::Weak;
use std::sync::mpsc::{Receiver, channel};

use super::hook::{self, Point};
use super::pause::{image_with, wait_until};
use super::restore::{Text, ended, memory_file, run_with};
use super::*;
use crate::blockers::{Blocker, Code, IO_LIMIT};
use crate::clock::GuestTime;
use crate::devices::NotStopped;
use crate::devices::tests::LAST_FLUSH;
use crate::pci::{DeviceNotRestored, PciNotRestored};
use crate::restore::VmNotRestored;
use crate::save::{SaveError, SaveFiles, Saved};
use crate::saved::SavedState;
use crate::virtio::tests::disk::{
    Call, DIRECT, FakeHost, THREAD_COUNTS, options, options_with, unblock_at_the_end,
};
use crate::virtio::{DeviceThread, Disk, DiskOptions, VirtioPci, WriteErrors};
use crate::vmgenid::OnRestore;

const TIMEOUT: Duration = Duration::from_secs(120);
const SLOT: u8 = 2;
const PCI_SLOT: PciSlot = PciSlot::on_bus_0(SLOT);
/// How many sectors the guest writes, each with a request.
const WRITES: u32 = 64;
/// How many of them the host gets at once, except in the tests with other numbers.
const THREADS: usize = THREAD_COUNTS[0];
/// How many calls it has had after a save during the writes: these, and the flush of the save.
const SAVED_CALLS: usize = THREADS + 1;

// Writes the number n + 1 to the sector n for 64 sectors at once, and waits. Then it sends a
// flush, and waits again. At the end it prints `D`, or `W` if a write has failed, or `F` if the
// flush has failed.
machine_code!(
    write_and_flush,
    "mov ebx, 0xe0010000", // configuration space of slot 2
    "mov dword ptr [rbx + 0x10], 0xc0000000",
    "mov dword ptr [rbx + 0x14], 0",
    "mov word ptr [rbx + 4], 6", // memory and bus master
    "mov ebx, 0xc0000000",
    "mov byte ptr [rbx + 0x14], 3", // ACKNOWLEDGE and DRIVER
    "mov dword ptr [rbx + 8], 0",
    "mov dword ptr [rbx + 12], 0x200", // FLUSH
    "mov dword ptr [rbx + 8], 1",
    "mov dword ptr [rbx + 12], 1",   // VERSION_1
    "mov byte ptr [rbx + 0x14], 11", // FEATURES_OK
    "mov word ptr [rbx + 0x16], 0",
    "mov word ptr [rbx + 0x18], 256",
    "mov dword ptr [rbx + 0x20], 0x3000000",
    "mov dword ptr [rbx + 0x24], 0",
    "mov dword ptr [rbx + 0x28], 0x3010000",
    "mov dword ptr [rbx + 0x2c], 0",
    "mov dword ptr [rbx + 0x30], 0x3020000",
    "mov dword ptr [rbx + 0x34], 0",
    "mov word ptr [rbx + 0x1c], 1",
    "mov byte ptr [rbx + 0x14], 15", // DRIVER_OK
    "xor ecx, ecx",
    // The place in the available ring, and the descriptors of the header, the data and the status.
    "2: lea esi, [rcx + rcx * 2]",
    "mov [rcx * 2 + 0x3010004], si",
    "mov edi, esi",
    "shl edi, 4",
    "add edi, 0x3000000",
    "mov eax, ecx",
    "shl eax, 4",
    "add eax, 0x3030000",
    "mov dword ptr [rax], 1", // a write
    "mov [rax + 8], ecx",
    "mov [rdi], eax",
    "mov dword ptr [rdi + 8], 16",
    "mov word ptr [rdi + 12], 1",
    "inc esi",
    "mov [rdi + 14], si",
    "mov eax, ecx",
    "shl eax, 9",
    "add eax, 0x2000000",
    "lea edx, [rcx + 1]",
    "mov [rax], edx",
    "mov [rdi + 16], eax",
    "mov dword ptr [rdi + 24], 512",
    "mov word ptr [rdi + 28], 1",
    "inc esi",
    "mov [rdi + 30], si",
    "lea eax, [rcx + 0x3031000]",
    "mov byte ptr [rax], 0xaa",
    "mov [rdi + 32], eax",
    "mov dword ptr [rdi + 40], 1",
    "mov word ptr [rdi + 44], 2",
    "inc ecx",
    "cmp ecx, 64",
    "jne 2b",
    "mov word ptr [0x3010002], 64", // the index of the available ring
    "mfence",
    "mov word ptr [rbx + 0x3000], 0",
    "3: pause",
    "cmp word ptr [0x3020002], 64", // the index of the used ring
    "jne 3b",
    "mov dword ptr [0x3030400], 4", // a flush
    "mov dword ptr [0x3000c00], 0x3030400",
    "mov dword ptr [0x3000c08], 16",
    "mov word ptr [0x3000c0c], 1",
    "mov word ptr [0x3000c0e], 193",
    "mov byte ptr [0x3031040], 0xaa",
    "mov dword ptr [0x3000c10], 0x3031040",
    "mov dword ptr [0x3000c18], 1",
    "mov word ptr [0x3000c1c], 2",
    "mov word ptr [0x3010084], 192",
    "mov word ptr [0x3010002], 65",
    "mfence",
    "mov word ptr [rbx + 0x3000], 0",
    "4: pause",
    "cmp word ptr [0x3020002], 65",
    "jne 4b",
    "mov al, 0x44",
    "xor ecx, ecx",
    "5: cmp byte ptr [rcx + 0x3031000], 0",
    "je 6f",
    "mov al, 0x57",
    "6: inc ecx",
    "cmp ecx, 64",
    "jne 5b",
    "cmp byte ptr [0x3031040], 0",
    "je 7f",
    "mov al, 0x46",
    "7: mov edx, 0x3f8",
    "out dx, al",
    "8: pause",
    "jmp 8b",
);

/// The guest for the tests of other files.
pub(super) fn writes_and_flushes() -> &'static [u8] {
    write_and_flush()
}

/// What the test sees of the VMs of a machine.
#[derive(Clone, Default)]
struct View {
    text: Text,
    /// How many calls the host has had when each VM was created.
    creations: Arc<Mutex<Vec<usize>>>,
    /// The device of the newest VM.
    device: Arc<Mutex<Weak<VirtioPci>>>,
}

fn with_disk(host: &Arc<FakeHost>, disk: &Disk) -> (Config, View) {
    let view = View::default();
    let mut config = config(&image_with(write_and_flush()), b"");
    config.ram_allocation = RamAllocation::OnDemand;
    config.serial = Box::new(view.text.clone());
    config.add_devices = {
        let (host, disk) = (Arc::clone(host), disk.clone());
        let view = view.clone();
        Box::new(move |vm, root, _| {
            view.creations.lock().unwrap().push(host.lock().calls.len());
            let thread = DeviceThread::new()?;
            let device = VirtioPci::disk(vm, &thread, &disk)?;
            *view.device.lock().unwrap() = Arc::downgrade(&device);
            root.add(SLOT, device)?;
            Ok(())
        })
    };
    (config, view)
}

type RunResult = Receiver<(Machine, Result<End, MachineError>)>;

/// A machine that runs, and what its guest has printed.
struct Running {
    handle: MachineHandle,
    result: RunResult,
    view: View,
}

impl Running {
    fn new(host: &Arc<FakeHost>, disk: &Disk) -> Self {
        Self::with_hook(host, disk, Point::Begun, |_| {})
    }

    fn with_hook(
        host: &Arc<FakeHost>,
        disk: &Disk,
        point: Point,
        act: impl FnOnce(&MachineHandle) + Send + 'static,
    ) -> Self {
        let (config, view) = with_disk(host, disk);
        let machine = Machine::new(Host::open().unwrap(), config).unwrap();
        Self::with(machine, view, point, act)
    }

    fn with(
        machine: Machine,
        view: View,
        point: Point,
        act: impl FnOnce(&MachineHandle) + Send + 'static,
    ) -> Self {
        Self {
            handle: machine.handle(),
            result: run_with(machine, point, act),
            view,
        }
    }

    /// Waits until the guest has printed this.
    #[track_caller]
    fn wait_for(&self, expected: &str) {
        wait_until("the guest has all results", || {
            self.view.text.len() >= expected.len()
        });
        assert_eq!(&*self.view.text.0.lock().unwrap(), expected.as_bytes());
    }

    fn end(self) {
        assert!(self.handle.end());
        ended(&self.result);
    }
}

struct Files {
    state: File,
    ram: File,
}

impl Files {
    fn new() -> Self {
        Self {
            state: memory_file(),
            ram: memory_file(),
        }
    }

    fn save(&self, handle: &MachineHandle, limit: Duration) -> Result<Saved, SaveError> {
        let files = SaveFiles {
            state: &self.state,
            ram: &self.ram,
        };
        handle.save(&files, limit, &|| false)
    }

    fn restore(&self, config: Config) -> Result<Machine, MachineError> {
        let saved = SavedVm {
            state: SavedState::read_from_file(&self.state).unwrap(),
            ram: &self.ram,
            generation_id: OnRestore::New,
            waits: false,
            time: GuestTime::Saved,
        };
        Machine::restore(Host::open().unwrap(), config, saved, &|| false)
    }
}

fn wait_for_writes(host: &FakeHost) {
    wait_for_writes_with(host, THREADS);
}

fn wait_for_writes_with(host: &FakeHost, threads: usize) {
    wait_until("the host has writes", || host.lock().blocked == threads);
}

/// All writes reached the disk once, and nothing is left but the flushes.
#[track_caller]
fn assert_written_once(host: &FakeHost) {
    let mut calls = host.calls();
    calls.retain(|&call| call != Call::Flush);
    calls.sort_unstable_by_key(|call| match call {
        Call::Write(position, _) => *position,
        other => panic!("{other:?}"),
    });
    let expected: Vec<_> = (0..WRITES)
        .map(|n| Call::Write(u64::from(n) * 512, 512))
        .collect();
    assert_eq!(calls, expected);
    let content = host.content();
    for n in 0..WRITES {
        let place = n as usize * 512;
        assert_eq!(content[place..][..4], (n + 1).to_le_bytes());
    }
}

/// Saves until the devices cannot stop within the limit. `begin` is before the I/O that does not
/// end. If it is too old, which can only happen on a busy host, a save is refused at once.
#[track_caller]
fn save_too_late(files: &Files, handle: &MachineHandle, begin: Instant) {
    // Longer than a pause of the vCPUs on a busy host. If it is still too short, the save has
    // failed before it reached the disk.
    let mut limit = Duration::from_millis(100);
    let devices = loop {
        match files.save(handle, limit).unwrap_err() {
            SaveError::Devices(NotStopped::Unfinished(devices)) => break devices,
            SaveError::Blocked(blockers) if begin.elapsed() >= IO_LIMIT => {
                let [blocker] = &blockers[..] else {
                    panic!("{blockers:?}");
                };
                assert_eq!(
                    (blocker.code, blocker.slot),
                    (Code::IoNotFinished, Some(SLOT.into()))
                );
                return assert_continues(files, handle);
            }
            error => assert!(limit < TIMEOUT, "{error}"),
        }
        limit *= 2;
    };
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].slot, SLOT.into());
    assert!(devices[0].since.is_some());
    assert_continues(files, handle);
}

/// The save has failed, and nothing else.
#[track_caller]
fn assert_continues(files: &Files, handle: &MachineHandle) {
    assert_eq!(handle.state(), VmState::Running);
    let state = SavedState::read_from_file(&files.state);
    assert!(state.is_err(), "there is a state");
}

/// Saves a VM whose guest has sent all writes, after the host has done only the first ones. The VM
/// is paused then.
fn save_during_writes(host: &Arc<FakeHost>) -> (Running, Files) {
    let _unblock = unblock_at_the_end(host);
    host.block();
    let running = Running::new(host, &host.disk(options()));
    wait_for_writes(host);
    let files = Files::new();
    thread::scope(|scope| {
        let save = scope.spawn(|| files.save(&running.handle, TIMEOUT).unwrap());
        // From then on, the device takes no other request.
        let device = running.view.device.lock().unwrap().upgrade().unwrap();
        wait_until("the devices stop", || device.io_for_test().wants_end());
        drop(device);
        host.unblock();
        save.join().unwrap();
    });
    let medium = host.lock();
    assert_eq!(medium.calls.len(), SAVED_CALLS);
    assert_eq!(medium.calls.last(), Some(&Call::Flush));
    drop(medium);
    assert!(
        host.durable() == host.content(),
        "a power failure loses data"
    );
    (running, files)
}

/// The same, and the VM has ended.
fn files_during_writes(host: &Arc<FakeHost>) -> Files {
    let (running, files) = save_during_writes(host);
    running.end();
    assert_eq!(host.lock().calls.len(), SAVED_CALLS);
    files
}

#[test]
fn a_restored_vm_does_the_writes_that_are_left() {
    for threads in THREAD_COUNTS {
        let host = FakeHost::new(DIRECT);
        let files = files_during_writes(&host);
        let (config, view) = with_disk(&host, &host.disk(options_with(threads)));
        let machine = files.restore(config).unwrap();
        let calls = host.lock().calls.len();
        assert_eq!(calls, SAVED_CALLS, "the disk was used before the start");
        let running = Running::with(machine, view, Point::Announced, |_| {});
        running.wait_for("D");
        assert_written_once(&host);
        running.end();
    }
}

/// Who gives a VM up during its start can continue with the old one, so the disk must not change.
/// This is also true for a reset, after which the guest begins again.
#[test]
fn a_vm_that_ends_or_is_reset_during_its_start_writes_nothing() {
    for (point, resets) in [
        (Point::Starting, false),
        (Point::Announced, false),
        (Point::Starting, true),
        (Point::Announced, true),
    ] {
        println!("{point:?} {resets}");
        let host = FakeHost::new(DIRECT);
        let files = files_during_writes(&host);
        let (config, view) = with_disk(&host, &host.disk(options()));
        let machine = files.restore(config).unwrap();
        let running = Running::with(machine, view.clone(), point, move |handle| {
            if resets {
                assert_eq!(handle.reset(), Ok(1));
            } else {
                assert!(handle.end());
            }
        });
        if resets {
            // The writes of the new guest come after the creation of its VM.
            running.wait_for("D");
            assert_eq!(*view.creations.lock().unwrap(), [SAVED_CALLS; 2]);
            running.end();
        } else {
            ended(&running.result);
            assert_eq!(view.text.len(), 0);
            assert_eq!(host.lock().calls.len(), SAVED_CALLS);
            // The data is still complete, so another VM can do the rest.
            let (config, view) = with_disk(&host, &host.disk(options()));
            let machine = files.restore(config).unwrap();
            let running = Running::with(machine, view, Point::Begun, |_| {});
            running.wait_for("D");
            assert_written_once(&host);
            running.end();
        }
    }
}

/// The VM and its I/O continue if the disk is too slow for the save.
#[test]
fn a_slow_disk_ends_a_save_and_not_the_vm() {
    for threads in THREAD_COUNTS {
        let host = FakeHost::new(DIRECT);
        let _unblock = unblock_at_the_end(&host);
        host.block();
        let begin = Instant::now();
        let running = Running::new(&host, &host.disk(options_with(threads)));
        wait_for_writes_with(&host, threads);
        let files = Files::new();
        for _ in 0..2 {
            save_too_late(&files, &running.handle, begin);
        }
        assert_eq!(host.lock().blocked, threads);
        host.unblock();
        running.wait_for("D");
        assert_written_once(&host);
        // Then a save is possible.
        files.save(&running.handle, TIMEOUT).unwrap();
        running.end();
    }
}

/// What the guest believes to be written has to survive a power failure before a save succeeds. If
/// that fails, only the save ends, and the guest learns the loss from its next flush.
#[test]
fn a_failed_flush_ends_a_save_and_not_the_vm() {
    for threads in THREAD_COUNTS {
        let host = FakeHost::new(DIRECT);
        let _unblock = unblock_at_the_end(&host);
        host.block();
        let disk = host.disk(options_with(threads));
        let running = Running::new(&host, &disk);
        wait_for_writes_with(&host, threads);
        host.lock().flush_errors.push_back(libc::EIO);
        let files = Files::new();
        let error = thread::scope(|scope| {
            let save = scope.spawn(|| files.save(&running.handle, TIMEOUT).unwrap_err());
            let device = running.view.device.lock().unwrap().upgrade().unwrap();
            wait_until("the devices stop", || device.io_for_test().wants_end());
            drop(device);
            host.unblock();
            save.join().unwrap()
        });
        let SaveError::Flush { slot, error } = &error else {
            panic!("{error}");
        };
        assert_eq!((*slot, Some(&**error)), (PCI_SLOT, disk.flush_error()));
        assert_continues(&files, &running.handle);
        running.wait_for("F");
        assert_written_once(&host);
        // The next one has the failure in its state. For the second one, the VM is still paused, and
        // has written nothing since then.
        for _ in 0..2 {
            let saved = files.save(&running.handle, TIMEOUT).unwrap();
            assert_eq!(saved.disks_not_flushed, [PCI_SLOT]);
        }
        assert_eq!(host.calls(), []);
        running.end();
    }
}

/// The flush fails long after somebody has given up, and nobody needs the files any more.
#[test]
fn a_failed_flush_does_not_hide_that_the_save_was_canceled() {
    let host = FakeHost::new(DIRECT);
    let running = Running::new(&host, &host.disk(options()));
    running.wait_for("D");
    host.lock().flush_errors.push_back(libc::EIO);
    let is_canceled = Rc::new(Cell::new(false));
    let for_hook = Rc::clone(&is_canceled);
    hook::set(Point::Withdrawn, move || for_hook.set(true));
    let files = Files::new();
    let save_files = SaveFiles {
        state: &files.state,
        ram: &files.ram,
    };
    let canceled = || is_canceled.get();
    let error = running.handle.save(&save_files, TIMEOUT, &canceled);
    let error = error.unwrap_err();
    assert!(is_canceled.get());
    assert!(matches!(error, SaveError::Canceled), "{error}");
    assert_continues(&files, &running.handle);
    // The error of the disk is not lost.
    let saved = files.save(&running.handle, TIMEOUT).unwrap();
    assert_eq!(saved.disks_not_flushed, [PCI_SLOT]);
    running.end();
}

/// The VM continues during a flush that the host does not end. A second save of a paused VM has no
/// reason for a flush.
#[test]
fn a_slow_flush_ends_a_save_and_not_the_vm() {
    let host = FakeHost::new(DIRECT);
    let _unblock = unblock_at_the_end(&host);
    let disk = host.disk(options());
    let (sender, waits) = channel();
    let running = Running::with_hook(&host, &disk, Point::LastVmExists, move |_| {
        let _ = sender.send(());
    });
    running.wait_for("D");
    let files = Files::new();
    files.save(&running.handle, TIMEOUT).unwrap();
    assert_eq!(host.calls().len(), WRITES as usize + 2);
    files.save(&running.handle, TIMEOUT).unwrap();
    assert_eq!(host.calls(), []);
    running.handle.resume(TIMEOUT).unwrap();

    let files = Files::new();
    host.block_flushes();
    let begin = Instant::now();
    for _ in 0..2 {
        save_too_late(&files, &running.handle, begin);
        // The thread of the disk can be later than the limit.
        wait_until("the flush", || host.lock().blocked == 1);
    }
    assert_eq!(running.handle.reset(), Ok(1));
    // As with I/O of the guest, the old VM exists until the end of the flush, and there is no new
    // one before that. The flush is too late to be an error of a save, but not of the disk.
    waits.recv_timeout(TIMEOUT).expect("the machine waits");
    assert_eq!(running.view.creations.lock().unwrap().len(), 1);
    assert_eq!(host.lock().calls, []);
    host.lock().flush_errors.push_back(libc::EIO);
    host.unblock();
    running.wait_for("DF");
    assert!(disk.flush_error().is_some());
    assert_written_once(&host);
    running.end();
}

/// The operator learns which device does not end, as with I/O of the guest, and can try again.
#[test]
fn a_reset_that_waits_too_long_for_a_flush_names_the_disk() {
    for threads in THREAD_COUNTS {
        let host = FakeHost::new(DIRECT);
        let _unblock = unblock_at_the_end(&host);
        let (mut config, view) = with_disk(&host, &host.disk(options_with(threads)));
        let (sender, events) = channel();
        config.on_event = Box::new(move |_, event| {
            let _ = sender.send(event);
        });
        let mut machine = Machine::new(Host::open().unwrap(), config).unwrap();
        machine.leave_timeout = Duration::from_millis(1);
        let running = Running::with(machine, view, Point::Begun, |_| {});
        running.wait_for("D");
        host.block_flushes();
        save_too_late(&Files::new(), &running.handle, Instant::now());
        wait_until("the flush", || host.lock().blocked == 1);
        assert_eq!(running.handle.reset(), Ok(1));
        let (mut machine, result) = running.result.recv_timeout(TIMEOUT).unwrap();
        let is_disk = |error: &_| matches!(error, MachineError::IoNotFinished { slots } if *slots == [PCI_SLOT]);
        let error = result.unwrap_err();
        assert!(is_disk(&error), "{error}");
        assert!(
            events
                .try_iter()
                .any(|event| event == Event::IoNotFinished { slot: PCI_SLOT })
        );
        let error = machine.wait_until_unused(Duration::ZERO).unwrap_err();
        assert!(is_disk(&error), "{error}");
        host.unblock();
        machine.wait_until_unused(TIMEOUT).unwrap();
    }
}

/// The flush has no result, but the VM has not ended.
#[test]
fn a_panic_during_a_flush_ends_a_save_and_not_the_vm() {
    let host = FakeHost::new(DIRECT);
    let running = Running::new(&host, &host.disk(options()));
    running.wait_for("D");
    host.lock().flush_panics = true;
    let files = Files::new();
    let error = files.save(&running.handle, TIMEOUT).unwrap_err();
    assert!(
        matches!(error, SaveError::Flush { slot: PCI_SLOT, .. }),
        "{error}"
    );
    assert_continues(&files, &running.handle);
    // Nobody can flush the disk any more (D-36), so no later save may succeed.
    let again = Files::new().save(&running.handle, Duration::from_millis(200));
    assert!(again.is_err());
    running.end();
}

/// The limit of a save is for everything together.
#[test]
fn a_flush_has_the_deadline_of_its_save() {
    let host = FakeHost::new(DIRECT);
    let running = Running::new(&host, &host.disk(options()));
    running.wait_for("D");
    let before = Instant::now();
    let paused = Arc::new(Mutex::new(None));
    let for_hook = Arc::clone(&paused);
    hook::set(Point::VcpusPaused, move || {
        *for_hook.lock().unwrap() = Some(Instant::now());
    });
    Files::new().save(&running.handle, TIMEOUT).unwrap();
    let paused = paused.lock().unwrap().expect("the save has paused the VM");
    let deadline = LAST_FLUSH.get().expect("there was a flush with a limit");
    assert!((before + TIMEOUT..=paused + TIMEOUT).contains(&deadline));
    running.end();
}

/// Whoever wanted the save does not have to wait for a slow disk to give up.
#[test]
fn a_save_can_be_canceled_during_its_flush() {
    let host = FakeHost::new(DIRECT);
    let _unblock = unblock_at_the_end(&host);
    let running = Running::new(&host, &host.disk(options()));
    running.wait_for("D");
    host.block_flushes();
    let files = Files::new();
    let save_files = SaveFiles {
        state: &files.state,
        ram: &files.ram,
    };
    let canceled = || host.lock().blocked == 1;
    let result = running.handle.save(&save_files, TIMEOUT, &canceled);
    let error = result.unwrap_err();
    assert!(matches!(error, SaveError::Canceled), "{error}");
    assert_continues(&files, &running.handle);
    host.unblock();
    files.save(&running.handle, TIMEOUT).unwrap();
    running.end();
}

/// Nobody waits for a flush at the end of the VM. Only the disk cannot be used again yet.
#[test]
fn a_vm_can_end_during_the_flush_of_a_save() {
    for threads in THREAD_COUNTS {
        let host = FakeHost::new(DIRECT);
        let _unblock = unblock_at_the_end(&host);
        let running = Running::new(&host, &host.disk(options_with(threads)));
        running.wait_for("D");
        host.block_flushes();
        let files = Files::new();
        let error = thread::scope(|scope| {
            let save = scope.spawn(|| files.save(&running.handle, TIMEOUT).unwrap_err());
            wait_until("the flush", || host.lock().blocked == 1);
            assert!(running.handle.end());
            save.join().unwrap()
        });
        assert!(
            matches!(error, SaveError::Operation(OperationError::Ended)),
            "{error}"
        );
        ended(&running.result);
        assert_eq!(host.lock().blocked, 1);
    }
}

/// Requests that wait for the operator would be lost, or the guest would wait forever.
#[test]
fn a_disk_that_waits_for_the_operator_prevents_a_save() {
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(DiskOptions {
        write_errors: WriteErrors::Wait,
        ..options()
    });
    host.lock().full = true;
    let running = Running::new(&host, &disk);
    wait_until("the disk waits", || disk.is_waiting());
    let files = Files::new();
    let error = files.save(&running.handle, TIMEOUT).unwrap_err();
    let SaveError::Blocked(blockers) = error else {
        panic!("{error}");
    };
    let is_expected = |b: &Blocker| b.code == Code::FailedIoHeld && b.slot == Some(SLOT.into());
    assert!(
        blockers.len() == 1 && is_expected(&blockers[0]),
        "{blockers:?}"
    );
    assert_eq!(running.handle.state(), VmState::Running);
    host.lock().full = false;
    // Some writes can still fail with the old error, and wait again.
    wait_until("nothing waits", || {
        disk.retry();
        running.view.text.len() > 0
    });
    running.wait_for("D");
    files.save(&running.handle, TIMEOUT).unwrap();
    running.end();
}

/// A disk pauses a restored VM like any other, also with requests from before the save.
#[test]
fn a_disk_pauses_a_restored_vm() {
    for threads in THREAD_COUNTS {
        let host = FakeHost::new(DIRECT);
        let (running, files) = save_during_writes(&host);
        running.end();
        host.lock().full = true;
        let disk = host.disk(DiskOptions {
            write_errors: WriteErrors::Pause,
            ..options_with(threads)
        });
        let (config, view) = with_disk(&host, &disk);
        let running = Running::with(files.restore(config).unwrap(), view, Point::Begun, |_| {});
        let reasons = || running.handle.status().pause_reasons;
        wait_until("the disk pauses the VM", || {
            reasons() == PauseReasons::DISK_ERROR
        });
        assert_eq!(running.handle.state(), VmState::Paused);
        assert_eq!(running.handle.failed_writes().waiting, [PCI_SLOT]);
        assert_eq!(running.view.text.len(), 0);
        host.lock().full = false;
        wait_until("the guest has all results", || {
            // Some writes can still fail with the old error, and pause the VM again.
            let _ = running
                .handle
                .resume_from(PauseReasons::DISK_ERROR, TIMEOUT);
            running.view.text.len() > 0
        });
        running.wait_for("D");
        running.end();
    }
}

/// The disk of the new host is healthy, but what was lost before the save stays lost. The guest
/// learns that again after each reset.
#[test]
fn a_failed_flush_survives_the_restore_and_the_resets() {
    let host = FakeHost::new(DIRECT);
    host.lock().flush_errors.push_back(libc::EIO);
    let running = Running::new(&host, &host.disk(options()));
    running.wait_for("F");
    let files = Files::new();
    files.save(&running.handle, TIMEOUT).unwrap();
    running.end();
    host.calls();

    let disk = host.disk(options());
    let (config, view) = with_disk(&host, &disk);
    let machine = files.restore(config).unwrap();
    assert_eq!(disk.flush_error(), None, "the restore can still fail");
    let running = Running::with(machine, view, Point::Begun, |_| {});
    wait_until("the VM runs", || running.handle.state() == VmState::Running);
    for (resets, text) in (1..).zip(["F", "FF", "FFF"]) {
        assert_eq!(running.handle.reset(), Ok(resets));
        running.wait_for(text);
        // The disk is never asked again, and the writes themselves succeed.
        assert!(!host.lock().calls.contains(&Call::Flush));
        assert_written_once(&host);
    }
    assert!(disk.flush_error().is_some());
    running.end();
}

/// The guest has done nothing, and the old VM continues with the same disk.
#[test]
fn a_restore_with_another_disk_changes_nothing() {
    let host = FakeHost::new(DIRECT);
    let (running, files) = save_during_writes(&host);
    let grown = host.disk(options());
    grown.set_size_for_test(256 * 512 + 512);
    let (config, view) = with_disk(&host, &grown);
    let error = files.restore(config).unwrap_err();
    let expected = "the size of the disk differs: it was 131072 bytes when the VM was saved, and \
                    is 131584 bytes now";
    assert!(error.to_string().contains(expected), "{error}");
    assert_eq!(view.text.len(), 0);
    assert_eq!(host.lock().calls.len(), SAVED_CALLS);
    running.handle.resume(TIMEOUT).unwrap();
    running.wait_for("D");
    assert_written_once(&host);
    running.end();
}

/// The restore reads the disk before anything else happens. If the content is another one, the saved
/// data and the disk are as they were.
#[test]
fn a_disk_with_another_content_is_refused_before_the_clocks_are_set() {
    let host = FakeHost::new(DIRECT);
    let files = files_during_writes(&host);
    let other = FakeHost::new(DIRECT);
    let (config, view) = with_disk(&other, &other.disk(options()));
    let mut machine = files.restore(config).unwrap();
    // If the disk is not refused, the guest never ends by itself.
    let handle = machine.handle();
    std::thread::spawn(move || {
        std::thread::sleep(TIMEOUT);
        handle.end();
    });
    let error = machine.run().unwrap_err();
    let MachineError::NotRestored(VmNotRestored::Pci(PciNotRestored::Device {
        slot: PCI_SLOT,
        error: DeviceNotRestored::OtherContent { .. },
    })) = &error
    else {
        panic!("{error}");
    };
    assert!(machine.handle().was_not_restored());
    assert_eq!(view.text.len(), 0);
    assert_eq!(other.calls(), []);

    // The time for the comparison does not make the clocks of the guest wrong.
    host.lock().content_delay = Duration::from_secs(3);
    let (mut config, view) = with_disk(&host, &host.disk(options()));
    let (sender, events) = channel();
    config.on_event = Box::new(move |_, event| drop(sender.send(event)));
    let saved = SavedVm {
        state: SavedState::read_from_file(&files.state).unwrap(),
        ram: &files.ram,
        generation_id: OnRestore::New,
        waits: false,
        time: GuestTime::REAL,
    };
    let machine = Machine::restore(Host::open().unwrap(), config, saved, &|| false).unwrap();
    let running = Running::with(machine, view, Point::Begun, |_| {});
    running.wait_for("D");
    let restored = events.try_iter().find_map(|event| match event {
        Event::Restored(restored) => Some(restored),
        _ => None,
    });
    let restored = restored.expect("there is an event");
    assert!(restored.advanced >= Duration::from_secs(3), "{restored:?}");
    assert!(
        restored.advance_delay < Duration::from_secs(3),
        "{restored:?}"
    );
    assert_written_once(&host);
    running.end();
}
