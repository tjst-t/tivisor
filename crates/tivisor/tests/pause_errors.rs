//! Every vCPU is told about a pause before it runs again, and the VM continues if that fails
//! (S-T4).
//!
//! This program replaces a function of the C library, so that it can fail. That is why these
//! tests are in a file of their own.

use std::ffi::c_void;
use std::mem::transmute;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tivisor::control::Event;
use tivisor::machine::End;

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/remote.rs"]
mod remote;
use remote::{Remote, TIMEOUT};

/// `_IO(KVMIO, 0x80)`.
const KVM_RUN: libc::Ioctl = 0xae80;
/// `_IO(KVMIO, 0xad)`.
const KVM_KVMCLOCK_CTRL: libc::Ioctl = 0xaead;

const VCPUS: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Call {
    Announce,
    Run,
}

/// What the vCPUs have called, with the IDs of their threads. A call that repeats the last one
/// of its thread is missing.
static CALLS: Mutex<Vec<(i32, Call)>> = Mutex::new(Vec::new());

fn calls() -> MutexGuard<'static, Vec<(i32, Call)>> {
    CALLS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The error of all announcements, or 0 while the host decides.
static ERROR: AtomicI32 = AtomicI32::new(0);

/// # Safety
///
/// As for the function of the C library. That one takes a variable number of arguments, which
/// makes no difference on x86-64 for a single integer or pointer.
#[unsafe(no_mangle)]
unsafe extern "C" fn ioctl(
    file: libc::c_int,
    operation: libc::Ioctl,
    argument: *mut c_void,
) -> libc::c_int {
    let call = match operation {
        KVM_RUN => Some(Call::Run),
        KVM_KVMCLOCK_CTRL => Some(Call::Announce),
        _ => None,
    };
    if let Some(call) = call {
        // SAFETY: this call has no preconditions.
        let thread = unsafe { libc::gettid() };
        let mut calls = calls();
        let last = calls.iter().rfind(|(other, _)| *other == thread);
        if last.is_none_or(|(_, last)| *last != call) {
            calls.push((thread, call));
        }
    }
    let error = ERROR.load(Ordering::SeqCst);
    if call == Some(Call::Announce) && error != 0 {
        // SAFETY: the pointer belongs to this thread.
        unsafe { *libc::__errno_location() = error };
        return -1;
    }
    type Function = unsafe extern "C" fn(libc::c_int, libc::Ioctl, ...) -> libc::c_int;
    // SAFETY: the next function with this name has this type, and the caller keeps its
    // conditions.
    unsafe {
        let function = libc::dlsym(libc::RTLD_NEXT, c"ioctl".as_ptr());
        assert!(!function.is_null());
        transmute::<*mut c_void, Function>(function)(file, operation, argument)
    }
}

/// Only one test at a time can use what is above.
fn alone() -> MutexGuard<'static, ()> {
    static ONE_TEST: Mutex<()> = Mutex::new(());
    let guard = ONE_TEST.lock().unwrap_or_else(PoisonError::into_inner);
    ERROR.store(0, Ordering::SeqCst);
    calls().clear();
    guard
}

/// Waits for the start of a VM. Returns the threads of its vCPUs. There must be no warning
/// before it that nobody has read.
#[track_caller]
fn wait_for_start(guest: &mut Remote) -> Vec<i32> {
    guest.wait_for_start();
    let mut started = guest
        .events
        .try_iter()
        .filter_map(|(event, _)| match event {
            Event::Started { threads, .. } => Some(threads),
            Event::PauseNotAnnounced { error } => panic!("one more warning: {error}"),
            _ => None,
        });
    let threads = started.next().expect("this event comes before the guest");
    threads.iter().map(|t| t.thread).collect()
}

/// Waits until every vCPU has called `KVM_RUN`. Returns the calls of each until then.
#[track_caller]
fn wait_until_all_run(threads: &[i32]) -> Vec<Vec<Call>> {
    let start = Instant::now();
    let until_run = |thread: &i32| loop {
        let calls = calls().clone();
        let own = calls.iter().filter(|(other, _)| other == thread);
        let mut own: Vec<_> = own.map(|(_, call)| *call).collect();
        if let Some(run) = own.iter().position(|call| *call == Call::Run) {
            own.truncate(run + 1);
            return own;
        }
        assert!(start.elapsed() < TIMEOUT, "a vCPU does not run");
        std::thread::sleep(Duration::from_millis(1));
    };
    threads.iter().map(until_run).collect()
}

/// Pauses the VM and lets it continue. Every vCPU must be told before it runs, and only if it
/// has run before.
#[track_caller]
fn pause_once(guest: &Remote, threads: &[i32]) {
    wait_until_all_run(threads);
    guest.handle.pause(TIMEOUT).unwrap();
    calls().clear();
    guest.handle.resume(TIMEOUT).unwrap();
    let calls = wait_until_all_run(threads);
    let is_told = |calls: &Vec<_>| *calls == [Call::Announce, Call::Run];
    assert!(calls.iter().all(is_told), "{calls:?}");
}

/// Ends the VM. Returns the warnings that nobody has read yet.
fn end(guest: Remote) -> Vec<String> {
    guest.handle.end();
    let (_, result, (_, _, events, _)) = guest.join();
    assert_eq!(result.unwrap(), End::Requested);
    let errors = events.try_iter().filter_map(|(event, _)| match event {
        Event::PauseNotAnnounced { error } => Some(error),
        _ => None,
    });
    errors.collect()
}

/// This guest does not use the clock of KVM, which is no reason for a warning.
#[test]
fn every_vcpu_is_told_about_a_pause_before_it_runs() {
    let _alone = alone();
    let mut guest = Remote::start(Remote::create(VCPUS, 0, remote::nothing()));
    let threads = wait_for_start(&mut guest);
    let calls = wait_until_all_run(&threads);
    let was_not_told = |calls: &Vec<_>| *calls == [Call::Run];
    assert!(calls.iter().all(was_not_told), "{calls:?}");
    (0..3).for_each(|_| pause_once(&guest, &threads));
    assert_eq!(end(guest), [""; 0]);
}

/// The warning comes once, although there are several vCPUs, pauses and VMs.
#[test]
fn a_vm_continues_if_a_pause_cannot_be_announced() {
    let _alone = alone();
    let mut guest = Remote::start(Remote::create(VCPUS, 0, remote::nothing()));
    let threads = wait_for_start(&mut guest);
    ERROR.store(libc::EPERM, Ordering::SeqCst);
    (0..2).for_each(|_| pause_once(&guest, &threads));
    let error = loop {
        match guest.event().0 {
            Event::Paused | Event::Resumed => {}
            Event::PauseNotAnnounced { error } => break error,
            event => panic!("{event:?}"),
        }
    };
    assert!(error.contains("os error 1)"), "{error}");
    guest.handle.reset().unwrap();
    let threads = wait_for_start(&mut guest);
    pause_once(&guest, &threads);
    guest.write(0x9000, 7);
    assert_eq!(guest.read(0x9000), 7);
    assert_eq!(end(guest), [""; 0]);
}
