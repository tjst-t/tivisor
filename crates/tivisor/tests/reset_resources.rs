//! Resets do not use more and more resources of the host (S-L3).
//!
//! These tests look at the whole process, so each of them begins with [`alone`].

use std::alloc::{GlobalAlloc, Layout, System};
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

use tivisor::control::Event;
use tivisor::host::Host;
use tivisor::linux::Kernel;
use tivisor::machine::{BootSource, Config, End, Machine};
use tivisor::pci::PciRoot;
use tivisor::topology::Topology;
use tivisor::virtio::VirtioPci;
use tivisor::vm::{RamAllocation, Vm};

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/linux_events.rs"]
mod linux_events;
#[path = "common/measure.rs"]
mod measure;
#[path = "common/remote.rs"]
mod remote;
#[path = "common/stuck.rs"]
mod stuck;
#[path = "common/wait.rs"]
mod wait;
use boot::{kernel, reboot_initramfs};
use remote::{Output, Remote, TIMEOUT};

/// Counts how much is allocated. The memory of the process shows only whole pages, and whether
/// the allocator gives them back depends on where the allocations are.
struct Counter;

#[global_allocator]
static COUNTER: Counter = Counter;
static ALLOCATED: AtomicUsize = AtomicUsize::new(0);

// SAFETY: this passes everything on to the allocator of the system.
unsafe impl GlobalAlloc for Counter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATED.fetch_add(layout.size(), Ordering::Relaxed);
        // SAFETY: the caller guarantees the same.
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOCATED.fetch_add(layout.size(), Ordering::Relaxed);
        // SAFETY: the caller guarantees the same.
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, old: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        ALLOCATED.fetch_add(size, Ordering::Relaxed);
        ALLOCATED.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: the caller guarantees the same.
        unsafe { System.realloc(old, layout, size) }
    }
    unsafe fn dealloc(&self, old: *mut u8, layout: Layout) {
        ALLOCATED.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: the caller guarantees the same.
        unsafe { System.dealloc(old, layout) }
    }
}

/// How many more bytes may be allocated after all resets of a test. An event on its way to the
/// test needs a few KiB. A leak of 1 KiB in each reset is much more.
///
/// This is only about Rust code. Memory that the C library or its callers do not free is part of
/// the private memory of the process, for which [`Usage::check`] needs a much higher limit in a
/// short test: 8 MiB for 200 resets, so up to 40 KiB each time are not noticed. Only the long
/// test with Linux finds less.
const MORE_ALLOCATED: usize = 8 << 10;

/// What the process uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Usage {
    descriptors: usize,
    threads: usize,
    mappings: usize,
    /// Bytes that Rust code has allocated.
    allocated: usize,
    /// Private memory in KiB.
    private: usize,
    /// Shared memory in KiB, which is the RAM of guests. If this program is on a tmpfs, its own
    /// pages count too, but resets do not add any.
    shared: usize,
}

impl Usage {
    fn now() -> Self {
        let entries = |path| std::fs::read_dir(path).unwrap().count();
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let kib = |name| {
            let line = status.lines().find_map(|l| l.strip_prefix(name)).unwrap();
            line.trim().trim_end_matches(" kB").parse().unwrap()
        };
        Self {
            descriptors: entries("/proc/self/fd"),
            threads: entries("/proc/self/task"),
            mappings: std::fs::read_to_string("/proc/self/maps")
                .unwrap()
                .lines()
                .count(),
            allocated: ALLOCATED.load(Ordering::Relaxed),
            private: kib("RssAnon:"),
            shared: kib("RssShmem:"),
        }
    }

    /// Of a VM that runs, measured after each of several resets. A thread that has ended, and
    /// what it uses, can still be counted for a moment, but not each time.
    fn steady(resets: impl IntoIterator<Item = usize>, reset: impl FnMut(usize)) -> Self {
        let measured = resets.into_iter().map(reset).map(|()| Self::now());
        let least = measured.reduce(|a, b| Self {
            descriptors: a.descriptors.min(b.descriptors),
            threads: a.threads.min(b.threads),
            allocated: a.allocated.min(b.allocated),
            // These have no fixed value.
            ..b
        });
        least.unwrap()
    }

    /// Waits until what has ended is not counted any more.
    fn when_settled(before: Self) -> Self {
        let start = Instant::now();
        let mut now = Self::now();
        // A leak goes on while this waits. These numbers show how much there was until now.
        println!("before the wait: {now}");
        loop {
            let settled = (now.descriptors, now.threads) == (before.descriptors, before.threads)
                && now.allocated <= before.allocated + MORE_ALLOCATED;
            if settled || start.elapsed() > TIMEOUT {
                return now;
            }
            std::thread::sleep(Duration::from_millis(1));
            now = Self::now();
        }
    }

    /// Fails if there is more than before. `memory` is how much may be added, in KiB, to what
    /// the process has of the host.
    fn check(self, before: Self, memory: usize) {
        println!("before: {before}\nafter:  {self}");
        assert_eq!(self.descriptors, before.descriptors);
        assert_eq!(self.threads, before.threads);
        // The allocator can add a few, one for each arena.
        assert!(self.mappings <= before.mappings + 20);
        assert!(self.allocated <= before.allocated + MORE_ALLOCATED);
        assert!(self.private <= before.private + memory);
        assert!(self.shared <= before.shared + memory);
    }
}

impl fmt::Display for Usage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} descriptors, {} threads, {} mappings, {} bytes allocated, \
             {} KiB private, {} KiB shared",
            self.descriptors,
            self.threads,
            self.mappings,
            self.allocated,
            self.private,
            self.shared
        )
    }
}

/// Waits until no other test of this file runs. Its threads, files and RAM would count too.
fn alone() -> MutexGuard<'static, ()> {
    static RUNNING: Mutex<()> = Mutex::new(());
    // A test that failed says so itself.
    RUNNING.lock().unwrap_or_else(PoisonError::into_inner)
}

fn load() -> String {
    std::fs::read_to_string("/proc/loadavg").unwrap()
}

/// Resets in all ways, with a RAM that is partly in use, and with devices that each have a
/// thread, which refers to the RAM and the VM.
#[test]
fn resets_do_not_use_more_and_more_resources() {
    let _alone = alone();
    const RESETS: usize = 200;
    let extra = Box::new(|vm: &Vm, root: &mut PciRoot, _: &mut _| {
        for slot in 1..=4 {
            root.add(slot, VirtioPci::rng(vm)?)?;
        }
        vm.write_ram(0x100_0000 + 0x10_0000, &vec![1; 1 << 20])?;
        Ok(())
    });
    let mut guest = Remote::start(Remote::create(4, 0, extra));
    guest.wait_for_start();
    let mut reset = |n: usize| {
        match n % 40 {
            // Not more, because the guest would have to wait.
            0 => guest.last_out8(0xcf9, 0x06),
            20 => guest.triple_fault(),
            _ => {
                guest.handle.reset().unwrap();
            }
        }
        guest.wait_for_start();
        // Otherwise, the events that nobody has read would count.
        while guest.events.try_recv().is_ok() {}
    };
    // The allocator and the stacks need some time to reach their size.
    (1..10).for_each(&mut reset);
    let before = Usage::steady(10..20, &mut reset);
    (20..20 + RESETS).for_each(&mut reset);
    let after = Usage::when_settled(before);
    // 1 MiB that is left over each time would be 200 MiB.
    after.check(before, 8 << 10);
    guest.handle.end();
    assert_eq!(guest.join().1.unwrap(), End::Requested);
}

/// Linux with 4 vCPUs restarts itself. This takes several minutes. Run it with
/// `cargo test --release --test reset_resources -- --ignored --nocapture linux`.
#[test]
#[ignore = "takes several minutes"]
fn linux_restarts_for_a_long_time() {
    let _alone = alone();
    let resets = std::env::var("TIVISOR_RESETS").map_or(300, |n| n.parse().unwrap());
    // Until then, the allocator reaches its size.
    const FIRST: usize = 50;
    assert!(resets >= 2 * FIRST, "too few to see whether it grows");
    let (sender, events) = mpsc::channel();
    let output = Output::default();
    // More than the text of one boot, so that this is allocated only once.
    const OUTPUT: usize = 1 << 20;
    output.0.lock().unwrap().reserve(OUTPUT);
    let boot = BootSource::Kernel(Kernel {
        image: kernel(),
        initramfs: reboot_initramfs(),
        command_line: b"console=ttyS0 panic=-1".to_vec(),
    });
    let mut config = Config::new(Topology::one_package(4), 256 << 20, boot, Duration::ZERO);
    config.serial = Box::new(output.clone());
    config.on_event = Box::new(move |_, event| {
        // The second one depends on the host.
        if !matches!(
            event,
            Event::Started { .. } | Event::NewGenerationId(_) | Event::HugePagesMissing(_)
        ) {
            sender.send(event).unwrap();
        }
    });
    let mut machine = Machine::new(Host::open().unwrap(), config).unwrap();
    let handle = machine.handle();
    let thread = std::thread::spawn(move || machine.run());
    let start = Instant::now();
    let mut before = None;
    for n in 1..=resets {
        let event = linux_events::next(&events, &output);
        let last = String::from_utf8_lossy(&output.0.lock().unwrap()).into_owned();
        assert!(
            matches!(event, Ok(Event::Reset(_))),
            "{n}: {event:?}\n{last}"
        );
        assert!(
            boot::program_output(&last).contains(&format!("....{}", boot::READY)),
            "{n}:\n{last}"
        );
        // Neither this copy nor new text may count as memory.
        assert!(last.len() <= OUTPUT, "{} bytes of output", last.len());
        drop(last);
        output.clear();
        // At this moment there is no VM, or the next one is being built.
        if n == 10 || n % FIRST == 0 || n == resets {
            // Wait for the same state each time: the kernel has begun to print.
            let wait = Instant::now();
            while output.0.lock().unwrap().is_empty() {
                assert!(wait.elapsed() < TIMEOUT);
                std::thread::sleep(Duration::from_millis(1));
            }
            let usage = Usage::now();
            println!("{n} resets in {:?}: {usage}", start.elapsed());
            if n >= FIRST {
                before.get_or_insert(usage);
            }
        }
    }
    let before = before.unwrap();
    let after = Usage::when_settled(before);
    // How much of its RAM the guest has used depends on the moment.
    after.check(before, 256 << 10);
    // Also finds what was not allocated by Rust code. Less than 1 KiB for each reset.
    let growth = after.private.saturating_sub(before.private);
    assert!(growth <= (resets - FIRST) / 2, "{growth} KiB");
    println!("load: {}", load());
    handle.end();
    assert_eq!(wait::join(thread, TIMEOUT).unwrap(), End::Requested);
}

/// Measures the time from the request in the guest to the first instruction after it. Run
/// it with
/// `TIVISOR_MEASURE=1 cargo test --release --test reset_resources -- --ignored --nocapture measure`.
#[test]
#[ignore = "only measures"]
fn measure_the_time_of_a_reset() {
    if !measure::wanted() {
        return;
    }
    let _alone = alone();
    println!("load: {}", load());
    let size = kernel().len();
    use RamAllocation::{OnDemand, Prepared};
    for (vcpus, ram, used, allocation) in [
        (1, 256 << 20, 0, OnDemand),
        (4, 256 << 20, 0, OnDemand),
        (16, 256 << 20, 0, OnDemand),
        (64, 256 << 20, 0, OnDemand),
        (4, 4 << 30, 0, OnDemand),
        (4, 4 << 30, 1 << 30, OnDemand),
        (4, 256 << 20, 0, Prepared),
        (4, 1 << 30, 0, Prepared),
        (4, 4 << 30, 0, Prepared),
    ] {
        let mut times = Vec::new();
        let (mut checked, mut huge) = (0, 0);
        // Preparing the RAM takes longer.
        let machines = if allocation == Prepared { 2 } else { 5 };
        for _ in 0..machines {
            let filling = Arc::new(Mutex::new(Duration::ZERO));
            let filled = Arc::clone(&filling);
            let extra: remote::Extra = Box::new(move |vm, _, _| {
                // Memory that the old guest has used has to be freed.
                let start = Instant::now();
                let part = vec![1; 16 << 20];
                for i in 0..used >> 24 {
                    vm.write_ram((64 << 20) + (i << 24), &part)?;
                }
                *filled.lock().unwrap() = start.elapsed();
                Ok(())
            });
            let mut guest = Remote::start(Remote::create_with(vcpus, extra, |config| {
                config.ram = ram;
                config.ram_allocation = allocation;
                // As large as Linux.
                let mut image = remote::image();
                assert!(image.len() < size);
                image.resize(size, 1);
                let paragraphs = ((size - 3 * 512) / 16) as u32;
                image[0x1f4..0x1f8].copy_from_slice(&paragraphs.to_le_bytes());
                config.boot = BootSource::Kernel(Kernel::new(image));
            }));
            guest.wait_for_start();
            // Later ones would have to wait.
            for _ in 0..9 {
                let request = Instant::now();
                guest.last_out8(0xcf9, 0x06);
                let time = guest.wait_for_start() - request;
                times.push(time - *filling.lock().unwrap());
                let status = guest.handle.ram_status();
                checked += status.checked;
                huge += status.checked_huge;
            }
            guest.handle.end();
            guest.join().1.unwrap();
        }
        times.sort_unstable();
        println!(
            "{vcpus} vCPUs, {} MiB RAM {allocation:?}, {} MiB used: median {:?}, 90 % {:?}, longest {:?}, \
             {} % of the checked RAM in 2 MiB pages",
            ram >> 20,
            used >> 20,
            times[times.len() / 2],
            times[times.len() * 9 / 10],
            times.last().unwrap(),
            100 * huge / checked
        );
    }
    println!("load: {}", load());
}
