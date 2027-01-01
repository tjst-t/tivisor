//! The thread `hotplug`, which sees to it that removed devices are cleaned up (4.3 in `07-hotplug.md`),
//! and that the files of new ones are checked (3.1).
//!
//! Each device gets its own thread for that ([`cleanup`](super::cleanup), [`check`](super::check)),
//! because everything there can take forever: the drop of a device, the flush of a disk, and every call
//! for a file. The control thread must not wait for any of that, not even for the start of a thread. It
//! also creates the next VM, and then it could not tell in time that a check takes too long.
//!
//! **No job gets lost.** A thread that panics or cannot be created gives the job back, and another one
//! continues with it after a moment. If this thread itself panics, it goes on in the same way: what it
//! has to do is kept outside of what can panic. So the machine does not fail because of that.
//!
//! There is one such thread for all VMs of a machine. It exists only if there are ports for hotplug.

use std::io;
use std::panic::{self, AssertUnwindSafe};
use std::sync::{Weak, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use super::check::{self, Check, Checking, OnClosed, Receiver, Slots};
use super::ready::{NewDevice, NotReady, add_checks_of_disks, add_checks_of_nics};
use super::{Cleaning, End, Ports, RemovedDevice, cleanup};
use crate::control::Event;
use crate::device_files::DeviceFiles;
use crate::isolation;
use crate::pci::PciSlot;
use crate::seccomp::{self, Allowed};

/// How long to wait after a panic, or if there is no thread for a job.
const PAUSE: Duration = Duration::from_secs(1);

/// How often to count the time of a guest that somebody waits for.
const INTERVAL: Duration = Duration::from_millis(100);

/// What the threads that `hotplug` creates have to do.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Tasks {
    pub(super) flush: bool,
    pub(super) check_disks: bool,
    pub(super) check_nics: bool,
}

impl Tasks {
    /// Those that the process can have. A new list must not have more.
    fn possible() -> Self {
        let none = Self::default();
        let is_possible = |tasks| isolation::new_thread_may(&allowed(tasks));
        Self {
            // Otherwise the process has no disks, and nothing asks for a flush.
            flush: is_possible(Self {
                flush: true,
                ..none
            }),
            // Otherwise the operator has not allowed such devices.
            check_disks: is_possible(Self {
                check_disks: true,
                ..none
            }),
            check_nics: is_possible(Self {
                check_nics: true,
                ..none
            }),
        }
    }

    fn include(self, device: &NewDevice) -> bool {
        match device {
            NewDevice::Disk { .. } => self.check_disks,
            NewDevice::Nic { .. } => self.check_nics,
        }
    }
}

/// The system calls of the thread `hotplug`. The threads that it creates cannot do more than itself.
pub(super) fn allowed(tasks: Tasks) -> Allowed {
    let mut allowed = Allowed::common();
    allowed.add_threads();
    if tasks.flush {
        allowed.add(libc::SYS_fdatasync, []);
    }
    if tasks.check_disks {
        add_checks_of_disks(&mut allowed);
    }
    if tasks.check_nics {
        add_checks_of_nics(&mut allowed);
    }
    allowed
}

/// What a thread does for one device.
enum Work {
    Clean(Cleaning),
    Check(Checking),
}

enum Order {
    Begin(Work),
    /// From the thread of a job. There is no work if all of it is done.
    Back(u64, Option<Work>),
    /// Call [`Ports::count_time`] again and again.
    Watch(Weak<dyn Ports>),
    /// Nobody has a job any more.
    End,
}

/// Passes jobs to the thread. After the drop, it ends as soon as they are done.
#[derive(Debug)]
pub(crate) struct Cleaner {
    orders: mpsc::Sender<Order>,
    tasks: Tasks,
    checks: Slots,
}

/// Why a check does not begin. The file is still as it was.
#[derive(Debug)]
pub(crate) enum NotBegun {
    /// There are [`MOST_CHECKS`](check::MOST_CHECKS) already.
    TooMany(NewDevice),
    /// The process was not started for this kind of device.
    NotAllowed(NewDevice),
}

impl Cleaner {
    pub(crate) fn new() -> io::Result<Self> {
        let (orders, receiver) = mpsc::channel();
        let back = orders.clone();
        let tasks = Tasks::possible();
        seccomp::spawn("hotplug", allowed(tasks), move || {
            let mut jobs = Jobs::new(receiver, back);
            while panic::catch_unwind(AssertUnwindSafe(|| jobs.run())).is_err() {
                thread::sleep(PAUSE);
            }
        })?;
        Ok(Self {
            orders,
            tasks,
            checks: Slots::default(),
        })
    }

    /// Checks the file, locks it, and registers it in `files`. This does not wait. `receiver` gets the
    /// result. After that, and also if the check is canceled, `on_closed` is called once, when the check has
    /// nothing of the file any more. If this returns an error, neither is called.
    pub(crate) fn check(
        &self,
        device: NewDevice,
        files: &DeviceFiles,
        receiver: Receiver,
        on_closed: OnClosed,
    ) -> Result<Check, NotBegun> {
        if !self.tasks.include(&device) {
            return Err(NotBegun::NotAllowed(device));
        }
        let Some(slot) = self.checks.take() else {
            return Err(NotBegun::TooMany(device));
        };
        Ok(self.begin_check(Checking::new(
            device,
            files.clone(),
            receiver,
            on_closed,
            slot,
        )))
    }

    pub(super) fn begin_check(&self, (checking, check): (Checking, Check)) -> Check {
        // As below.
        let _ = self.orders.send(Order::Begin(Work::Check(checking)));
        check
    }

    /// Cleans the device up, and sends the result when nothing of it is left and its files are closed.
    /// This does not wait.
    pub(crate) fn clean(&self, device: RemovedDevice, reply: mpsc::Sender<End>) {
        // The thread is there as long as this. If not, there is a defect, and the device ends here.
        let work = Work::Clean(Cleaning::new(device, reply));
        let _ = self.orders.send(Order::Begin(work));
    }

    /// Calls [`Ports::count_time`] about every [`INTERVAL`] from now on, until it returns false. This does
    /// not wait.
    pub(crate) fn watch(&self, ports: Weak<dyn Ports>) {
        // As above.
        let _ = self.orders.send(Order::Watch(ports));
    }
}

#[cfg(test)]
impl Cleaner {
    pub(super) fn take_slot_for_test(&self) -> Option<check::Slot> {
        self.checks.take()
    }

    pub(super) fn slots_for_test(&self) -> check::Slots {
        self.checks.clone()
    }

    pub(super) fn checks_for_test(&self) -> usize {
        self.checks.len_for_test()
    }
}

impl Drop for Cleaner {
    fn drop(&mut self) {
        let _ = self.orders.send(Order::End);
    }
}

/// What the thread has to do.
struct Jobs {
    known: Vec<Job>,
    next_id: u64,
    /// What to call, and when. Nothing that a guest or a check does can delay it: each round of [`Self::run`]
    /// looks at the time first.
    watch: Option<(Instant, Weak<dyn Ports>)>,
    is_over: bool,
    orders: mpsc::Receiver<Order>,
    /// For the threads.
    back: mpsc::Sender<Order>,
}

struct Job {
    id: u64,
    /// What to do if it takes too long, and when. `None` if that is done.
    limit: Option<(Instant, Limit)>,
    /// What to do, and when to begin. `None` while a thread does it.
    waiting: Option<(Instant, Work)>,
}

enum Limit {
    /// The operator learns it, and the job goes on.
    Report(PciSlot, Weak<dyn Ports>),
    /// The result is an error. The job goes on, to close the file.
    Fail(Check),
}

impl Limit {
    fn reach(self) {
        match self {
            Self::Report(slot, ports) => {
                if let Some(ports) = ports.upgrade() {
                    ports.report(Event::IoNotFinished { slot });
                }
            }
            Self::Fail(check) => check.fail(NotReady::TimedOut),
        }
    }
}

impl Jobs {
    fn new(orders: mpsc::Receiver<Order>, back: mpsc::Sender<Order>) -> Self {
        Self {
            known: Vec::new(),
            next_id: 0,
            watch: None,
            is_over: false,
            orders,
            back,
        }
    }

    /// Returns when all is done and nobody can order anything any more. It can be called again after a
    /// panic.
    fn run(&mut self) {
        while !(self.is_over && self.known.is_empty()) {
            let now = Instant::now();
            if let Some((time, ports)) = &mut self.watch
                && *time <= now
            {
                // First, so that a panic does not end this.
                *time = now + INTERVAL;
                if !ports.upgrade().is_some_and(|ports| ports.count_time()) {
                    self.watch = None;
                }
            }
            for job in &mut self.known {
                if let Some((_, limit)) = job.limit.take_if(|(time, _)| *time <= now) {
                    limit.reach();
                }
                if let Some((_, work)) = job.waiting.take_if(|(time, _)| *time <= now) {
                    let hold = Hold {
                        id: job.id,
                        work: Some(work),
                        back: self.back.clone(),
                    };
                    begin(hold);
                }
            }
            let times = self.known.iter().flat_map(|job| {
                let begin = job.waiting.as_ref().map(|(time, _)| *time);
                let limit = job.limit.as_ref().map(|(time, _)| *time);
                begin.into_iter().chain(limit)
            });
            let times = times.chain(self.watch.as_ref().map(|(time, _)| *time));
            let order = match times.min() {
                Some(time) => {
                    let wait = time.saturating_duration_since(Instant::now());
                    self.orders.recv_timeout(wait).ok()
                }
                // This cannot fail, because `back` is there.
                None => self.orders.recv().ok(),
            };
            if let Some(order) = order {
                self.note(order);
            }
        }
    }

    fn note(&mut self, order: Order) {
        match order {
            Order::Begin(work) => {
                let limit = match &work {
                    Work::Clean(cleaning) => cleaning.report_at.map(|time| {
                        let limit = Limit::Report(cleaning.slot(), cleaning.ports());
                        (time, limit)
                    }),
                    Work::Check(checking) => {
                        Some((checking.until(), Limit::Fail(checking.check())))
                    }
                };
                self.known.push(Job {
                    id: self.next_id,
                    limit,
                    waiting: Some((Instant::now(), work)),
                });
                self.next_id += 1;
            }
            Order::Back(id, None) => self.known.retain(|job| job.id != id),
            Order::Back(id, Some(work)) => {
                let check = match &work {
                    Work::Check(checking) => Some(checking.check()),
                    Work::Clean(_) => None,
                };
                if let Some(job) = self.known.iter_mut().find(|job| job.id == id) {
                    job.waiting = Some((Instant::now() + PAUSE, work));
                }
                // Nobody has to wait for the next thread, which only closes the file. There is no result
                // yet if the thread has panicked. This comes last, because it calls others.
                if let Some(check) = check {
                    check.fail(NotReady::Panicked);
                }
            }
            Order::Watch(ports) => self.watch = Some((Instant::now() + INTERVAL, ports)),
            Order::End => self.is_over = true,
        }
    }
}

/// The job of a thread. Whatever happens to the thread, the job goes back unless it is done.
struct Hold {
    id: u64,
    work: Option<Work>,
    back: mpsc::Sender<Order>,
}

impl Drop for Hold {
    fn drop(&mut self) {
        // This fails only if the other thread has ended, which it does not before this.
        let _ = self.back.send(Order::Back(self.id, self.work.take()));
    }
}

/// Lets a new thread do the job. If there is none, the job goes back.
fn begin(mut hold: Hold) {
    match &mut hold.work {
        None => {}
        Some(Work::Clean(cleaning)) => {
            cleaning.find_files();
            let file = cleaning.file_to_flush();
            // The error says nothing that the operator could use now. If it stays like this, there is an
            // event.
            let _ = cleanup::spawn(file, move || {
                // The whole value, not only the part that is used.
                let mut hold = hold;
                if let Some(Work::Clean(cleaning)) = &mut hold.work {
                    cleaning.run();
                }
                if let Some(Work::Clean(cleaning)) = hold.work.take() {
                    cleaning.finish();
                }
            });
        }
        Some(Work::Check(checking)) => {
            let check = checking.check();
            let result = check::spawn(checking.file(), move || {
                let mut hold = hold;
                if let Some(Work::Check(checking)) = &mut hold.work {
                    checking.run();
                }
                // First, so that another check can begin as soon as this one is known to be done.
                drop(hold.work.take());
            });
            // The host can have threads again in a moment, but whoever waits learns it now. The file is not
            // closed here, because that can take long.
            if let Err(e) = result {
                check.fail(NotReady::NoThread(e));
            }
        }
    }
}

#[cfg(test)]
mod tests;
