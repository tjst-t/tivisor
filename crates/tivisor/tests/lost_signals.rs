//! The VM stops and ends although signals cannot be sent (S-V4, S-V6).
//!
//! This program replaces two functions of the C library, so that they can fail. That is
//! why these tests are in a file of their own.

use std::cell::Cell;
use std::ffi::{CStr, c_void};
use std::mem::transmute;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

use tivisor::address_map::AddressMap;
use tivisor::bus::DeviceBus;
use tivisor::control::{Control, ControlEnd, Event, ResetReason};
use tivisor::host::Host;
use tivisor::machine::{End, Machine, MachineError, VmState};
use tivisor::topology::Topology;
use tivisor::vcpu::Vcpu;
use tivisor::vcpu_threads::VcpuThreads;
use tivisor::vm::{Vm, VmBuilder, VmError};

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/remote.rs"]
mod remote;
use remote::{Remote, TIMEOUT};

/// The next function with this name after the one in this program.
fn original(name: &CStr) -> *mut c_void {
    // SAFETY: the name is a valid string.
    let function = unsafe { libc::dlsym(libc::RTLD_NEXT, name.as_ptr()) };
    assert!(!function.is_null());
    function
}

/// The threads whose first signal was refused. `None` while signals work.
static REFUSED: Mutex<Option<Vec<libc::pthread_t>>> = Mutex::new(None);

fn refused() -> MutexGuard<'static, Option<Vec<libc::pthread_t>>> {
    REFUSED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// While this is true, all signals are refused.
static REFUSE_ALL: AtomicBool = AtomicBool::new(false);

/// # Safety
///
/// As for the function of the C library.
#[unsafe(no_mangle)]
unsafe extern "C" fn pthread_kill(thread: libc::pthread_t, signal: libc::c_int) -> libc::c_int {
    if REFUSE_ALL.load(Ordering::SeqCst) {
        return libc::EAGAIN;
    }
    if let Some(threads) = &mut *refused()
        && !threads.contains(&thread)
    {
        threads.push(thread);
        return libc::EAGAIN;
    }
    type Function = unsafe extern "C" fn(libc::pthread_t, libc::c_int) -> libc::c_int;
    // SAFETY: this is the type of the function, and the caller keeps its conditions.
    unsafe { transmute::<*mut c_void, Function>(original(c"pthread_kill"))(thread, signal) }
}

thread_local! {
    /// How many threads this thread can still create.
    static THREADS_LEFT: Cell<u32> = const { Cell::new(u32::MAX) };
}

type Start = extern "C" fn(*mut c_void) -> *mut c_void;

/// # Safety
///
/// As for the function of the C library.
#[unsafe(no_mangle)]
unsafe extern "C" fn pthread_create(
    thread: *mut libc::pthread_t,
    attributes: *const libc::pthread_attr_t,
    start: Start,
    argument: *mut c_void,
) -> libc::c_int {
    let left = THREADS_LEFT.get();
    if left == 0 {
        return libc::EAGAIN;
    }
    THREADS_LEFT.set(left - 1);
    type Function = unsafe extern "C" fn(
        *mut libc::pthread_t,
        *const libc::pthread_attr_t,
        Start,
        *mut c_void,
    ) -> libc::c_int;
    // SAFETY: as in `pthread_kill`.
    unsafe {
        transmute::<*mut c_void, Function>(original(c"pthread_create"))(
            thread, attributes, start, argument,
        )
    }
}

/// While this exists, the first signal to each thread fails. Only one test at a time can
/// have it.
struct Failures(#[expect(dead_code, reason = "held until the drop")] MutexGuard<'static, ()>);

impl Failures {
    fn begin() -> Self {
        static ONE_TEST: Mutex<()> = Mutex::new(());
        let guard = ONE_TEST.lock().unwrap_or_else(PoisonError::into_inner);
        *refused() = Some(Vec::new());
        Self(guard)
    }

    /// Returns how many signals have failed, and begins again.
    fn take(&self) -> usize {
        refused().replace(Vec::new()).unwrap().len()
    }
}

impl Drop for Failures {
    fn drop(&mut self) {
        REFUSE_ALL.store(false, Ordering::SeqCst);
        *refused() = None;
    }
}

/// The guest of [`LOOP`] writes to this address.
const FLAG: u64 = 0x3000;

/// Sets the flag again and again.
const LOOP: &[u8] = &[
    0xc6, 0x06, 0x00, 0x30, 0x01, // mov byte [0x3000], 1
    0xeb, 0xf9, // jmp to the line above
];

/// Waits until a vCPU that executes [`LOOP`] is in `KVM_RUN`. Only there does it need a
/// signal.
fn wait_for_loop(vm: &Vm) {
    vm.write_ram(FLAG, &[0]).unwrap();
    let start = Instant::now();
    let mut flag = [0];
    while flag == [0] {
        assert!(start.elapsed() < TIMEOUT, "the vCPU does not run");
        std::thread::sleep(Duration::from_millis(1));
        vm.read_ram(FLAG, &mut flag).unwrap();
    }
}

/// The first vCPU executes `code`, and the others wait for SIPI.
fn small_vm(vcpus: u32, code: &[u8]) -> (Vm, Vec<Vcpu>) {
    const CODE: u64 = 0x1000;
    let host = Host::open().expect("these tests need a host that passes `tivisor check`");
    let map = AddressMap::direct_boot(2 << 20, host.guest_address_bits().unwrap()).unwrap();
    let vm = VmBuilder::new(&host, &map, Topology::one_package(vcpus)).unwrap();
    let vm = vm.build();
    vm.write_ram(CODE, code).unwrap();
    let mut vcpus = vm.create_vcpus().unwrap();
    let mut r = vcpus[0].registers().unwrap();
    (r.special.cs.selector, r.special.cs.base) = (0, 0);
    (r.general.rip, r.general.rflags) = (CODE, 2);
    vcpus[0].set_registers(&r).unwrap();
    (vm, vcpus)
}

/// Waits until these vCPUs sleep in `KVM_RUN`, because their guests are halted or wait for
/// SIPI. Then only a signal can end the call. `vms` is the number of VMs in this process. All
/// of them count, so each test here needs [`Failures`].
#[track_caller]
fn wait_until_asleep(vms: usize, ids: Range<u32>) {
    let start = Instant::now();
    loop {
        let vcpus = vcpu_threads();
        let mut wanted = ids.clone();
        let is_asleep = |id| {
            let threads = vcpus.iter().filter(|(other, _)| *other == id);
            // Those of an old VM can still be there.
            let threads: Vec<_> = threads.map(|(_, thread)| thread).collect();
            threads.len() == vms && threads.into_iter().all(|thread| sleeps_in_run(thread))
        };
        if wanted.all(is_asleep) {
            return;
        }
        assert!(
            start.elapsed() < TIMEOUT,
            "the vCPUs {ids:?} do not sleep in KVM_RUN: {vcpus:?}"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The IDs of the vCPUs in this process, and the directories of their threads.
fn vcpu_threads() -> Vec<(u32, PathBuf)> {
    let threads = std::fs::read_dir("/proc/self/task").unwrap();
    let threads = threads.filter_map(|thread| {
        let directory = thread.ok()?.path();
        // Fails if the thread has ended.
        let name = std::fs::read_to_string(directory.join("comm")).ok()?;
        Some((name.trim().strip_prefix("vcpu-")?.parse().ok()?, directory))
    });
    threads.collect()
}

fn sleeps_in_run(thread: &Path) -> bool {
    /// `_IO(KVMIO, 0x80)`.
    const KVM_RUN: &str = "0xae80";
    let read = |file| std::fs::read_to_string(thread.join(file)).unwrap_or_default();
    // The name before the last parenthesis can contain anything. A sleep that a signal does not
    // end has another letter.
    let sleeps = || read("stat").rsplit(')').next().unwrap().starts_with(" S ");
    // The number of the call and its arguments, or `running`.
    let is_in_run = || {
        let call = read("syscall");
        let mut parts = call.split_whitespace();
        parts.next() == Some(&libc::SYS_ioctl.to_string()) && parts.nth(1) == Some(KVM_RUN)
    };
    sleeps() && is_in_run() && sleeps()
}

#[test]
fn a_pause_and_the_end_repeat_a_signal_that_failed() {
    let failures = Failures::begin();
    let (vm, vcpus) = small_vm(3, LOOP);
    let stops: Vec<_> = vcpus.iter().map(Vcpu::stop_handle).collect();
    let (bus, editor) = DeviceBus::new(vm.address_map().clone());
    let (handle, control) = Control::new(editor);
    let mut threads = VcpuThreads::new(vcpus, Arc::new(bus), handle).unwrap();
    threads.resume(TIMEOUT).unwrap();
    wait_for_loop(&vm);
    threads.pause(TIMEOUT).unwrap();
    let count = failures.take();
    assert!(count > 0);
    let recorded = || stops.iter().map(|s| s.failed_signals()).sum::<u64>();
    assert_eq!(recorded(), count as u64);

    threads.resume(TIMEOUT).unwrap();
    wait_for_loop(&vm);
    let ended = threads.end(TIMEOUT).unwrap();
    assert!(ended.failures.is_empty(), "{:?}", ended.failures);
    assert_eq!(recorded(), (count + failures.take()) as u64);
    drop(control);
}

/// The owner only waits for the control thread. Nobody has called `end`.
#[test]
fn the_control_thread_returns_although_signals_failed() {
    // A triple fault, after the flag was set.
    const WAIT_AND_FAIL: &[u8] = &[
        0x80, 0x3e, 0x00, 0x30, 0x00, // cmp byte [0x3000], 0
        0x74, 0xf9, // je to the line above
        0x0f, 0x01, 0x1e, 0x00, 0x20, 0xcc, // lidt [0x2000]; int3
    ];
    let failures = Failures::begin();
    let (vm, vcpus) = small_vm(3, WAIT_AND_FAIL);
    let (bus, editor) = DeviceBus::new(vm.address_map().clone());
    let (handle, control) = Control::new(editor);
    let mut threads = VcpuThreads::new(vcpus, Arc::new(bus), handle).unwrap();
    let (sender, end) = mpsc::channel();
    std::thread::spawn(move || sender.send(control.run()));
    threads.resume(TIMEOUT).unwrap();
    wait_until_asleep(1, 1..3);
    failures.take();
    vm.write_ram(FLAG, &[1]).unwrap();
    assert_eq!(end.recv_timeout(TIMEOUT), Ok(ControlEnd::Unused));
    assert_eq!(threads.end(TIMEOUT).unwrap().failures.len(), 1);
    assert!(failures.take() > 0);
}

/// Dropping the threads does not wait, but they end.
#[test]
fn the_threads_end_after_a_drop_although_signals_failed() {
    let failures = Failures::begin();
    let (vm, vcpus) = small_vm(3, LOOP);
    let (bus, editor) = DeviceBus::new(vm.address_map().clone());
    let (handle, control) = Control::new(editor);
    let mut threads = VcpuThreads::new(vcpus, Arc::new(bus), handle).unwrap();
    threads.resume(TIMEOUT).unwrap();
    wait_for_loop(&vm);
    drop(threads);
    let (sender, end) = mpsc::channel();
    std::thread::spawn(move || sender.send(control.run()));
    assert_eq!(end.recv_timeout(TIMEOUT), Ok(ControlEnd::Unused));
    assert!(failures.take() > 0);
}

/// Every way in which a machine ends its vCPUs.
#[test]
fn a_machine_resets_and_ends_although_signals_failed() {
    use ResetReason::{Guest, Operator, TripleFault};
    let failures = Failures::begin();
    let mut guest = Remote::new(3);
    let actions: [(fn(&Remote), _); 3] = [
        (|guest| guest.handle.reset().unwrap(), Operator),
        (|guest| guest.last_out8(0xcf9, 0x06), Guest),
        (Remote::triple_fault, TripleFault),
    ];
    let mut reported = 0;
    for (act, reason) in actions {
        wait_until_asleep(1, 1..3);
        failures.take();
        act(&guest);
        let mut event = guest.event().0;
        if let Event::SignalNotSent { error } = event {
            assert!(error.contains("os error 11"), "{error}");
            reported += 1;
            event = guest.event().0;
        }
        assert_eq!(event, Event::Reset(reason));
        assert!(failures.take() > 0, "{reason:?}");
        guest.wait_for_start();
    }
    // Only the first of these failures.
    assert_eq!(reported, 1);
    wait_until_asleep(1, 1..3);
    failures.take();
    guest.last_out8(0x605, 0x20);
    let (machine, result, parts) = guest.join();
    assert_eq!(result.unwrap(), End::PoweredOff);
    assert!(failures.take() > 0);

    // The first vCPU has started, so it needs a signal whatever the others do.
    let mut guest = Remote::start((machine, parts));
    guest.wait_for_start();
    guest.handle.end();
    assert_eq!(guest.join().1.unwrap(), End::Requested);
    assert!(failures.take() > 0);
}

/// For a guest that does not tell when it runs.
#[track_caller]
fn wait_for_event_of_start(guest: &Remote) {
    loop {
        let (event, _) = guest.events.recv_timeout(TIMEOUT).expect("an event");
        if matches!(event, Event::Started { .. }) {
            return;
        }
    }
}

/// The guest of the only vCPU causes no exits, so nothing but a signal can end the vCPU.
fn create_halted(failure_timeout: Duration) -> (Machine, remote::Parts) {
    Remote::create_with(1, remote::nothing(), |config| {
        config.kernel = boot::bzimage(&[0xfa, 0xf4, 0xeb, 0xfd]); // cli; hlt; jmp to hlt
        config.failure_timeout = failure_timeout;
    })
}

/// No signal arrives until the machine has given up.
#[test]
fn a_vcpu_that_did_not_end_is_asked_again() {
    let _failures = Failures::begin();
    REFUSE_ALL.store(true, Ordering::SeqCst);
    let guests = [1, 2].map(|vms| {
        let guest = Remote::start(create_halted(Duration::ZERO));
        wait_for_event_of_start(&guest);
        wait_until_asleep(vms, 0..1);
        assert!(guest.handle.end());
        guest
    });
    let [first, second] = guests.map(|guest| {
        let (machine, result, parts) = guest.join();
        let error = result.unwrap_err();
        assert!(matches!(error, MachineError::NotEnded(_)), "{error}");
        (machine, parts)
    });
    REFUSE_ALL.store(false, Ordering::SeqCst);
    let (mut machine, _) = first;
    machine.wait_until_unused(TIMEOUT / 2).unwrap();
    // The next attempt to run does the same.
    let guest = Remote::start(second);
    wait_for_event_of_start(&guest);
    guest.handle.end();
    assert_eq!(guest.join().1.unwrap(), End::Requested);
}

/// While a machine waits for the operator, it also asks again. Nobody does anything.
#[test]
fn a_failed_machine_asks_its_vcpu_again() {
    let _failures = Failures::begin();
    REFUSE_ALL.store(true, Ordering::SeqCst);
    let guest = Remote::start(create_halted(Duration::MAX));
    wait_for_event_of_start(&guest);
    wait_until_asleep(1, 0..1);
    guest.handle.reset().unwrap();
    let has_failed = |(event, _): &_| matches!(event, Event::Failed { .. });
    let mut events = std::iter::from_fn(|| guest.events.recv_timeout(TIMEOUT).ok());
    assert!(events.any(|event| has_failed(&event)), "no failure");
    assert_eq!(vcpu_threads().len(), 1);
    REFUSE_ALL.store(false, Ordering::SeqCst);
    let start = Instant::now();
    while !vcpu_threads().is_empty() {
        assert!(start.elapsed() < TIMEOUT, "the vCPU does not end");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(guest.handle.state(), VmState::Failed);
    assert!(guest.handle.end());
    let error = guest.join().1.unwrap_err();
    assert!(matches!(error, MachineError::NotEnded(_)), "{error}");
}

/// The host has no more threads during a reset. The machine can be started again.
#[test]
fn a_reset_without_enough_threads_can_be_tried_again() {
    let _failures = Failures::begin();
    let mut calls = 0;
    let extra = Box::new(move |_: &_, _: &mut _, _: &mut _| {
        calls += 1;
        if calls == 2 {
            // The next threads are those of the vCPUs.
            THREADS_LEFT.set(2);
        }
        Ok(())
    });
    let mut guest = Remote::start(Remote::create(4, 0, extra));
    guest.wait_for_start();
    guest.handle.reset().unwrap();
    let (machine, result, parts) = guest.join();
    let error = result.unwrap_err();
    assert!(
        matches!(error, MachineError::Vm(VmError::StartThread(_))),
        "{error}"
    );
    // This is another thread, which has no limit.
    let mut guest = Remote::start((machine, parts));
    guest.wait_for_start();
    guest.last_out8(0x605, 0x20);
    assert_eq!(guest.join().1.unwrap(), End::PoweredOff);
}

/// The threads that exist end, although the host has no more.
#[test]
fn a_thread_that_cannot_be_created_ends_the_others() {
    let _failures = Failures::begin();
    let (sender, result) = mpsc::channel();
    std::thread::spawn(move || {
        let (vm, vcpus) = small_vm(4, &[0xeb, 0xfe]);
        let (bus, editor) = DeviceBus::new(vm.address_map().clone());
        let bus = Arc::new(bus);
        let (handle, control) = Control::new(editor);
        THREADS_LEFT.set(2);
        let result = VcpuThreads::new(vcpus, Arc::clone(&bus) as _, handle);
        assert!(matches!(result, Err(VmError::StartThread(_))));
        assert_eq!(Arc::strong_count(&bus), 1, "a thread is left");
        sender.send(control.run()).unwrap();
    });
    assert_eq!(result.recv_timeout(TIMEOUT), Ok(ControlEnd::Unused));
}
