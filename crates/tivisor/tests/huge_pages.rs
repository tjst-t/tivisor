//! 2 MiB pages for the RAM of a VM over its resets (D-11).

use std::os::unix::fs::MetadataExt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tivisor::control::Event;
use tivisor::machine::End;
use tivisor::vm::RamAllocation;

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/remote.rs"]
mod remote;
use remote::{RAM, Remote, TIMEOUT, nothing};

/// These tests look at the memory of the whole process.
fn alone() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Sums a value of the mappings of guest RAM, in bytes. Unlike the numbers in
/// `/proc/self/status`, these are exact.
fn ram_memory(name: &str) -> u64 {
    let text = std::fs::read_to_string("/proc/self/smaps").unwrap();
    let (mut is_ram, mut kib) = (false, 0);
    for line in text.lines() {
        let first = line.split(' ').next().unwrap();
        if !first.ends_with(':') {
            is_ram = line.contains("memfd:tivisor-ram");
        } else if is_ram && first == name {
            let value = line[name.len()..].trim().trim_end_matches(" kB");
            kib += value.parse::<u64>().unwrap();
        }
    }
    kib << 10
}

/// The memory that the file of the guest RAM has, in bytes.
///
/// This is exact, even while the kernel moves pages. The mapping is not: if the kernel moves a
/// page of 2 MiB, or fails to combine small ones because one is in use, the pages stay in the
/// file, but the page table can lose them until the next access. `Rss` is then smaller.
fn allocated_ram() -> u64 {
    let descriptors = std::fs::read_dir("/proc/self/fd").unwrap();
    // Those of other tests can be closed at any time.
    let links = descriptors.filter_map(|d| {
        let path = d.unwrap().path();
        Some((std::fs::read_link(&path).ok()?, path))
    });
    let mut files = links.filter(|(name, _)| name.to_string_lossy().contains("memfd:tivisor-ram"));
    let (_, path) = files.next().expect("the RAM is a file");
    assert!(files.next().is_none(), "there is only one VM");
    path.metadata().unwrap().blocks() * 512
}

fn ram_events(guest: &Remote) -> usize {
    let events = guest.events.try_iter();
    events
        .filter(|(event, _)| matches!(event, Event::HugePagesMissing(_)))
        .count()
}

/// The host can have too few free 2 MiB pages for a moment. This test therefore accepts what
/// the kernel gave, if the status says the same. Tests with less memory insist on all pages.
///
/// The kernel can also move or split a page after the status was made. The two then differ, so the
/// VM is reset and compared again. The amount of memory must be right each time.
#[test]
fn every_reset_prepares_the_ram_again() {
    let _alone = alone();
    let (machine, parts) = Remote::create_with(1, nothing(), |config| {
        config.ram_allocation = RamAllocation::Prepared;
    });
    let mut guest = Remote::start((machine, parts));
    let mut missing = false;
    let mut is_as_the_status_says = |guest: &mut Remote| {
        guest.wait_for_start();
        let status = guest.handle.ram_status();
        assert_eq!(status.allocation, RamAllocation::Prepared);
        assert_eq!(status.checked, RAM);
        assert_eq!(allocated_ram(), RAM, "{status:?}");
        missing |= !status.check_passed();
        if let Some(error) = &status.error {
            // A page in use, no free page, or the limit of a cgroup.
            let errors = ["error 11)", "error 12)", "error 16)"];
            assert!(errors.iter().any(|e| error.ends_with(e)), "{status:?}");
        }
        let huge = ram_memory("ShmemPmdMapped:");
        let is_same = huge == status.checked_huge;
        // Without an error, all pages were combined, so one has changed since then.
        let is_complete = status.check_passed() || status.error.is_some();
        if !(is_same && is_complete) {
            let mapped = ram_memory("Rss:");
            println!("{huge} bytes in 2 MiB pages, {mapped} mapped, but {status:?}");
        }
        is_same && is_complete
    };
    let resets: [fn(&mut Remote); 4] = [
        |_| (),
        |guest| guest.last_out8(0xcf9, 0x06),
        |guest| {
            guest.handle.reset().unwrap();
        },
        |guest| guest.triple_fault(),
    ];
    let mut all_attempts = Vec::new();
    for (at, reset) in resets.into_iter().enumerate() {
        reset(&mut guest);
        let mut attempts = 1;
        while !is_as_the_status_says(&mut guest) {
            assert!(
                attempts < 50,
                "after reset {at}, the status was always wrong"
            );
            attempts += 1;
            // The first start cannot be repeated.
            let again = if at == 0 { resets[2] } else { reset };
            again(&mut guest);
        }
        all_attempts.push(attempts);
    }
    println!("attempts until the status was right, for each reset: {all_attempts:?}");
    assert!(guest.handle.end());
    assert_eq!(ram_events(&guest), usize::from(missing));
    assert_eq!(guest.join().1.unwrap(), End::Requested);
}

/// Forbids 2 MiB pages for a process, whatever the settings of the host are. This test
/// therefore runs itself in another one.
#[test]
fn a_vm_without_2_mib_pages_runs_and_warns_once() {
    const INNER: &str = "TIVISOR_TEST_INNER";
    if std::env::var_os(INNER).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture"])
            .arg("a_vm_without_2_mib_pages_runs_and_warns_once")
            .env(INNER, "1")
            .output()
            .unwrap();
        let errors = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{errors}");
        // Without a test of this name, the process would also succeed.
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains("test result: ok. 1 passed"), "{text}");
        return;
    }
    // SAFETY: the call has no memory operand.
    assert_eq!(
        unsafe { libc::prctl(libc::PR_SET_THP_DISABLE, 1, 0, 0, 0) },
        0
    );
    // The guest itself uses almost nothing. Without 2 MiB pages, each page that was forgotten is
    // missing in the file.
    // Several threads prepare the larger RAM.
    const LARGE: u64 = 1 << 30;
    for (allocation, ram, checked, allocated) in [
        (RamAllocation::OnDemand, RAM, 2 << 20, 0..RAM / 16),
        (RamAllocation::Prepared, RAM, RAM, RAM..RAM + 1),
        (RamAllocation::Prepared, LARGE, LARGE, LARGE..LARGE + 1),
    ] {
        let (machine, parts) = Remote::create_with(1, nothing(), |config| {
            config.ram = ram;
            config.ram_allocation = allocation;
        });
        // Known before the VM runs.
        let status = machine.handle().ram_status();
        assert_eq!((status.checked, status.checked_huge), (checked, 0));
        assert!(!status.check_passed());
        let mut guest = Remote::start((machine, parts));
        for _ in 0..3 {
            guest.wait_for_start();
            assert_eq!(guest.handle.ram_status(), status);
            let bytes = allocated_ram();
            assert!(allocated.contains(&bytes), "{allocation:?}: {bytes}");
            guest.handle.reset().unwrap();
        }
        guest.wait_for_start();
        let (first, _) = guest.events.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(first, Event::HugePagesMissing(status));
        assert_eq!(ram_events(&guest), 0, "{allocation:?}");
        guest.handle.end();
        assert_eq!(guest.join().1.unwrap(), End::Requested);
    }
}

/// The request arrives while the RAM of the next VM is allocated.
#[test]
fn the_end_does_not_wait_until_the_ram_is_prepared() {
    // Several threads prepare it.
    const LARGE: u64 = 1 << 30;
    let _alone = alone();
    // On a busy host, this test can be too late, but the end must work even then.
    for attempt in 1.. {
        assert!(attempt <= 20, "the RAM was always ready first");
        let vms = Arc::new(Mutex::new(0));
        let created = Arc::clone(&vms);
        let extra: remote::Extra = Box::new(move |_, _, _| {
            *created.lock().unwrap() += 1;
            Ok(())
        });
        let mut guest = Remote::start(Remote::create_with(1, extra, |config| {
            config.ram = LARGE;
            config.ram_allocation = RamAllocation::Prepared;
        }));
        guest.wait_for_start();
        guest.handle.reset().unwrap();
        let start = Instant::now();
        let used = || ram_memory("Rss:");
        // First the old RAM disappears.
        while used() > LARGE / 2 && *vms.lock().unwrap() == 1 {
            assert!(start.elapsed() < TIMEOUT);
            std::thread::sleep(Duration::from_micros(100));
        }
        while used() < LARGE / 16 && *vms.lock().unwrap() == 1 {
            assert!(start.elapsed() < TIMEOUT);
            std::thread::sleep(Duration::from_micros(100));
        }
        guest.handle.end();
        let (_, result, _) = guest.join();
        assert_eq!(result.unwrap(), End::Requested);
        assert_eq!(ram_memory("Rss:"), 0);
        if *vms.lock().unwrap() == 1 {
            break;
        }
    }
}
