//! The restrictions of the whole process (D-41), as far as they need no process of its own.

use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use tivisor::host::Host;
use tivisor::isolation::{Isolation, Uses};
use tivisor::machine::End;
use tivisor::virtio::{DeviceThread, VirtioPci};

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/remote.rs"]
mod remote;
use remote::{Remote, TIMEOUT};

fn descriptors() -> usize {
    std::fs::read_dir("/proc/self/fd").unwrap().count()
}

/// Each reset creates a VM without opening a file, and closes everything of the old one.
///
/// Only a thread and those that it creates are restricted. This one counts the descriptors.
#[test]
fn resets_are_possible_and_leave_no_descriptors() {
    const RESETS: usize = 1000;
    let (sender, resets) = mpsc::channel();
    let machine = thread::spawn(move || {
        let isolation = Isolation::begin(&Uses::default()).unwrap();
        let mut host = Host::open().unwrap();
        isolation.restrict(&mut host).unwrap();
        let error = std::fs::File::open("/dev/null").unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EACCES));

        let extra: remote::Extra = Box::new(|vm, root, _| {
            root.add(1, VirtioPci::rng(vm, &DeviceThread::new()?)?)?;
            Ok(())
        });
        let mut guest = Remote::start(Remote::create_on(host, 2, extra, |_| {}));
        guest.wait_for_start();
        for n in 0..RESETS {
            // The guest would have to wait after some.
            guest.handle.reset().unwrap();
            guest.wait_for_start();
            sender.send(n).unwrap();
        }
        guest.handle.end();
        assert_eq!(guest.join().1.unwrap(), End::Requested);
        // The rest of the process ends in the normal way.
    });
    // One that is about to be closed can be counted, but not each time.
    let mut fewest = usize::MAX;
    for n in resets.iter().take(20) {
        fewest = fewest.min(descriptors());
        assert!(n < RESETS);
    }
    let mut most = 0;
    for n in &resets {
        if n >= RESETS / 2 {
            most = most.max(descriptors());
        }
    }
    machine.join().unwrap();
    println!("{fewest} descriptors at first, then up to {most}");
    // Between two VMs, there are fewer. Not even one of each fiftieth VM is left.
    assert!(most < fewest + 10, "{fewest} {most}");
    let start = Instant::now();
    while descriptors() >= fewest {
        assert!(start.elapsed() < TIMEOUT, "the VM still has descriptors");
        thread::sleep(Duration::from_millis(1));
    }
}
