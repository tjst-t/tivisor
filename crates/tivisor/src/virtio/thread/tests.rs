use std::sync::Weak;
use std::sync::atomic::AtomicUsize;
use std::time::{Duration, Instant};

use super::*;
use crate::filter::Evaluate;
use crate::lists;

const EPOLL: RawFd = 6;
const TAP: RawFd = 7;
const VM: RawFd = 8;

fn both() -> [Allowed; 2] {
    [
        allowed(EPOLL, Some(VM)),
        allowed_for_nic(EPOLL, TAP, Some(VM)),
    ]
}

#[test]
fn the_lists_are_known() {
    let names = [(EPOLL, "EPOLL"), (VM, "VM")];
    lists::check("virtio", &allowed(EPOLL, Some(VM)), &names);
    let names = [(EPOLL, "EPOLL"), (TAP, "TAP"), (VM, "VM")];
    lists::check("virtio-nic", &allowed_for_nic(EPOLL, TAP, Some(VM)), &names);
}

/// Other devices of the same VM have files with other numbers.
#[test]
fn a_thread_uses_only_the_files_of_its_device() {
    let [device, nic] = both();
    // Every thread can write an error to file 2.
    for file in 3..20 {
        let permits = |list: &Allowed, call| list.permits(call, [file as u64, 0, 3]);
        for call in [libc::SYS_readv, libc::SYS_writev] {
            assert_eq!(permits(&nic, call), file == TAP);
            assert!(!permits(&device, call));
        }
        for list in [&nic, &device] {
            assert_eq!(permits(list, libc::SYS_epoll_wait), file == EPOLL);
        }
        for call in [
            libc::SYS_read,
            libc::SYS_pwritev,
            libc::SYS_preadv,
            libc::SYS_sendmsg,
        ] {
            assert!(!permits(&nic, call) && !permits(&device, call));
        }
    }
}

#[test]
fn the_process_has_all_calls_for_a_nic() {
    let [_, nic] = both();
    crate::isolation::tests::check_list_of_nics(&nic, false);
}

/// With the same descriptor, the other operations of a VM would be possible.
#[test]
fn the_only_operation_of_the_vm_is_a_message() {
    for list in both() {
        for (operation, expected) in [
            (0x4020_aea5, true),  // KVM_SIGNAL_MSI
            (0x4020_aea4, false), // the next lower number
            (0x4020_ae46, false), // KVM_SET_USER_MEMORY_REGION
            (0xae41, false),      // KVM_CREATE_VCPU
            (0, false),
        ] {
            for file in [VM, VM + 1, TAP] {
                let is_allowed = list.permits(libc::SYS_ioctl, [file as u64, operation, 0]);
                assert_eq!(is_allowed, expected && file == VM, "{operation:#x}");
            }
        }
    }
}

/// Looks at the files of its thread while it still runs, although their owner is gone.
struct Looks {
    signal: Weak<OwnedFd>,
    tap: Option<Weak<DeviceFile>>,
    /// Lets the first turn begin and then continue.
    began: std::sync::mpsc::Sender<()>,
    all_open: Arc<AtomicBool>,
}

impl Work for Looks {
    fn run(&self) -> bool {
        self.began.send(()).unwrap();
        // The owner does everything that it can without the end of this thread.
        std::thread::sleep(Duration::from_millis(200));
        let has_tap = self.tap.as_ref().is_none_or(|tap| tap.strong_count() > 0);
        let all_open = has_tap && self.signal.strong_count() > 0;
        self.all_open.store(all_open, Ordering::SeqCst);
        false
    }
}

/// Counts its turns.
struct Counts(AtomicUsize);

impl Work for Counts {
    fn run(&self) -> bool {
        self.0.fetch_add(1, Ordering::SeqCst);
        false
    }
}

/// Nobody reads the signals, so the thread must not wake up for an old one again.
#[test]
fn each_signal_wakes_the_thread_only_once() {
    let (signal, device) = (
        Signal::new().unwrap(),
        Arc::new(Counts(AtomicUsize::new(0))),
    );
    let thread = DeviceThread::start(Arc::clone(&device) as _, signal.clone(), None, None);
    let _thread = thread.unwrap();
    for turns in 1..=3 {
        signal.send();
        let start = Instant::now();
        while device.0.load(Ordering::SeqCst) < turns {
            assert!(start.elapsed() < Duration::from_secs(60), "{turns}");
            std::thread::sleep(Duration::from_millis(1));
        }
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(device.0.load(Ordering::SeqCst), turns);
    }
}

/// The guest may have sent its only signal while neither of the two threads could work.
#[test]
fn the_next_thread_looks_at_the_device_when_it_starts() {
    let (signal, device) = (
        Signal::new().unwrap(),
        Arc::new(Counts(AtomicUsize::new(0))),
    );
    let first = DeviceThread::start(Arc::clone(&device) as _, signal.clone(), None, None).unwrap();
    let next = first.without_tap().unwrap();
    drop(first);
    let turns = device.0.load(Ordering::SeqCst);
    signal.send();
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(device.0.load(Ordering::SeqCst), turns);
    next.starter().send();
    let start = Instant::now();
    while device.0.load(Ordering::SeqCst) == turns {
        assert!(start.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Otherwise another file could get a number that the thread may use.
#[test]
fn the_files_stay_open_until_the_thread_has_ended() {
    for has_tap in [false, true] {
        let signal = Signal::new().unwrap();
        // Any file that `epoll` can wait for.
        let tap = has_tap.then(|| {
            let file = Signal::new().unwrap().0.try_clone().unwrap();
            Arc::new(DeviceFile::from(file))
        });
        let (for_signal, for_tap) = (Arc::downgrade(&signal.0), tap.as_ref().map(Arc::downgrade));
        let (began, begins) = std::sync::mpsc::channel();
        let all_open = Arc::new(AtomicBool::new(false));
        let device = Looks {
            signal: for_signal.clone(),
            tap: for_tap.clone(),
            began,
            all_open: Arc::clone(&all_open),
        };
        signal.send();
        let thread = DeviceThread::start(Arc::new(device), signal, tap, None).unwrap();
        begins.recv().unwrap();
        // This also waits for the thread.
        drop(thread);
        assert!(all_open.load(Ordering::SeqCst), "{has_tap}");
        assert_eq!(for_signal.strong_count(), 0);
        assert!(for_tap.is_none_or(|tap| tap.strong_count() == 0));
    }
}
