//! Machines that start from firmware.

#![allow(dead_code, reason = "no test file uses everything")]

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use tivisor::control::Event;
use tivisor::machine::{Config, End, Machine, MachineError, MachineHandle};
use tivisor::virtio::{Disk, DiskOptions};

use super::stuck::{Patience, Threads};

/// What the firmware prints if no disk has a boot loader. It then waits for a key.
pub const NO_BOOT_OPTION: &str = "No bootable option or device was found";

/// The firmware from `scripts/build-firmware.sh`.
pub fn firmware() -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.tmp/firmware/OVMF.fd");
    fs::read(&path).unwrap_or_else(|e| {
        panic!(
            "cannot read {}: {e}\nRun scripts/build-firmware.sh first.",
            path.display()
        )
    })
}

/// An image of 4 MiB that starts with this code, which is in the last 4 KiB and in real mode.
pub fn image_with(code: &[u8]) -> Vec<u8> {
    const LAST_64_KIB: usize = 0x3f_0000;
    let mut image = vec![0xf4; 0x40_0000];
    let mut put = |offset: usize, data: &[u8]| {
        image[offset..offset + data.len()].copy_from_slice(data);
    };
    put(0, &0x1234_5678u32.to_le_bytes());
    // The descriptor table: size, address, and after it the empty descriptor and the data segment.
    put(LAST_64_KIB + 0xe000, &[0x0f, 0, 0x10, 0xe0, 0xff, 0xff]);
    put(LAST_64_KIB + 0xe010, &[0; 8]);
    put(
        LAST_64_KIB + 0xe018,
        &0x00cf_9300_0000_ffffu64.to_le_bytes(),
    );
    put(LAST_64_KIB + 0xf000, code);
    // The reset vector: a jump to 0xf000.
    put(LAST_64_KIB + 0xfff0, &[0xe9, 0x0d, 0xf0]);
    image
}

/// A disk of 1 MiB that contains only zeros. Its file has no name any more.
pub fn empty_disk() -> Disk {
    disk(|path| File::create_new(path).unwrap().set_len(1 << 20).unwrap())
}

/// The disk whose file `create` makes. The file has no name any more.
pub fn disk(create: impl FnOnce(&Path)) -> Disk {
    Disk::new(disk_file(create).into(), DiskOptions::default()).unwrap()
}

/// The open file of [`disk`].
pub fn disk_file(create: impl FnOnce(&Path)) -> File {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let number = NEXT.fetch_add(1, Ordering::Relaxed);
    let name = format!("tivisor-uefi-{}-{number}", std::process::id());
    let path = std::env::temp_dir().join(name);
    create(&path);
    let mut options = OpenOptions::new();
    let options = options.read(true).write(true);
    let file = options.custom_flags(libc::O_DIRECT).open(&path);
    fs::remove_file(&path).unwrap();
    file.unwrap()
}

/// What the guest has written to COM1.
#[derive(Clone, Default)]
pub struct Output(Arc<Mutex<Vec<u8>>>);

impl Output {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }

    /// Forgets everything before the last `text`, so that a long test does not read it each time.
    #[track_caller]
    pub fn forget_before_last(&self, text: &str) {
        let mut all = self.0.lock().unwrap();
        let mut parts = all.windows(text.len());
        let start = parts.rposition(|part| part == text.as_bytes()).unwrap();
        all.drain(..start);
    }
}

impl Write for Output {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A machine that runs on a thread of its own.
pub struct Running {
    pub handle: MachineHandle,
    pub output: Output,
    events: Arc<Mutex<Vec<Event>>>,
    thread: JoinHandle<(Machine, Result<End, MachineError>)>,
}

impl Running {
    /// `create` makes the machine on its thread, so that restrictions can begin before that.
    pub fn new(
        mut config: Config,
        create: impl FnOnce(Config) -> Machine + Send + 'static,
    ) -> Self {
        let output = Output::default();
        config.serial = Box::new(output.clone());
        let events = Arc::new(Mutex::new(Vec::new()));
        let all = Arc::clone(&events);
        let mut on_event = config.on_event;
        config.on_event = Box::new(move |boot, event| {
            all.lock().unwrap().push(event.clone());
            on_event(boot, event);
        });
        let (sender, handle) = std::sync::mpsc::channel();
        let thread = thread::spawn(move || {
            let mut machine = create(config);
            sender.send(machine.handle()).unwrap();
            let result = machine.run();
            (machine, result)
        });
        let handle = handle.recv().expect("the machine was not created");
        Self {
            handle,
            output,
            events,
            thread,
        }
    }

    /// Waits until the guest has printed `text` so many times. Only a guest that has CPUs and does
    /// not get further fails the test.
    #[track_caller]
    pub fn wait_for(&self, text: &str, count: usize) {
        self.wait_until(&format!("{text:?} number {count}"), |output| {
            output.matches(text).count() >= count
        });
    }

    /// The same until `is_there` is true for all of the output.
    #[track_caller]
    pub fn wait_until(&self, what: &str, is_there: impl Fn(&str) -> bool) {
        let mut threads = vcpus();
        let mut patience = Patience::new(&threads, Duration::from_secs(120));
        while !is_there(&self.output.text()) {
            let result = self.handle.result();
            assert!(
                result.is_none(),
                "{result:?} {:?}:\n{}",
                self.handle.reset_statistics(),
                self.output.text()
            );
            // Each call reads a new share of the time without a CPU. Over a few milliseconds, that
            // is often zero although the vCPUs wait, because it only grows when they get a CPU.
            if patience.last.0.elapsed() >= Patience::INTERVAL {
                let now = vcpus();
                patience.change(&threads, &now);
                threads = now;
                assert!(
                    !patience.is_over(&threads),
                    "no {what}:\n{}",
                    self.output.text()
                );
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits until the guest has had CPUs for so long, or has nothing to do.
    pub fn run_for(&self, time: Duration) {
        let threads = vcpus();
        let mut patience = Patience::new(&threads, time);
        while !patience.is_over(&threads) {
            thread::sleep(Duration::from_millis(100));
        }
    }

    /// The events until now that are about BARs without a usable address.
    pub fn bar_events(&self) -> Vec<Event> {
        let events = self.events.lock().unwrap();
        let is_about_bars =
            |e: &&Event| matches!(e, Event::BarsNotAssigned { .. } | Event::BarHidden(_));
        events.iter().filter(is_about_bars).cloned().collect()
    }

    /// Ends the VM and returns the machine. All BARs must have had usable addresses.
    #[track_caller]
    pub fn end(self) -> Machine {
        let events = self.bar_events();
        assert!(events.is_empty(), "{events:?}");
        self.end_with_bar_events()
    }

    /// The same if the test has looked at [`Self::bar_events`].
    pub fn end_with_bar_events(self) -> Machine {
        self.handle.end();
        let (machine, result) = self.thread.join().unwrap();
        assert_eq!(result.unwrap(), End::Requested);
        machine
    }
}

/// The threads of all vCPUs in this process.
fn vcpus() -> Threads {
    let threads = fs::read_dir("/proc/self/task").unwrap();
    let ids = threads.filter_map(|thread| {
        let thread = thread.ok()?;
        let name = fs::read_to_string(thread.path().join("comm")).ok()?;
        let id = thread.file_name().to_str()?.parse().ok()?;
        name.starts_with("vcpu-").then_some(id)
    });
    Threads::of(ids)
}
