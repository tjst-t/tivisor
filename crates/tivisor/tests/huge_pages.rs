//! 2 MiB pages for the RAM of a VM over its resets (D-11).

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

fn ram_events(guest: &Remote) -> usize {
    let events = guest.events.try_iter();
    events
        .filter(|(event, _)| matches!(event, Event::HugePagesMissing(_)))
        .count()
}

/// The host can have too few free 2 MiB pages for a moment. This test therefore accepts what
/// the kernel gave, if the status says the same. Tests with less memory insist on all pages.
#[test]
fn every_reset_prepares_the_ram_again() {
    let _alone = alone();
    let (machine, parts) = Remote::create_with(1, nothing(), |config| {
        config.ram_allocation = RamAllocation::Prepared;
    });
    let mut guest = Remote::start((machine, parts));
    let mut missing = false;
    for reset in 0..4 {
        guest.wait_for_start();
        let status = guest.handle.ram_status();
        assert_eq!(status.allocation, RamAllocation::Prepared);
        assert_eq!(status.checked, RAM);
        assert_eq!(ram_memory("Rss:"), RAM);
        assert_eq!(ram_memory("ShmemPmdMapped:"), status.checked_huge);
        if !status.check_passed() {
            missing = true;
            // A page in use, no free page, or the limit of a cgroup.
            let error = status.error.as_deref().unwrap_or_default();
            let errors = ["error 11)", "error 12)", "error 16)"];
            let shortage = errors.iter().any(|e| error.ends_with(e));
            assert!(shortage, "{status:?}");
        }
        match reset {
            0 => guest.last_out8(0xcf9, 0x06),
            1 => guest.handle.reset().unwrap(),
            2 => guest.triple_fault(),
            _ => assert!(guest.handle.end()),
        }
    }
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
    for (allocation, checked) in [
        (RamAllocation::OnDemand, 2 << 20),
        (RamAllocation::Prepared, RAM),
    ] {
        let (machine, parts) = Remote::create_with(1, nothing(), |config| {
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
    const LARGE: u64 = 512 << 20;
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
