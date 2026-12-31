//! The thread `hotplug`, which sees to it that removed devices are cleaned up (4.3 in `07-hotplug.md`).
//!
//! Each device gets its own thread for that ([`cleanup`](super::cleanup)), because everything there can
//! take forever: the drop of the device, the flush of a disk, and the close of its file. The control
//! thread must not wait for any of that, not even for the start of a thread.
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

use super::{Cleaning, End, Ports, RemovedDevice, cleanup};
use crate::control::Event;
use crate::isolation;
use crate::pci::PciSlot;
use crate::seccomp::{self, Allowed};

/// How long to wait after a panic, or if there is no thread for a job.
const PAUSE: Duration = Duration::from_secs(1);

/// The system calls of the thread `hotplug`. The threads that it creates cannot do more than itself.
/// `can_flush` tells whether they can flush a disk.
pub(super) fn allowed(can_flush: bool) -> Allowed {
    let mut allowed = Allowed::common();
    allowed.add_threads();
    if can_flush {
        allowed.add(libc::SYS_fdatasync, []);
    }
    allowed
}

enum Order {
    Clean(Cleaning),
    /// From the thread of a job. There is no job if all of it is done.
    Back(u64, Option<Cleaning>),
    /// Nobody has a job any more.
    End,
}

/// Passes jobs to the thread. After the drop, it ends as soon as they are done.
#[derive(Debug)]
pub(crate) struct Cleaner(mpsc::Sender<Order>);

impl Cleaner {
    pub(crate) fn new() -> io::Result<Self> {
        let (orders, receiver) = mpsc::channel();
        let back = orders.clone();
        // Otherwise the process has no disks, and nothing asks for a flush.
        let can_flush = isolation::new_thread_may(&allowed(true));
        seccomp::spawn("hotplug", allowed(can_flush), move || {
            let mut jobs = Jobs::new(receiver, back);
            while panic::catch_unwind(AssertUnwindSafe(|| jobs.run())).is_err() {
                thread::sleep(PAUSE);
            }
        })?;
        Ok(Self(orders))
    }

    /// Cleans the device up, and sends the result when nothing of it is left and its files are closed.
    /// This does not wait.
    pub(crate) fn clean(&self, device: RemovedDevice, reply: mpsc::Sender<End>) {
        // The thread is there as long as this. If not, there is a defect, and the device ends here.
        let _ = self.0.send(Order::Clean(Cleaning::new(device, reply)));
    }
}

impl Drop for Cleaner {
    fn drop(&mut self) {
        let _ = self.0.send(Order::End);
    }
}

/// What the thread has to do.
struct Jobs {
    known: Vec<Job>,
    next_id: u64,
    is_over: bool,
    orders: mpsc::Receiver<Order>,
    /// For the threads.
    back: mpsc::Sender<Order>,
}

struct Job {
    id: u64,
    slot: PciSlot,
    ports: Weak<dyn Ports>,
    /// When to tell the operator that it takes long. `None` if that is done.
    report_at: Option<Instant>,
    /// What to do, and when to begin. `None` while a thread does it.
    waiting: Option<(Instant, Cleaning)>,
}

impl Jobs {
    fn new(orders: mpsc::Receiver<Order>, back: mpsc::Sender<Order>) -> Self {
        Self {
            known: Vec::new(),
            next_id: 0,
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
            for job in &mut self.known {
                if job.report_at.take_if(|time| *time <= now).is_some()
                    && let Some(ports) = job.ports.upgrade()
                {
                    ports.report(Event::IoNotFinished { slot: job.slot });
                }
                if let Some((_, cleaning)) = job.waiting.take_if(|(time, _)| *time <= now) {
                    let hold = Hold {
                        id: job.id,
                        cleaning: Some(cleaning),
                        back: self.back.clone(),
                    };
                    begin(hold);
                }
            }
            let times = self.known.iter().flat_map(|job| {
                let begin = job.waiting.as_ref().map(|(time, _)| *time);
                begin.into_iter().chain(job.report_at)
            });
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
            Order::Clean(cleaning) => {
                self.known.push(Job {
                    id: self.next_id,
                    slot: cleaning.slot(),
                    ports: cleaning.ports(),
                    report_at: cleaning.report_at,
                    waiting: Some((Instant::now(), cleaning)),
                });
                self.next_id += 1;
            }
            Order::Back(id, None) => self.known.retain(|job| job.id != id),
            Order::Back(id, Some(cleaning)) => {
                if let Some(job) = self.known.iter_mut().find(|job| job.id == id) {
                    job.waiting = Some((Instant::now() + PAUSE, cleaning));
                }
            }
            Order::End => self.is_over = true,
        }
    }
}

/// The job of a thread. Whatever happens to the thread, the job goes back unless it is done.
struct Hold {
    id: u64,
    cleaning: Option<Cleaning>,
    back: mpsc::Sender<Order>,
}

impl Drop for Hold {
    fn drop(&mut self) {
        // This fails only if the other thread has ended, which it does not before this.
        let _ = self.back.send(Order::Back(self.id, self.cleaning.take()));
    }
}

/// Lets a new thread do the job. If there is none, the job goes back.
fn begin(mut hold: Hold) {
    let Some(cleaning) = &mut hold.cleaning else {
        return;
    };
    cleaning.find_files();
    let file = cleaning.file_to_flush();
    // The error says nothing that the operator could use now. If it stays like this, there is an event.
    let _ = cleanup::spawn(file, move || {
        // The whole value, not only the part that is used.
        let mut hold = hold;
        if let Some(cleaning) = &mut hold.cleaning {
            cleaning.run();
        }
        if let Some(cleaning) = hold.cleaning.take() {
            cleaning.finish();
        }
    });
}

#[cfg(test)]
mod tests;
