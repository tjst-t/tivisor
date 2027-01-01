//! The events of the VM, for the clients that subscribe to them (7 in
//! `docs/spec/02-management-api/02-vmm-socket.md`).
//!
//! There is one buffer with the last events, and each subscriber only has a position in it. Whoever
//! adds an event never waits for a subscriber. One that is too slow loses events, and learns that.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use super::status::{one_line, reason_names, reset_reason};
use crate::bars::BarId;
use crate::config_space::{Bar, BarKind};
use crate::control::Event;
use crate::device_names::DeviceId;
use crate::json::{TooLong, ValueWriter, write_message};
use crate::machine::PauseReasons;
use crate::pci::PciSlot;
use crate::virtio::Signal;

/// How many events are kept, and how much memory they can need. The oldest ones have to go if there
/// is more of either.
pub(super) const MAX_EVENTS: usize = 256;
pub(super) const MAX_SIZE: usize = 256 * 1024;

/// The longest text of an event, in bytes of the message.
const MESSAGE: usize = 1024;
/// The same if the VM has failed, because that can have the registers of a vCPU.
const FAILURE: usize = 4096;

const WARNING: &str = "warning";
/// The UEFI variables of the VM. They are not a PCI device.
const UEFI_VARIABLES: &str = "uefi_variables";

/// The longest text that follows the events in a reply.
const RESERVE: usize = "],\"missed\":false,\"next\":9007199254740991},\"continues\":true}\0".len();

/// How the VM has ended. The last event has this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    /// The guest turned its power off.
    PoweredOff,
    /// The API was asked for it.
    Terminated,
    /// The process has received a signal.
    Signal,
    /// The VM could not start or continue, or the process has a defect.
    Error,
}

/// What an event tells. The names are those of the definition of the interface.
#[derive(Debug, Default, PartialEq, Eq)]
struct Content {
    kind: &'static str,
    code: Option<&'static str>,
    /// The PCI slot of the device that it is about.
    slot: Option<PciSlot>,
    /// Its name, if there is no slot for it.
    device: Option<String>,
    /// The ID of the job that it is about.
    job: Option<String>,
    /// All of them after the event, if it changes them.
    pause_reasons: Option<&'static [&'static str]>,
    message: Option<String>,
}

impl Content {
    /// `None` for what the clients do not learn.
    fn of(event: &Event) -> Option<Self> {
        let new = |kind| Self {
            kind,
            ..Self::default()
        };
        let pausing = |kind, reasons| Self {
            pause_reasons: Some(reason_names(reasons)),
            ..new(kind)
        };
        let of_device = |kind, slot: &PciSlot, error: Option<&String>| Self {
            slot: Some(*slot),
            message: error.cloned(),
            ..new(kind)
        };
        let warning = |code, slot, message| Self {
            code: Some(code),
            slot,
            message: Some(message),
            ..new(WARNING)
        };
        // Without a pattern for all others, so that nobody forgets a new one.
        Some(match event {
            Event::Started { paused: true, .. } => pausing("started", PauseReasons::OPERATOR),
            Event::Started { paused: false, .. } => pausing("started", PauseReasons::default()),
            Event::Paused => pausing("paused", PauseReasons::OPERATOR),
            Event::PausedForDisk => pausing("paused", PauseReasons::DISK_ERROR),
            Event::PauseReasonsChanged(reasons) => pausing("pause_reasons_changed", *reasons),
            Event::Resumed => pausing("resumed", PauseReasons::default()),
            // `Started` follows, and whoever has started the process knows that it restores a VM.
            Event::Restored(_) => return None,
            // Nobody could use it: no command takes a value, and the status does not have it.
            Event::NewGenerationId(_) => return None,
            // The state of the VM says that it is restarting.
            Event::ResetWaitsForMemory => return None,
            Event::Reset(reason) => Self {
                code: Some(reset_reason(*reason)),
                ..new("reset")
            },
            Event::Failed { error } => Self {
                message: Some(error.clone()),
                ..new("failed")
            },
            Event::DeviceFailed { slot, error } => of_device("device_failed", slot, Some(error)),
            Event::DiskError { slot, error } => of_device("disk_error", slot, Some(error)),
            Event::DiskWaits { slot, error, .. } => of_device("disk_waits", slot, Some(error)),
            Event::IoNotFinished { slot } => of_device("io_not_finished", slot, None),
            Event::SaveNotFinished => warning(
                "save_not_finished",
                None,
                "the reset waits, because a canceled save has not finished writing its files"
                    .into(),
            ),
            Event::BarsNotAssigned { bars } => {
                let first = bars.first().map(|(id, _)| id.slot);
                let slot = first.filter(|&slot| bars.iter().all(|(id, _)| id.slot == slot));
                warning("bars_not_assigned", slot, bars_not_assigned(bars))
            }
            Event::BarHidden(bar) => warning(
                "bar_hidden",
                Some(bar.slot),
                format!("{bar} does not respond, because its address is not usable"),
            ),
            Event::BarFailed { bar, error } => warning(
                "bar_failed",
                Some(bar.slot),
                format!("the host refused to register {bar}: {error}"),
            ),
            Event::BarNotRemoved { bar, error } => warning(
                "bar_not_removed",
                Some(bar.slot),
                format!("the host refused to remove {bar}: {error}"),
            ),
            // There is no slot, and nothing else has this code.
            Event::VariablesFailed { error } => Self {
                code: Some(UEFI_VARIABLES),
                message: Some(error.clone()),
                ..new("device_failed")
            },
            Event::VariablesDelayed => warning(
                "uefi_variables_delayed",
                None,
                "the guest changes its UEFI variables too often, so it has to wait".into(),
            ),
            Event::VariablesNotRenewable => warning(
                "uefi_variables_not_renewable",
                None,
                "no other process can be started for the UEFI variables any more. The VM goes on, but if \
                 they fail, it ends, and a reset is not possible"
                    .into(),
            ),
            Event::VariablesNote(note) => warning("uefi_variables_note", None, note.to_string()),
            Event::HugePagesMissing(status) => {
                warning("huge_pages_missing", None, status.to_string())
            }
            Event::HugePagesUnknown(status) => {
                warning("huge_pages_unknown", None, status.to_string())
            }
            Event::SleepIgnored { sleep_type } => warning(
                "sleep_ignored",
                None,
                format!("ignored a request of the guest for sleep type {sleep_type}"),
            ),
            Event::SignalNotSent { error } => warning(
                "signal_not_sent",
                None,
                format!(
                    "the host refused to send the signal that stops a vCPU: {error}; this is \
                     repeated while the vCPU does not stop, and can delay a restart or the end"
                ),
            ),
            Event::PauseNotAnnounced { error } => warning(
                "pause_not_announced",
                None,
                format!(
                    "the host refused to tell the guest about a pause: {error}; the VM continues, \
                     but its guest can report that a CPU was stuck"
                ),
            ),
            Event::ClockNotShared(_) => warning(
                "clock_not_shared",
                None,
                "the vCPUs do not share one clock, so the time of the guest can go back; is the \
                 clocksource of the host the TSC?"
                    .into(),
            ),
            Event::MsrsNotSaved { msrs } => warning(
                "msrs_not_saved",
                None,
                format!(
                    "the saved state has no values for some MSRs, which have their initial ones \
                     now: {}",
                    list(msrs)
                ),
            ),
            Event::MsrsLeftOut { msrs } => warning(
                "msrs_left_out",
                None,
                format!(
                    "the saved state has values for some MSRs that this host does not have, and \
                     the guest does not notice that: {}",
                    list(msrs)
                ),
            ),
            Event::RealTimeWentBack { by } => warning(
                "real_time_went_back",
                None,
                format!(
                    "the clock of this host is {:.3} s behind the time at which the VM was saved, so \
                     the VM continues with the time of the save",
                    by.as_secs_f64()
                ),
            ),
            Event::LongStop { stopped } => warning(
                "long_stop",
                None,
                format!(
                    "the guest was stopped for {} s, so programs in it can read wrong times for a \
                     moment now",
                    // Rounded up, so that this is always more than the limit.
                    stopped
                        .as_secs()
                        .saturating_add(u64::from(stopped.subsec_nanos() > 0))
                ),
            ),
        })
    }
}

/// The largest BAR comes first, so that only smaller ones are cut off if the text is too long.
fn bars_not_assigned(bars: &[(BarId, Bar)]) -> String {
    let mut text = "the firmware found no usable addresses for some BARs, so the guest cannot use \
                    their devices unless its operating system finds some, and may not start; one BAR that is too large can be the reason \
                    for all of them: "
        .to_owned();
    for (i, (id, bar)) in bars.iter().enumerate() {
        let separator = if i == 0 { "" } else { ", " };
        let kind = match bar.kind {
            BarKind::Memory32 => "bytes of 32-bit memory",
            BarKind::Memory64 { .. } => "bytes of 64-bit memory",
            BarKind::Ports => "I/O ports",
        };
        let _ = write!(text, "{separator}{id} ({:#x} {kind})", bar.size);
    }
    text
}

/// Pairs of a vCPU and an MSR.
fn list(msrs: &[(u32, u32)]) -> String {
    let mut text = String::new();
    for (vcpu, msr) in msrs {
        let separator = if text.is_empty() { "" } else { ", " };
        let _ = write!(text, "{separator}{msr:#x} of vCPU {vcpu}");
    }
    text
}

/// The text of an event that is only a warning. Others have their own kind, and no text here.
pub fn warning_text(event: &Event) -> Option<String> {
    let content = Content::of(event)?;
    content.message.filter(|_| content.kind == WARNING)
}

/// An event in the buffer.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Entry {
    sequence: u64,
    time_ms: u64,
    boot: u64,
    kind: &'static str,
    code: Option<&'static str>,
    device: Option<String>,
    job: Option<String>,
    pause_reasons: Option<&'static [&'static str]>,
    message: Option<String>,
    /// The longest `message`.
    limit: usize,
}

impl Entry {
    /// About as much memory as it needs.
    fn size(&self) -> usize {
        let texts = [&self.device, &self.job, &self.message]
            .into_iter()
            .flatten();
        size_of::<Self>() + texts.map(String::len).sum::<usize>()
    }

    /// Writes the type `Event` of the definition.
    fn write(&self, to: ValueWriter<'_>) {
        to.object(|event| {
            event.member("sequence").integer(self.sequence);
            event.member("time_ms").integer(self.time_ms);
            event.member("boot").integer(self.boot);
            event.member("kind").string(self.kind);
            if let Some(code) = self.code {
                event.member("code").string(code);
            }
            if let Some(device) = &self.device {
                event.member("device").string(device);
            }
            if let Some(job) = &self.job {
                event.member("job").string(job);
            }
            if let Some(reasons) = self.pause_reasons {
                event.member("pause_reasons").array(|to| {
                    for reason in reasons {
                        to.element().string(reason);
                    }
                });
            }
            if let Some(message) = &self.message {
                event.member("message").shortened(message, self.limit);
            }
        });
    }
}

#[derive(Debug, Default)]
struct Buffer {
    /// The last one has the number `last`, and each has one more than the one before.
    entries: VecDeque<Arc<Entry>>,
    last: u64,
    /// Of all entries.
    size: usize,
    /// The last event was the end.
    is_over: bool,
    /// The thread that sends the events, if there is one.
    subscribers: Option<Signal>,
}

/// The last events of the VM, and how many there were. All copies are the same buffer.
///
/// Nobody waits for anything while they have the lock of this. Others can be held before it.
#[derive(Debug, Clone, Default)]
pub struct Events(Arc<Mutex<Buffer>>);

impl Events {
    fn lock(&self) -> MutexGuard<'_, Buffer> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Adds an event of the VM with this number of resets. What it is about has to be visible in
    /// [`Operator::status`](super::Operator::status) already. `names` are those of the devices by
    /// their PCI slot.
    ///
    /// Not every event is for clients. After [`Self::add_end`], none is.
    pub fn add(&self, boot: u64, event: &Event, names: &[(PciSlot, DeviceId)]) {
        if let Some(content) = Content::of(event) {
            self.push(boot, content, names, false);
        }
    }

    /// The process waits for the guest to turn its power off, because it has received a signal with
    /// this name.
    pub fn add_shutting_down(&self, boot: u64, signal: &'static str) {
        let content = Content {
            kind: "shutting_down",
            code: Some(signal),
            ..Content::default()
        };
        self.push(boot, content, &[], false);
    }

    /// A job is in this state now. `device` is the one that it changes. The text tells why it has not
    /// succeeded.
    pub(super) fn add_job(
        &self,
        boot: u64,
        job: String,
        state: &'static str,
        device: Option<String>,
        message: Option<String>,
    ) {
        let content = Content {
            kind: "job",
            code: Some(state),
            job: Some(job),
            device,
            message,
            ..Content::default()
        };
        self.push(boot, content, &[], false);
    }

    /// It is decided how the process ends. This is the last event, and the first call counts.
    pub fn add_end(&self, boot: u64, reason: EndReason, message: Option<String>) {
        let content = Content {
            kind: "ended",
            code: Some(match reason {
                EndReason::PoweredOff => "powered_off",
                EndReason::Terminated => "terminated",
                EndReason::Signal => "signal",
                EndReason::Error => "error",
            }),
            message,
            ..Content::default()
        };
        self.push(boot, content, &[], true);
    }

    fn push(&self, boot: u64, content: Content, names: &[(PciSlot, DeviceId)], is_end: bool) {
        let limit = match (content.kind, content.code) {
            ("failed", _) | ("ended", Some("error")) => FAILURE,
            _ => MESSAGE,
        };
        let message = content.message.map(|message| {
            let mut message = one_line(&message);
            // Enough to see later that it is too long.
            message.truncate(message.floor_char_boundary(limit + 4));
            message.shrink_to_fit();
            message
        });
        let of_slot = content.slot.and_then(|slot| {
            let (_, name) = names.iter().find(|(s, _)| *s == slot)?;
            Some(name.id.clone())
        });
        let device = content.device.or(of_slot);
        let subscribers = {
            let mut buffer = self.lock();
            if buffer.is_over {
                return;
            }
            buffer.is_over = is_end;
            buffer.last += 1;
            let time = SystemTime::now().duration_since(UNIX_EPOCH);
            let entry = Entry {
                sequence: buffer.last,
                time_ms: time.map_or(0, |time| time.as_millis() as u64),
                boot,
                kind: content.kind,
                code: content.code,
                device,
                job: content.job,
                pause_reasons: content.pause_reasons,
                message,
                limit,
            };
            buffer.size += entry.size();
            buffer.entries.push_back(Arc::new(entry));
            while buffer.entries.len() > MAX_EVENTS || buffer.size > MAX_SIZE {
                let oldest = buffer.entries.pop_front();
                buffer.size -= oldest.map_or(0, |entry| entry.size());
            }
            buffer.subscribers.clone()
        };
        if let Some(subscribers) = subscribers {
            subscribers.send();
        }
    }

    /// The number of the last event. Whoever reads this first and then the state sees everything
    /// that has happened up to that event.
    pub fn last(&self) -> u64 {
        self.lock().last
    }

    /// Whether the last event has come.
    pub(super) fn is_over(&self) -> bool {
        self.lock().is_over
    }

    /// Sends this signal after each event from now on.
    pub(super) fn wake(&self, signal: Signal) {
        self.lock().subscribers = Some(signal);
    }

    /// After which event a new subscriber begins: the one that it has chosen, or the last one until
    /// now. If the VM has ended, it still learns that. `None` if there is no such event yet.
    pub(super) fn begin(&self, after: Option<u64>) -> Option<u64> {
        let buffer = self.lock();
        match after {
            Some(after) => (after <= buffer.last).then_some(after),
            None => Some(buffer.last - u64::from(buffer.is_over)),
        }
    }

    /// The events after this one, as far as they are still there.
    pub(super) fn after(&self, position: u64) -> Batch {
        let buffer = self.lock();
        let lost = buffer.last - buffer.entries.len() as u64;
        let known = position.saturating_sub(lost);
        Batch {
            // Only the references, so that nobody waits until they are written.
            events: buffer
                .entries
                .iter()
                .skip(known as usize)
                .cloned()
                .collect(),
            position,
            missed: position < lost,
            is_over: buffer.is_over,
        }
    }
}

/// Events for one subscriber.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Batch {
    events: Vec<Arc<Entry>>,
    position: u64,
    /// There were others before them.
    missed: bool,
    /// No further ones follow.
    is_over: bool,
}

/// A reply of `Subscribe`.
pub(super) struct Reply {
    /// With the NUL byte at its end.
    pub(super) message: Vec<u8>,
    /// The number of the last event until now.
    pub(super) position: u64,
    pub(super) is_last: bool,
}

impl Batch {
    /// Whether there is nothing to tell.
    pub(super) fn is_empty(&self) -> bool {
        self.events.is_empty() && !self.is_over
    }

    /// Writes as many events as one message can have. The first one always fits.
    pub(super) fn write(&self) -> Result<Reply, TooLong> {
        let mut position = self.position;
        let mut is_last = false;
        let message = write_message(|message| {
            message.member("parameters").object(|parameters| {
                parameters.member("events").array(|to| {
                    for event in &self.events {
                        if !to.element_if_it_fits(RESERVE, |to| event.write(to)) {
                            break;
                        }
                        position = event.sequence;
                    }
                });
                parameters.member("missed").boolean(self.missed);
                parameters.member("next").integer(position);
            });
            let last = self.events.last();
            is_last = self.is_over && last.is_none_or(|event| event.sequence == position);
            if !is_last {
                message.member("continues").boolean(true);
            }
        })?;
        Ok(Reply {
            message,
            position,
            is_last,
        })
    }
}
