//! The state of a vCPU, for saving and restoring a VM (S-L1, S-L2, D-6).
//!
//! [`Vcpu::state`] reads everything from a vCPU that is stopped. A state can only be
//! given to a vCPU that has never run, and all vCPUs of a VM go through the steps
//! together: [`Vm::create_vcpus_to_restore`] returns [`NewVcpus`], and only the last step
//! returns [`Vcpu`]s, which can run.
//!
//! | Item | KVM calls | Step of S-L2 |
//! |---|---|---|
//! | Whether the vCPU runs, is halted, or waits for INIT or SIPI | `MP_STATE` | 4 |
//! | General registers, RIP, RFLAGS | `REGS` | 4 |
//! | Segments, descriptor tables, control registers, EFER, base and mode of the LAPIC, PDPTRs | `SREGS2` | 4 |
//! | x87, SSE, AVX and later extensions, PKRU | `GET_XSAVE2`, `SET_XSAVE` | 4 |
//! | XCR0 | `XCRS` | 4 |
//! | DR0 to DR3, DR6, DR7 | `DEBUGREGS` | 4 |
//! | LAPIC, with what is left of its timer | `LAPIC` | 6 |
//! | MSRs that `msrs.rs` lists | `MSRS` | 7 |
//! | Exceptions, interrupts and NMIs on their way to the guest, the NMI mask, the interrupt shadow, SMM, a latched INIT, a triple fault | `VCPU_EVENTS` | 8 |
//! | TSC deadline of the LAPIC timer | `MSRS` | 9 |
//!
//! Not part of the state:
//!
//! - Nested virtualization is not saved. [`Vcpu::state`] fails if the guest uses it.
//! - The vector of a SIPI. Reading the MP state makes KVM deliver it.
//! - An SMI for a vCPU that waits for a SIPI. Linux 6.12 cannot restore both, and the VMs
//!   have no SMM. [`VcpuState::discarded_smi`] tells that it happened.
//! - The interrupt shadow of a guest that executes single steps. KVM cannot set the debug
//!   exception that belongs to it. [`VcpuState::discarded_shadow`] tells that it happened.
//! - The EOI of a level-triggered interrupt that KVM has not reported to the IOAPIC yet.
//!   No call shows it. [`StoppedInterrupts::state`](crate::interrupts::StoppedInterrupts::state)
//!   corrects the state of the IOAPIC instead (S-L1).
//! - `SREGS` and `FPU` contain nothing that is not in the table.
//! - The CPUID belongs to the configuration of the VM, and the TSC to its clocks
//!   ([`crate::clock`]).
//!
//! A state that comes from a file is not trusted. `efer.rs` checks EFER with the CPUID of the
//! guest, so that this does not depend on the host. KVM refuses other wrong values, but it
//! ignores or changes others without an error. [`TimedVcpus::finish`] therefore reads
//! everything again, and fails if anything differs. Only these values are not compared,
//! because they change with the time or KVM calculates them: what is left of the timer of
//! the LAPIC, a new request of its interrupt with its trigger mode, the processor priority, and the TSC deadline.
//! Some values that no CPU can have stay as they are, such as reserved bits of RFLAGS. The
//! guest then stops when it runs, and nothing else is harmed.

use std::fmt;
use std::ops::Deref;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use kvm_bindings::{
    KVM_MP_STATE_HALTED, KVM_MP_STATE_INIT_RECEIVED, KVM_MP_STATE_RUNNABLE,
    KVM_MP_STATE_UNINITIALIZED, KVM_STATE_NESTED_FORMAT_SVM, KVM_STATE_NESTED_FORMAT_VMX,
    KVM_STATE_NESTED_GIF_SET, KVM_VCPUEVENT_VALID_NMI_PENDING, KVM_VCPUEVENT_VALID_PAYLOAD,
    KVM_VCPUEVENT_VALID_SHADOW, KVM_VCPUEVENT_VALID_SMM, KVM_VCPUEVENT_VALID_TRIPLE_FAULT,
    KVM_X86_SHADOW_INT_MOV_SS, kvm_debugregs, kvm_mp_state, kvm_nested_state, kvm_regs,
    kvm_segment, kvm_sregs2, kvm_vcpu_events, kvm_xcr, kvm_xcrs, kvm_xsave,
};
use kvm_ioctls::{Cap, KvmNestedStateBuffer, VcpuFd};

use crate::clock::{self, ClockError, ClockMoment, ClockState, ClockStatus, GuestPages, VcpuClock};
use crate::saved::ItemError;
use crate::saved::format::record;
use crate::vcpu::{FirstRunError, Vcpu};
use crate::vm::VmError;

mod efer;
mod first_run;
mod lapic;
mod msrs;

pub use lapic::{LapicState, Timer, TimerMode};
pub use msrs::Msr;
pub(crate) use msrs::{HostMsrs, MsrList};

#[cfg(doc)]
use crate::vm::Vm;

/// The MSRs that tell the guest about this vCPU, and that it cannot change (S-V1).
pub(crate) fn features(saved: &VcpuState) -> Vec<Msr> {
    msrs::features(&saved.msrs)
}

/// Gives a vCPU that has not run yet the [`features`] of a saved one.
pub(crate) fn write_features(vcpu: &Vcpu, features: &[Msr]) -> Result<(), VmError> {
    let vcpu_id = vcpu.id();
    msrs::write(vcpu.fd(), features).map_err(|error| VmError::SavedFeatures {
        vcpu: vcpu_id,
        error,
    })
}

/// The parts of the events that KVM reports as valid. It ignores the others.
const EVENTS: u32 = KVM_VCPUEVENT_VALID_NMI_PENDING
    | KVM_VCPUEVENT_VALID_SHADOW
    | KVM_VCPUEVENT_VALID_SMM
    | KVM_VCPUEVENT_VALID_PAYLOAD
    | KVM_VCPUEVENT_VALID_TRIPLE_FAULT;

/// Why the state of a vCPU could not be read or written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StateError {
    /// KVM refused one item.
    Kvm {
        /// The failed operation, which names the item.
        operation: &'static str,
        /// The error that KVM returned.
        source: kvm_ioctls::Error,
    },
    /// The last run did not end with [`Stop::Requested`](crate::vcpu::Stop::Requested), so
    /// an access can be incomplete.
    NotPaused,
    /// The guest uses nested virtualization, whose state is not saved.
    Nested,
    /// The state belongs to a vCPU with another ID.
    WrongVcpu {
        /// ID of the vCPU that should get the state.
        vcpu: u32,
        /// ID in the state.
        state: u32,
    },
    /// The XSAVE data is too short, or it is longer than on this host and the rest is not 0.
    XsaveSize {
        /// The size that KVM uses.
        expected: usize,
        /// The size of the data.
        found: usize,
    },
    /// This item has a form that is not known.
    Unknown(&'static str),
    /// The CPUID of the guest does not allow these bits of EFER.
    UnusableEfer(u64),
    /// No vCPU can have these two items together.
    Conflict(&'static str, &'static str),
    /// KVM did not keep the value of this item.
    Changed(&'static str),
    /// KVM did not keep the value of this MSR.
    ChangedMsr(u32),
    /// KVM refused to read this MSR.
    ReadMsr(u32),
    /// KVM refused the value of this MSR.
    WriteMsr(u32),
    /// The state has an MSR that this host or this guest does not have.
    UnknownMsr(u32),
    /// The state lacks this MSR.
    MissingMsr(u32),
    /// The state has this MSR more than once.
    RepeatedMsr(u32),
    /// This MSR tells the guest about features that this host does not have.
    OtherFeatures(u32),
    /// The CPU of this host has a weakness that this MSR tells, and the guest does not know about
    /// it: the state has another value, or lacks the MSR.
    UnknownWeakness(u32),
    /// The clocks were read from another VM.
    OtherClocks,
    /// The vCPU has run since the clocks were read.
    OldClocks,
}

impl fmt::Display for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Kvm { operation, source } => write!(f, "cannot {operation}: {source}"),
            Self::NotPaused => write!(f, "the vCPU was not stopped by a request"),
            Self::Nested => write!(f, "the guest uses nested virtualization"),
            Self::WrongVcpu { vcpu, state } => {
                write!(f, "vCPU {vcpu} cannot have the state of vCPU {state}")
            }
            Self::XsaveSize { expected, found } => {
                write!(
                    f,
                    "the XSAVE data has {found} bytes, but this host uses {expected}"
                )
            }
            Self::Unknown(item) => write!(f, "the form of this item is unknown: {item}"),
            Self::UnusableEfer(bits) => {
                write!(
                    f,
                    "the CPUID of the guest does not allow these bits of EFER: {bits:#x}"
                )
            }
            Self::Conflict(one, other) => write!(f, "the {one} contradicts the {other}"),
            Self::Changed(item) => write!(f, "KVM does not keep the value of this item: {item}"),
            Self::ChangedMsr(index) => write!(f, "KVM does not keep the value of MSR {index:#x}"),
            Self::ReadMsr(index) => write!(f, "cannot read MSR {index:#x}"),
            Self::WriteMsr(index) => write!(f, "cannot write MSR {index:#x}"),
            Self::UnknownMsr(index) => write!(f, "this VM does not have MSR {index:#x}"),
            Self::MissingMsr(index) => write!(f, "the state lacks MSR {index:#x}"),
            Self::RepeatedMsr(index) => write!(f, "the state has MSR {index:#x} twice"),
            Self::OtherFeatures(index) => write!(
                f,
                "this host cannot provide the features that MSR {index:#x} tells the guest"
            ),
            Self::UnknownWeakness(index) => write!(
                f,
                "the CPU of this host has a weakness that the guest does not know about \
                 (MSR {index:#x})"
            ),
            Self::OtherClocks => write!(f, "the clocks belong to another VM"),
            Self::OldClocks => write!(f, "the vCPU has run since the clocks were read"),
        }
    }
}

impl std::error::Error for StateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Kvm { source, .. } => Some(source),
            _ => None,
        }
    }
}

fn failed(operation: &'static str) -> impl FnOnce(kvm_ioctls::Error) -> StateError {
    move |source| StateError::Kvm { operation, source }
}

/// Everything that [`Vcpu::state`] reads. The module lists the items.
#[derive(Debug, Clone, PartialEq)]
pub struct VcpuState {
    /// ID of the vCPU.
    pub id: u32,
    /// `KVM_MP_STATE_*`.
    pub mp_state: u32,
    /// General registers, RIP and RFLAGS.
    pub general: kvm_regs,
    /// Segments, control registers, descriptor tables and PDPTRs.
    pub special: kvm_sregs2,
    /// The XSAVE area, in the format of `KVM_GET_XSAVE2`.
    pub xsave: Vec<u8>,
    /// The enabled XSAVE features.
    pub xcr0: u64,
    /// The debug registers.
    pub debug: kvm_debugregs,
    /// The LAPIC.
    pub lapic: LapicState,
    /// The MSRs, in any order.
    pub msrs: Vec<Msr>,
    /// When the timer of the LAPIC ends in the mode that uses the TSC, or 0.
    pub tsc_deadline: u64,
    /// What the guest has not received yet, and what delays it.
    pub events: kvm_vcpu_events,
    /// Whether an SMI was removed from `events`. This is only for the log. A restore
    /// ignores it.
    pub discarded_smi: bool,
    /// Whether an interrupt shadow was removed from `events`. This is only for the log too.
    pub discarded_shadow: bool,
}

/// No CPU has so much yet: with all features of today, it is less than 12 KiB.
const MAX_XSAVE: usize = 64 << 10;
/// More than KVM lists, and what `msrs.rs` adds.
const MAX_MSRS: usize = 1024;

record!(VcpuState {
    id: u32,
    mp_state: u32,
    general: kvm_regs,
    special: kvm_sregs2,
    xsave: Vec<u8> [MAX_XSAVE],
    xcr0: u64,
    debug: kvm_debugregs,
    lapic: LapicState,
    msrs: Vec<Msr> [MAX_MSRS],
    tsc_deadline: u64,
    events: kvm_vcpu_events,
    discarded_smi: bool,
    discarded_shadow: bool,
} check |state: &VcpuState| {
    check_items(state).map_err(|e| match e {
        StateError::Unknown(item) => ItemError::Value(item),
        StateError::Conflict(one, other) => ItemError::Conflict(one, other),
        _ => ItemError::Value("the state of a vCPU"),
    })
});

impl VcpuState {
    /// Fails if this state, which KVM has now, is not the one that it was given.
    fn check_kept(&self, given: &Self) -> Result<(), StateError> {
        // Names all fields, so that none can be forgotten.
        let Self {
            id,
            mp_state,
            general,
            special,
            xsave,
            xcr0,
            debug,
            lapic,
            msrs,
            // Written later.
            tsc_deadline: _,
            events,
            discarded_smi: _,
            discarded_shadow: _,
        } = self;
        let items = [
            (*id == given.id, "ID"),
            (*mp_state == given.mp_state, "MP state"),
            (*general == given.general, "general registers"),
            (*special == given.special, "special registers"),
            (*xsave == given.xsave, "XSAVE data"),
            (*xcr0 == given.xcr0, "XCR0"),
            (*debug == given.debug, "debug registers"),
            // The register that turns it on is compared above.
            (
                lapic.has_kept(&given.lapic, lapic_is_enabled(given)),
                "LAPIC",
            ),
            (*events == given.events, "events"),
        ];
        if let Some((_, item)) = items.iter().find(|(same, _)| !same) {
            return Err(StateError::Changed(item));
        }
        // Both are in the same order, but this state can have more.
        let mut now = msrs.iter();
        let lost = given.msrs.iter().find(|msr| !now.any(|m| m == *msr));
        lost.map_or(Ok(()), |msr| Err(StateError::ChangedMsr(msr.index)))
    }
}

/// A state that belongs to the moment of the clocks of its VM ([`Vcpu::state_since`]).
///
/// It cannot be changed, so it always tells what the vCPU really had. Only such a state can
/// correct the IOAPIC ([`StoppedInterrupts::state`](crate::interrupts::StoppedInterrupts::state)).
#[derive(Debug, Clone, PartialEq)]
pub struct StateAtClocks {
    /// The VM, by [`VmKeepAlive::id`](crate::vm::VmKeepAlive::id).
    vm: u64,
    /// The moment, by [`ClockMoment::id`].
    moment: u64,
    state: VcpuState,
}

impl StateAtClocks {
    pub(crate) fn vm(&self) -> u64 {
        self.vm
    }

    pub(crate) fn moment(&self) -> u64 {
        self.moment
    }

    /// The state without its origin, for the saved data.
    pub fn into_state(self) -> VcpuState {
        self.state
    }
}

impl Deref for StateAtClocks {
    type Target = VcpuState;

    fn deref(&self) -> &VcpuState {
        &self.state
    }
}

impl Vcpu {
    /// Reads the state (S-L1). This does not change what the guest will do, so the vCPU
    /// can also continue.
    ///
    /// The vCPU must not have run, or its last run must have ended because of a stop
    /// request. This is always so in [`Paused::on_each`](crate::vcpu_threads::Paused).
    ///
    /// A LAPIC timer goes on while the vCPU is stopped. If the clocks of the VM are saved too,
    /// use [`Self::state_since`].
    pub fn state(&self) -> Result<VcpuState, StateError> {
        self.read_state()
    }

    /// Reads what [`Vm::clocks`] needs of every vCPU. The vCPU must be stopped. It is best to
    /// call both quickly one after the other, because the timer of the LAPIC goes on.
    pub fn clock(&self) -> Result<VcpuClock, StateError> {
        let tsc_offset = self.tsc_offset().map_err(|error| match error {
            VmError::Kvm { operation, source } => StateError::Kvm { operation, source },
            _ => StateError::Unknown("TSC offset"),
        })?;
        // KVM handles a pending INIT here, which resets the LAPIC. If that came later, the timer
        // would not belong to the state (S-L1).
        self.fd()
            .get_mp_state()
            .map_err(failed("read the MP state"))?;
        let (tsc_deadline, lapic, read) = read_timer(self.fd())?;
        Ok(VcpuClock {
            vm: self.vm().id(),
            vcpu: self.id(),
            runs: self.runs(),
            tsc_offset,
            lapic,
            tsc_deadline,
            read,
        })
    }

    /// As [`Self::state`], but the timer of the LAPIC is as at the moment at which the clocks
    /// were read (S-L1). It goes on while the devices are stopped, which can take long, and the
    /// guest would get its interrupt too early after a restore.
    ///
    /// An INIT that a device has sent in the meantime is in the state, and has ended the timer.
    ///
    /// Fails if the vCPU has run since [`Self::clock`].
    pub fn state_since(&self, clocks: &ClockMoment) -> Result<StateAtClocks, StateError> {
        let known = clocks.of(self.vm().id(), self.id());
        let (known, until_clocks) = known.ok_or(StateError::OtherClocks)?;
        if known.runs != self.runs() {
            return Err(StateError::OldClocks);
        }
        let mut state = self.read_state()?;
        let since = known.read[0].elapsed();
        let lapic_is_enabled = lapic_is_enabled(&state);
        let VcpuState {
            lapic,
            tsc_deadline,
            ..
        } = &mut state;
        lapic.move_timer_to_clocks(tsc_deadline, known, since, until_clocks, lapic_is_enabled);
        // The state was changed, and a mistake should show while the VM still exists.
        check_items(&state)?;
        self.msrs().check_efer(&state.special)?;
        Ok(StateAtClocks {
            vm: known.vm,
            moment: clocks.id(),
            state,
        })
    }

    fn read_state(&self) -> Result<VcpuState, StateError> {
        if !self.is_complete() {
            return Err(StateError::NotPaused);
        }
        let fd = self.fd();
        // First, because KVM handles a pending INIT or SIPI here, which changes registers.
        let mp_state = fd.get_mp_state().map_err(failed("read the MP state"))?;
        let mp_state = mp_state.mp_state;
        check_mp_state(mp_state)?;
        if !nested_state_is_empty(self)? {
            return Err(StateError::Nested);
        }
        let special = special_registers(fd)?;
        let msrs = self.msrs().read(fd)?;
        let (tsc_deadline, lapic, _) = read_timer(fd)?;
        let mut state = VcpuState {
            id: self.id(),
            mp_state,
            general: fd
                .get_regs()
                .map_err(failed("read the general registers"))?,
            special,
            xsave: xsave(self)?,
            xcr0: xcr0(fd)?,
            debug: debug_registers(fd)?,
            msrs,
            tsc_deadline,
            lapic,
            // Last, because the other calls can change the events.
            events: events(fd)?,
            discarded_smi: false,
            discarded_shadow: false,
        };
        if state.mp_state == KVM_MP_STATE_INIT_RECEIVED && state.events.smi.pending != 0 {
            state.events.smi.pending = 0;
            state.discarded_smi = true;
        }
        if has_impossible_shadow(&state) {
            state.events.interrupt.shadow = 0;
            state.discarded_shadow = true;
        }
        Ok(state)
    }
}

/// Why the states of the vCPUs could not be restored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreError {
    /// The number of states is not the number of vCPUs.
    Count {
        /// Number of vCPUs.
        vcpus: usize,
        /// Number of states.
        states: usize,
    },
    /// The state of one vCPU could not be restored.
    Vcpu {
        /// ID of the vCPU.
        id: u32,
        /// What failed.
        error: StateError,
    },
    /// This vCPU could not run for the first time without the guest.
    FirstRun {
        /// ID of the vCPU.
        id: u32,
        /// What failed.
        error: FirstRunError,
    },
    /// The thread that limits the time of these runs could not be created.
    Watch(String),
    /// These runs took longer than this.
    TooSlow(Duration),
}

impl fmt::Display for RestoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Count { vcpus, states } => {
                write!(f, "there are {states} states for {vcpus} vCPUs")
            }
            Self::Vcpu { id, error } => write!(f, "cannot restore vCPU {id}: {error}"),
            Self::FirstRun { id, error } => write!(f, "cannot restore vCPU {id}: {error}"),
            Self::Watch(e) => write!(f, "cannot limit the time for the vCPUs: {e}"),
            Self::TooSlow(limit) => write!(
                f,
                "the vCPUs were not ready for their states after {} seconds",
                limit.as_secs_f64()
            ),
        }
    }
}

impl std::error::Error for RestoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Count { .. } | Self::Watch(_) | Self::TooSlow(_) => None,
            Self::Vcpu { error, .. } => Some(error),
            Self::FirstRun { error, .. } => Some(error),
        }
    }
}

/// All vCPUs of a VM. They have never run and still have their initial state.
#[derive(Debug)]
pub struct NewVcpus(Vec<Vcpu>);

impl NewVcpus {
    pub(crate) fn new(vcpus: Vec<Vcpu>) -> Self {
        Self(vcpus)
    }

    pub(crate) fn vcpus(&self) -> &[Vcpu] {
        &self.0
    }

    /// Writes the parts of the states that do not depend on the clocks (step 4 of S-L2),
    /// and checks the others as far as possible. The states must be in the order of the
    /// vCPUs. The RAM must already have its content.
    ///
    /// After an error, the VM is of no use.
    pub fn prepare(self, states: Vec<VcpuState>) -> Result<PreparedVcpus, RestoreError> {
        let Self(vcpus) = self;
        if vcpus.len() != states.len() {
            return Err(RestoreError::Count {
                vcpus: vcpus.len(),
                states: states.len(),
            });
        }
        // Before KVM gets the MSRs, because it writes to these pages.
        let first = vcpus.first();
        let pages = first.map(|vcpu| GuestPages::read(vcpu.vm().ram(), &states));
        let frequency = first.and_then(|vcpu| vcpu.vm().tsc_frequency());
        let has_registers = !frequency.is_some_and(|frequency| frequency.is_scaled());
        let prepare = |(vcpu, state): (Vcpu, _)| {
            let id = vcpu.id();
            let prepared = prepare(vcpu, state, has_registers);
            prepared.map_err(|error| RestoreError::Vcpu { id, error })
        };
        let vcpus = vcpus.into_iter().zip(states).map(prepare);
        Ok(PreparedVcpus {
            vcpus: vcpus.collect::<Result<_, _>>()?,
            has_registers,
            pages,
        })
    }
}

/// Proof that the clocks of a VM are set (step 5 of S-L2). The timers of the LAPICs begin
/// to count when they are written, so this must come first.
#[derive(Debug)]
struct ClocksSet {
    /// They had the saved values and `advance` at this time, or earlier.
    since: Instant,
    /// The time that the guest misses. It is also missing in what is left of the timers.
    advance: Duration,
}

impl ClocksSet {
    /// How far the clocks are now after the save, or a little less.
    fn time_since_save(&self) -> Duration {
        self.advance.saturating_add(self.since.elapsed())
    }
}

/// All vCPUs of a VM, with a part of their states. They need the clocks of the VM next.
#[derive(Debug)]
pub struct PreparedVcpus {
    vcpus: Vec<PreparedVcpu>,
    /// Whether the registers are written. If not, the vCPUs may have to run once before that.
    has_registers: bool,
    /// `None` if there are no vCPUs.
    pages: Option<GuestPages>,
}

/// As [`PreparedVcpus`], but the clocks of the VM are set and go on.
#[derive(Debug)]
pub struct TimedVcpus {
    /// The VM of all of them.
    vm: u64,
    vcpus: Vec<PreparedVcpu>,
    /// As in [`PreparedVcpus`].
    has_registers: bool,
    clocks: ClocksSet,
    clock_status: ClockStatus,
    clock_error: Duration,
}

/// All vCPUs of a VM, which can run now.
#[derive(Debug)]
pub struct RestoredVcpus {
    /// The vCPUs, in the order of their IDs.
    pub vcpus: Vec<Vcpu>,
    /// IDs of those that get an interrupt of their timer at once, although it may not have
    /// been due (TIME-07d, S-T3).
    pub timer_interrupts_added: Vec<u32>,
    /// MSRs that KVM has here and the states lack: ID of the vCPU, number of the MSR. They
    /// have their initial values.
    pub missing_msrs: Vec<(u32, u32)>,
    /// MSRs that the states have and KVM lacks here: ID of the vCPU, number of the MSR. Their
    /// values were 0, and no guest can notice that they are gone (S-L2).
    pub msrs_left_out: Vec<(u32, u32)>,
    /// What the LAPICs were given. It is private, so that only [`TimedVcpus::finish`] can
    /// create this value, which proves that the LAPICs are complete.
    lapics: Vec<LapicState>,
    /// The VM of the vCPUs, by [`VmKeepAlive::id`](crate::vm::VmKeepAlive::id).
    vm: u64,
}

impl RestoredVcpus {
    pub(crate) fn vm(&self) -> u64 {
        self.vm
    }

    pub(crate) fn lapics(&self) -> &[LapicState] {
        &self.lapics
    }
}

impl PreparedVcpus {
    /// Sets the clocks of the VM to the saved ones (step 5 of S-L2). `advance` is the time that
    /// the guest is to miss; if it is 0, the clocks continue from the save.
    ///
    /// The clocks go on from here, so the guest should run soon.
    ///
    /// If the guest had another TSC frequency than its host, kvmclock continues from the last time that
    /// the guest could read, which is a little later than the saved one (S-T3).
    ///
    /// [`TimedVcpus::finish`] shortens what is left of the LAPIC timers by the same time (S-T3).
    ///
    /// After an error, the VM is of no use.
    pub fn set_clocks(
        self,
        state: &ClockState,
        advance: Duration,
    ) -> Result<TimedVcpus, ClockError> {
        let Self {
            vcpus: prepared,
            has_registers,
            pages,
        } = self;
        let vcpus: Vec<_> = prepared.iter().map(|p| &p.vcpu).collect();
        let (Some(first), Some(pages)) = (vcpus.first(), &pages) else {
            // No topology is without vCPUs.
            let values = state.tsc.len();
            return Err(VmError::VcpuCount { vcpus: 0, values }.into());
        };
        let vm = first.vm().id();
        let (clock_status, since, error) = clock::set(first.vm(), &vcpus, state, pages, advance)?;
        Ok(TimedVcpus {
            vm,
            vcpus: prepared,
            has_registers,
            clocks: ClocksSet { since, advance },
            clock_status,
            clock_error: Duration::from_nanos(error),
        })
    }
}

impl TimedVcpus {
    /// Whether the vCPUs will share one clock (S-T1).
    pub fn clock_status(&self) -> ClockStatus {
        self.clock_status
    }

    /// How far from the same moment of the save the clocks can be.
    pub(crate) fn clock_error(&self) -> Duration {
        self.clock_error
    }

    /// When kvmclock had been set, or a little later.
    pub(crate) fn clocks_set_at(&self) -> Instant {
        self.clocks.since
    }

    /// Writes the rest of the states (steps 6 to 9 of S-L2), and checks that KVM has kept
    /// all of them. No vCPU can run before all of them are complete.
    ///
    /// If the vCPUs share one clock and the CPU scales their TSC, each of them also runs once before
    /// it gets its registers, without executing anything, so that kvmclock does not go back later
    /// (S-T3).
    ///
    /// After an error, the VM is of no use.
    pub fn finish(self) -> Result<RestoredVcpus, RestoreError> {
        if !self.has_registers && self.clock_status.is_common() {
            self.run_once(first_run::EMPTY, first_run::LIMIT)?
                .finish_states()
        } else {
            self.finish_states()
        }
    }

    /// Lets each vCPU run at `address`, where it finds nothing. Tests can use another `address`, and
    /// another `limit`.
    fn run_once(mut self, address: u64, limit: Duration) -> Result<Self, RestoreError> {
        // Otherwise, the vCPU could find what the guest has in its memory.
        assert!(!self.has_registers, "the vCPUs are as after a reset");
        let stops = self.vcpus.iter().map(|p| p.vcpu.stop_handle()).collect();
        first_run::with_limit(stops, limit, || {
            self.vcpus.iter_mut().try_for_each(|prepared| {
                let id = prepared.vcpu.id();
                let result = prepared.vcpu.run_nowhere(address);
                result.map_err(|error| RestoreError::FirstRun { id, error })
            })
        })?;
        Ok(self)
    }

    fn finish_states(self) -> Result<RestoredVcpus, RestoreError> {
        let mut restored = RestoredVcpus {
            vcpus: Vec::with_capacity(self.vcpus.len()),
            timer_interrupts_added: Vec::new(),
            missing_msrs: Vec::new(),
            msrs_left_out: Vec::new(),
            lapics: Vec::with_capacity(self.vcpus.len()),
            vm: self.vm,
        };
        for prepared in self.vcpus {
            let PreparedVcpu {
                vcpu,
                state,
                missing_msrs,
                msrs_left_out,
            } = prepared;
            let id = vcpu.id();
            if !self.has_registers {
                let result = write_registers(&vcpu, &state);
                result.map_err(|error| RestoreError::Vcpu { id, error })?;
            }
            let with_id = |index| (id, index);
            let missing = missing_msrs.into_iter().map(with_id);
            restored.missing_msrs.extend(missing);
            let left_out = msrs_left_out.into_iter().map(with_id);
            restored.msrs_left_out.extend(left_out);
            let result = set_lapic(&vcpu, &state, &self.clocks)
                .and_then(|lapic| set_msrs(&vcpu, &state, lapic))
                .and_then(|msrs| finish(&vcpu, &state, msrs))
                .and_then(|compared| set_timer(&vcpu, &state, compared));
            if result.map_err(|error| RestoreError::Vcpu { id, error })? {
                restored.timer_interrupts_added.push(id);
            }
            restored.vcpus.push(vcpu);
            restored.lapics.push(state.lapic);
        }
        Ok(restored)
    }
}

#[derive(Debug)]
struct PreparedVcpu {
    vcpu: Vcpu,
    /// Checked, and in the form that KVM returns.
    state: VcpuState,
    missing_msrs: Vec<u32>,
    msrs_left_out: Vec<u32>,
}

/// Fails if the items contradict each other. A state that was read from a VM never does.
///
/// EFER needs the CPUID of the guest, so [`MsrList::check_efer`] checks it.
fn check_items(state: &VcpuState) -> Result<(), StateError> {
    check_mp_state(state.mp_state)?;
    check_events(&state.events)?;
    let smi = &state.events.smi;
    if state.mp_state == KVM_MP_STATE_INIT_RECEIVED && (smi.pending != 0 || smi.smm != 0) {
        return Err(StateError::Conflict("MP state", "SMI"));
    }
    if has_impossible_shadow(state) {
        return Err(StateError::Conflict("single step", "interrupt shadow"));
    }
    // Both are the same register. KVM would use the one that is written last.
    if state.special.cr8 != u64::from(state.lapic.task_priority() >> 4) {
        return Err(StateError::Conflict("CR8", "LAPIC"));
    }
    // KVM would ignore the value.
    if state.tsc_deadline != 0 && !(lapic_is_enabled(state) && state.lapic.uses_tsc_deadline()) {
        return Err(StateError::Conflict("TSC deadline", "LAPIC"));
    }
    let timer = state.lapic.timer();
    if timer.remaining > timer.initial {
        return Err(StateError::Conflict("count of the timer", "initial count"));
    }
    Ok(())
}

/// Step 4 of S-L2. Without `writes_registers`, [`write_registers`] has to come later.
fn prepare(
    vcpu: Vcpu,
    mut state: VcpuState,
    writes_registers: bool,
) -> Result<PreparedVcpu, StateError> {
    if state.id != vcpu.id() {
        return Err(StateError::WrongVcpu {
            vcpu: vcpu.id(),
            state: state.id,
        });
    }
    check_items(&state)?;
    vcpu.msrs().check_efer(&state.special)?;
    let sorted = vcpu.msrs().sort(&state.msrs)?;
    state.msrs = sorted.msrs;
    vcpu.msrs().check_capabilities(&state.msrs)?;
    fit_xsave(&mut state.xsave, xsave_size(&vcpu)?)?;

    if writes_registers {
        write_registers(&vcpu, &state)?;
    }
    // All MSRs are written later. This finds out early whether the host has these (D-6). The feature
    // MSRs have to be written before the vCPU runs for the first time in any case, because KVM can
    // refuse another value of most of them after that. The same value can be written again.
    msrs::write(vcpu.fd(), &vcpu.msrs().uncertain(&state.msrs))?;
    Ok(PreparedVcpu {
        vcpu,
        state,
        missing_msrs: sorted.missing,
        msrs_left_out: sorted.left_out,
    })
}

/// Writes the part of the state that depends neither on the clocks nor on the LAPIC.
fn write_registers(vcpu: &Vcpu, state: &VcpuState) -> Result<(), StateError> {
    let fd = vcpu.fd();
    fd.set_regs(&state.general)
        .map_err(failed("write the general registers"))?;
    set_special_registers(fd, &state.special)?;
    // After the special registers, because writing them makes the first vCPU runnable if all
    // registers are as after a reset.
    fd.set_mp_state(kvm_mp_state {
        mp_state: state.mp_state,
    })
    .map_err(failed("write the MP state"))?;
    set_xsave(vcpu, &state.xsave)?;
    set_xcr0(fd, state.xcr0)?;
    fd.set_debug_regs(&state.debug)
        .map_err(failed("write the debug registers"))
}

/// Proof that the LAPIC of one vCPU is written.
struct LapicSet(());

/// Proof that the MSRs of one vCPU are written.
struct MsrsSet(());

/// Proof that the state of one vCPU is complete but for the TSC deadline, and compared.
struct Compared(());

/// Step 6 of S-L2.
fn set_lapic(vcpu: &Vcpu, state: &VcpuState, clocks: &ClocksSet) -> Result<LapicSet, StateError> {
    let mut lapic = state.lapic;
    let timer = lapic.timer();
    // The period has ended while the vCPU was stopped, and the interrupt is not in the LAPIC
    // yet. KVM would start a whole period. This way, the interrupt comes at once, and the
    // next period begins at the time of the save (S-T3).
    if timer.mode == Some(TimerMode::Periodic) && timer.remaining == 0 && timer.initial != 0 {
        lapic.set_timer_remaining(1);
    }
    // With many vCPUs, this comes much later than the clocks. However often the timer has ended,
    // the guest gets one interrupt.
    lapic.count(clocks.time_since_save(), lapic_is_enabled(state));
    let result = vcpu.fd().set_lapic(&lapic.to_kvm());
    result.map_err(failed("write the LAPIC"))?;
    Ok(LapicSet(()))
}

/// Step 7 of S-L2.
fn set_msrs(vcpu: &Vcpu, state: &VcpuState, _: LapicSet) -> Result<MsrsSet, StateError> {
    msrs::write(vcpu.fd(), &state.msrs)?;
    Ok(MsrsSet(()))
}

/// Step 8 of S-L2, and the comparison of everything until here.
fn finish(vcpu: &Vcpu, state: &VcpuState, _: MsrsSet) -> Result<Compared, StateError> {
    // After all registers, because writing them discards exceptions.
    let result = vcpu.fd().set_vcpu_events(&state.events);
    result.map_err(failed("write the events"))?;
    vcpu.state()?.check_kept(state)?;
    Ok(Compared(()))
}

/// Step 9 of S-L2. Returns whether the guest gets an interrupt that it may not expect.
fn set_timer(vcpu: &Vcpu, state: &VcpuState, _: Compared) -> Result<bool, StateError> {
    let timer = state.lapic.timer();
    let is_over = match timer.mode {
        // The deadline is 0 after the interrupt, and if the guest does not use the timer. It
        // was also seen when the interrupt had not arrived, and then the timer never works
        // again. An additional interrupt does no harm (TIME-07d).
        Some(TimerMode::TscDeadline) => {
            state.tsc_deadline == 0 && !state.lapic.is_in_service(timer.vector)
        }
        // The same is true for this count. KVM starts the timer, which ends at once. This is
        // also so while the guest handles the interrupt. The handler can have started the timer
        // again, and the state does not show whether it did.
        Some(TimerMode::OneShot) => timer.initial != 0 && timer.remaining == 0,
        // The interrupt was due.
        Some(TimerMode::Periodic) | None => false,
    };
    let add = is_over
        && lapic_is_enabled(state)
        && !timer.masked
        && !state.lapic.is_requested(timer.vector);
    let deadline = if add && state.lapic.uses_tsc_deadline() {
        // Always in the past.
        1
    } else {
        state.tsc_deadline
    };
    msrs::write_tsc_deadline(vcpu.fd(), deadline)?;
    Ok(add)
}

/// Whether the LAPIC exists for the guest, which can turn it off as a whole.
fn lapic_is_enabled(state: &VcpuState) -> bool {
    const ENABLE: u64 = 1 << 11;
    state.special.apic_base & ENABLE != 0
}

/// Whether the interrupt shadow has to be left out of the state.
///
/// With a single step (RFLAGS.TF), the shadow needs a debug exception that waits for its
/// end. KVM has no call to read or write it. Only if KVM itself has executed the instruction
/// that loads SS, the exception is in the events.
fn has_impossible_shadow(state: &VcpuState) -> bool {
    const TRAP_FLAG: u64 = 1 << 8;
    const DEBUG: u8 = 1;
    let exception = &state.events.exception;
    let shadow = u32::from(state.events.interrupt.shadow);
    let has_exception = exception.nr == DEBUG && (exception.pending | exception.injected) != 0;
    state.general.rflags & TRAP_FLAG != 0
        && shadow != 0
        && !(has_exception && shadow == KVM_X86_SHADOW_INT_MOV_SS)
}

/// Gives the data the size that KVM uses here. A host with more CPU features has more data,
/// which is 0 for the features that no guest has used (S-L2).
fn fit_xsave(data: &mut Vec<u8>, size: usize) -> Result<(), StateError> {
    let found = data.len();
    // KVM never returns less than this.
    if found < size_of::<kvm_xsave>() || data.iter().skip(size).any(|byte| *byte != 0) {
        return Err(StateError::XsaveSize {
            expected: size,
            found,
        });
    }
    data.resize(size, 0);
    Ok(())
}

// `_IOR(KVMIO, 0xcc, struct kvm_sregs2)`, `_IOW(KVMIO, 0xcd, struct kvm_sregs2)`,
// `_IOR(KVMIO, 0xcf, struct kvm_xsave)` and `_IOW(KVMIO, 0xa5, struct kvm_xsave)`.
// `VcpuFd` has no methods for the first two. Those for the others need a type of a crate
// that this one does not use.
const KVM_GET_SREGS2: libc::Ioctl = 0x8140_aecc_u32 as libc::Ioctl;
const KVM_SET_SREGS2: libc::Ioctl = 0x4140_aecd;
const KVM_GET_XSAVE2: libc::Ioctl = 0x9000_aecf_u32 as libc::Ioctl;
const KVM_SET_XSAVE: libc::Ioctl = 0x5000_aea5;
const _: () = assert!(size_of::<kvm_sregs2>() == 0x140);
const _: () = assert!(size_of::<kvm_xsave>() == 0x1000);

fn check(result: libc::c_int) -> Result<(), kvm_ioctls::Error> {
    if result < 0 {
        return Err(kvm_ioctls::Error::last());
    }
    Ok(())
}

fn special_registers(fd: &VcpuFd) -> Result<kvm_sregs2, StateError> {
    let mut registers = kvm_sregs2::default();
    // SAFETY: the kernel only writes to the argument, whose size is right.
    check(unsafe { libc::ioctl(fd.as_raw_fd(), KVM_GET_SREGS2, &mut registers) })
        .map_err(failed("read the special registers"))?;
    remove_unused_attributes(&mut registers);
    Ok(registers)
}

/// Segments without a descriptor have attributes that mean nothing, and KVM changes them.
/// In 64-bit mode, most segments are like this.
fn remove_unused_attributes(registers: &mut kvm_sregs2) {
    let kvm_sregs2 {
        cs,
        ds,
        es,
        fs,
        gs,
        ss,
        tr,
        ldt,
        ..
    } = registers;
    // Except this one, which is the privilege level of the CPU.
    let privilege = ss.dpl;
    for segment in [cs, ds, es, fs, gs, &mut *ss, tr, ldt] {
        if segment.unusable != 0 {
            *segment = kvm_segment {
                base: segment.base,
                limit: segment.limit,
                selector: segment.selector,
                unusable: 1,
                ..Default::default()
            };
        }
    }
    ss.dpl = privilege;
}

fn set_special_registers(fd: &VcpuFd, registers: &kvm_sregs2) -> Result<(), StateError> {
    // SAFETY: the kernel only reads the argument, whose size is right.
    check(unsafe { libc::ioctl(fd.as_raw_fd(), KVM_SET_SREGS2, registers) })
        .map_err(failed("write the special registers"))
}

/// Number of bytes that KVM reads and writes for the XSAVE area.
fn xsave_size(vcpu: &Vcpu) -> Result<usize, StateError> {
    match vcpu.vm().fd().check_extension_int(Cap::Xsave2) {
        size @ 0x1000.. => Ok(size as usize),
        _ => Err(failed("read the size of the XSAVE data")(
            kvm_ioctls::Error::new(libc::EINVAL),
        )),
    }
}

fn xsave(vcpu: &Vcpu) -> Result<Vec<u8>, StateError> {
    let mut data = vec![0u8; xsave_size(vcpu)?];
    // SAFETY: the kernel writes as many bytes as it reported, and `data` has that many. The
    // size grows only if the process asks for more CPU features, which it never does.
    check(unsafe { libc::ioctl(vcpu.fd().as_raw_fd(), KVM_GET_XSAVE2, data.as_mut_ptr()) })
        .map_err(failed("read the XSAVE data"))?;
    Ok(data)
}

fn set_xsave(vcpu: &Vcpu, data: &[u8]) -> Result<(), StateError> {
    // `fit_xsave` has made this true.
    assert!(data.len() >= xsave_size(vcpu)?);
    // SAFETY: the kernel only reads, and not more bytes than it reported.
    check(unsafe { libc::ioctl(vcpu.fd().as_raw_fd(), KVM_SET_XSAVE, data.as_ptr()) })
        .map_err(failed("write the XSAVE data"))
}

fn xcr0(fd: &VcpuFd) -> Result<u64, StateError> {
    let registers = fd.get_xcrs().map_err(failed("read XCR0"))?;
    // Another register would be lost.
    match (registers.nr_xcrs, registers.flags, registers.xcrs[0]) {
        (1, 0, kvm_xcr { xcr: 0, value, .. }) => Ok(value),
        _ => Err(StateError::Unknown("extended control registers")),
    }
}

fn set_xcr0(fd: &VcpuFd, value: u64) -> Result<(), StateError> {
    let mut registers = kvm_xcrs {
        nr_xcrs: 1,
        ..Default::default()
    };
    registers.xcrs[0].value = value;
    fd.set_xcrs(&registers).map_err(failed("write XCR0"))
}

fn debug_registers(fd: &VcpuFd) -> Result<kvm_debugregs, StateError> {
    let registers = fd
        .get_debug_regs()
        .map_err(failed("read the debug registers"))?;
    match registers.flags {
        0 => Ok(registers),
        _ => Err(StateError::Unknown("debug registers")),
    }
}

fn lapic(fd: &VcpuFd) -> Result<LapicState, StateError> {
    let state = fd.get_lapic().map_err(failed("read the LAPIC"))?;
    let mut state = LapicState::from_kvm(&state);
    state.limit_timer();
    Ok(state)
}

/// Reads the TSC deadline and the LAPIC. Also returns the times before and after the LAPIC was
/// read.
fn read_timer(fd: &VcpuFd) -> Result<(u64, LapicState, [Instant; 2]), StateError> {
    let deadline = msrs::read_tsc_deadline(fd)?;
    let before = Instant::now();
    let lapic = lapic(fd)?;
    let read = [before, Instant::now()];
    let deadline = lapic.open_deadline(deadline, msrs::read_tsc_deadline(fd)?);
    Ok((deadline, lapic, read))
}

fn events(fd: &VcpuFd) -> Result<kvm_vcpu_events, StateError> {
    let mut events = fd.get_vcpu_events().map_err(failed("read the events"))?;
    check_events(&events)?;
    // An INIT leaves the details of an exception that it has removed. KVM does not take
    // them back without the exception.
    if events.exception.pending == 0 {
        events.exception_has_payload = 0;
        events.exception_payload = 0;
    }
    Ok(events)
}

/// Accepts only what [`Vcpu::state`] can find. KVM turns the state after a SIPI into the
/// first one, and has others only for encrypted VMs.
fn check_mp_state(mp_state: u32) -> Result<(), StateError> {
    match mp_state {
        KVM_MP_STATE_RUNNABLE
        | KVM_MP_STATE_UNINITIALIZED
        | KVM_MP_STATE_INIT_RECEIVED
        | KVM_MP_STATE_HALTED => Ok(()),
        _ => Err(StateError::Unknown("MP state")),
    }
}

fn check_events(events: &kvm_vcpu_events) -> Result<(), StateError> {
    if events.flags == EVENTS {
        Ok(())
    } else {
        Err(StateError::Unknown("events"))
    }
}

/// Whether the guest does not use nested virtualization. This is always so if its CPUID
/// does not offer it.
fn nested_state_is_empty(vcpu: &Vcpu) -> Result<bool, StateError> {
    if !vcpu.vm().fd().check_extension(Cap::NestedState) {
        return Ok(true);
    }
    let mut state = KvmNestedStateBuffer::empty();
    vcpu.fd()
        .nested_state(&mut state)
        .map_err(failed("read the nested state"))?;
    Ok(is_empty(&state))
}

fn is_empty(state: &KvmNestedStateBuffer) -> bool {
    let only_header = state.size as usize == size_of::<kvm_nested_state>();
    let flags = u32::from(state.flags);
    only_header
        && match u32::from(state.format) {
            // After VMXON, only the header shows that the guest uses it.
            KVM_STATE_NESTED_FORMAT_VMX => {
                // SAFETY: the format tells which header KVM filled. Its fields are
                // integers, so any content is valid.
                let header = unsafe { state.hdr.vmx };
                flags == 0 && header.vmxon_pa == u64::MAX && header.smm.flags == 0
            }
            // The global interrupt flag is set unless the guest cleared it.
            KVM_STATE_NESTED_FORMAT_SVM => flags == KVM_STATE_NESTED_GIF_SET,
            _ => false,
        }
}

#[cfg(test)]
mod tests {
    use kvm_bindings::{KVM_MAX_CPUID_ENTRIES, Msrs, kvm_msr_entry, kvm_x86_mce};

    use super::*;
    use crate::address_map::AddressMap;
    use crate::bus::{Bus, ConfigChange, DeviceBus};
    use crate::clock::{read_clocks, read_clocks_of};
    use crate::control::Control;
    use crate::host::Host;
    use crate::saved::VcpuConfiguration;
    use crate::topology::Topology;
    use crate::vcpu::{ExitReason, Stop};
    use crate::vm::{Vm, VmBuilder};

    fn nested(format: u32, flags: u32) -> KvmNestedStateBuffer {
        let mut state = KvmNestedStateBuffer::empty();
        state.size = size_of::<kvm_nested_state>() as u32;
        state.format = format as u16;
        state.flags = flags as u16;
        if format == KVM_STATE_NESTED_FORMAT_VMX {
            state.hdr.vmx.vmxon_pa = u64::MAX;
        }
        state
    }

    #[test]
    fn any_use_of_nested_virtualization_is_found() {
        let vmx = |flags| nested(KVM_STATE_NESTED_FORMAT_VMX, flags);
        let svm = |flags| nested(KVM_STATE_NESTED_FORMAT_SVM, flags);
        assert!(is_empty(&vmx(0)));
        assert!(is_empty(&svm(KVM_STATE_NESTED_GIF_SET)));

        assert!(!is_empty(&vmx(1)));
        assert!(!is_empty(&svm(0)));
        assert!(!is_empty(&svm(KVM_STATE_NESTED_GIF_SET | 1)));
        assert!(!is_empty(&nested(2, 0)));
        let mut only_vmxon = vmx(0);
        only_vmxon.hdr.vmx.vmxon_pa = 0x1000;
        assert!(!is_empty(&only_vmxon));
        let mut with_data = vmx(0);
        with_data.size += 0x1000;
        assert!(!is_empty(&with_data));
    }

    pub(super) fn vm() -> Vm {
        let host = Host::open().unwrap();
        let map = AddressMap::direct_boot(2 << 20, host.guest_address_bits().unwrap()).unwrap();
        let vm = VmBuilder::new(&host, &map, Topology::one_package(1));
        vm.unwrap().build()
    }

    /// For tests in which the clocks do not matter.
    fn with_new_clocks(prepared: PreparedVcpus) -> TimedVcpus {
        let state = read_clocks_of(&prepared.vcpus[0].vcpu);
        prepared.set_clocks(&state, Duration::ZERO).unwrap()
    }

    #[test]
    fn a_vcpu_that_uses_nested_virtualization_has_no_state() {
        let vm = vm();
        if !vm.keep_alive().fd().check_extension(Cap::NestedState) {
            println!("skipped: nested virtualization is off on this host");
            return;
        }
        let vcpu = vm.create_vcpus().unwrap().remove(0);
        assert!(vcpu.state().is_ok());
        // The CPUID of the guest does not have to offer VMX or SVM, so that is changed here.
        let is_intel = std::arch::x86_64::__cpuid(0).ebx == u32::from_le_bytes(*b"Genu");
        let (function, bit) = if is_intel { (1, 5) } else { (0x8000_0001, 2) };
        let mut cpuid = vcpu.fd().get_cpuid2(KVM_MAX_CPUID_ENTRIES).unwrap();
        let mut leaves = cpuid.as_mut_slice().iter_mut();
        leaves.find(|l| l.function == function).unwrap().ecx |= 1 << bit;
        vcpu.fd().set_cpuid2(&cpuid).unwrap();
        let state = if is_intel {
            // As after VMXON.
            let mut state = nested(KVM_STATE_NESTED_FORMAT_VMX, 0);
            state.hdr.vmx.vmxon_pa = 0x1000;
            state.hdr.vmx.vmcs12_pa = u64::MAX;
            state
        } else {
            // The guest has cleared the global interrupt flag.
            nested(KVM_STATE_NESTED_FORMAT_SVM, 0)
        };
        vcpu.fd().set_nested_state(&state).unwrap();
        assert_eq!(vcpu.state(), Err(StateError::Nested));
    }

    /// Ends the run when the guest writes to a port.
    struct EndBus;

    impl Bus for EndBus {
        fn port_read(&self, _: u16, _: &mut [u8]) -> Option<ConfigChange> {
            None
        }
        fn port_write(&self, _: u16, _: &[u8]) -> Option<ConfigChange> {
            Some(ConfigChange::Reset)
        }
        fn mmio_read(&self, _: u64, _: &mut [u8]) -> Option<ConfigChange> {
            None
        }
        fn mmio_write(&self, _: u64, _: &[u8]) -> Option<ConfigChange> {
            None
        }
    }

    /// The first instruction has a shadow and a debug exception that KVM does not show.
    #[test]
    fn a_guest_that_executes_single_steps_continues_after_an_interrupt_shadow() {
        const COUNT: u64 = 0x2000;
        const TRAP_FLAG: u64 = 1 << 8;
        let load = |vm: &Vm| {
            vm.write_ram(0x1000, &[0x90, 0x90, 0xe6, 0xf4]).unwrap(); // nop; nop; out 0xf4, al
            vm.write_ram(0x3000, &[0xff, 0x06, 0x00, 0x20, 0xcf])
                .unwrap(); // inc word ptr [0x2000]; iret
            vm.write_ram(4, &0x3000u32.to_le_bytes()).unwrap();
        };
        // STI, MOV SS.
        for shadow in [2, KVM_X86_SHADOW_INT_MOV_SS as u8] {
            let old = vm();
            load(&old);
            let mut vcpu = old.create_vcpus().unwrap().remove(0);
            let mut registers = vcpu.registers().unwrap();
            registers.special.cs.selector = 0;
            registers.special.cs.base = 0;
            registers.general.rip = 0x1000;
            registers.general.rsp = 0x8000;
            registers.general.rflags = 2 | TRAP_FLAG;
            vcpu.set_registers(&registers).unwrap();
            let mut events = vcpu.fd().get_vcpu_events().unwrap();
            events.interrupt.shadow = shadow;
            vcpu.fd().set_vcpu_events(&events).unwrap();

            let state = vcpu.state().unwrap();
            assert!(state.discarded_shadow);
            assert_eq!(state.events.interrupt.shadow, 0);
            let mut with_shadow = state.clone();
            with_shadow.events.interrupt.shadow = shadow;
            let new = vm().create_vcpus_to_restore().unwrap();
            let error = new.prepare(vec![with_shadow]).unwrap_err();
            let RestoreError::Vcpu { error, .. } = error else {
                panic!("{error}");
            };
            let expected = StateError::Conflict("single step", "interrupt shadow");
            assert_eq!(error, expected);

            let new = vm();
            load(&new);
            let prepared = new.create_vcpus_to_restore().unwrap().prepare(vec![state]);
            let prepared = prepared.unwrap();
            let prepared = with_new_clocks(prepared);
            let mut vcpu = prepared.finish().unwrap().vcpus.remove(0);
            let control = Control::new(DeviceBus::new(AddressMap::new([]).unwrap()).1).0;
            let end = vcpu
                .run(&EndBus, &control)
                .unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(end, Stop::Terminated);
            let mut count = [0; 2];
            new.read_ram(COUNT, &mut count).unwrap();
            assert_eq!(count, [2, 0], "debug exceptions after the two instructions");
        }

        // Without single steps, it is kept.
        let vcpu = vm().create_vcpus().unwrap().remove(0);
        let mut events = vcpu.fd().get_vcpu_events().unwrap();
        events.interrupt.shadow = 2;
        vcpu.fd().set_vcpu_events(&events).unwrap();
        let state = vcpu.state().unwrap();
        assert_eq!(
            (state.events.interrupt.shadow, state.discarded_shadow),
            (2, false)
        );
    }

    struct NoBus;

    impl Bus for NoBus {
        fn port_read(&self, _: u16, _: &mut [u8]) -> Option<ConfigChange> {
            None
        }
        fn port_write(&self, _: u16, _: &[u8]) -> Option<ConfigChange> {
            None
        }
        fn mmio_read(&self, _: u64, _: &mut [u8]) -> Option<ConfigChange> {
            None
        }
        fn mmio_write(&self, _: u64, _: &[u8]) -> Option<ConfigChange> {
            None
        }
    }

    #[test]
    fn a_triple_fault_that_kvm_has_not_reported_is_saved() {
        const MSR_IA32_MC0_CTL: u32 = 0x400;
        // `_IOW(KVMIO, 0x9e, struct kvm_x86_mce)`.
        const KVM_X86_SET_MCE: libc::Ioctl = 0x4040_ae9e;
        const { assert!(size_of::<kvm_x86_mce>() == 0x40) };
        let vcpu = vm().create_vcpus().unwrap().remove(0);
        // A CPU that gets a machine check while CR4.MCE is 0 shuts down.
        let error = kvm_x86_mce {
            status: 1 << 63 | 1 << 61, // valid, uncorrected
            mcg_status: 1 << 2,        // a machine check, not only a report
            ..Default::default()
        };
        // KVM ignores the error if the guest has not enabled the bank.
        let bank = kvm_msr_entry {
            index: MSR_IA32_MC0_CTL,
            data: u64::MAX,
            ..Default::default()
        };
        let banks = Msrs::from_entries(&[bank]).unwrap();
        assert_eq!(vcpu.fd().set_msrs(&banks).unwrap(), 1);
        // SAFETY: the kernel only reads the argument, whose size is right.
        check(unsafe { libc::ioctl(vcpu.fd().as_raw_fd(), KVM_X86_SET_MCE, &error) }).unwrap();
        let state = vcpu.state().unwrap();
        assert_eq!(state.events.triple_fault.pending, 1);

        let prepared = vm().create_vcpus_to_restore().unwrap().prepare(vec![state]);
        let prepared = prepared.unwrap();
        let prepared = with_new_clocks(prepared);
        let mut vcpu = prepared.finish().unwrap().vcpus.remove(0);
        let control = Control::new(DeviceBus::new(AddressMap::new([]).unwrap()).1).0;
        let end = vcpu.run(&NoBus, &control).unwrap_err();
        assert_eq!(end.reason, ExitReason::TripleFault);
    }

    /// Only the register that turns the LAPIC on tells whether its timer can request an interrupt.
    #[test]
    fn a_new_request_is_a_mistake_if_the_lapic_is_off() {
        const ENABLED: u64 = 1 << 11;
        let vm = vm();
        let mut given = vm.create_vcpus().unwrap()[0].state().unwrap();
        let with = |registers: &[(usize, u32)]| {
            let mut bytes = *given.lapic.as_bytes();
            for (register, value) in registers {
                bytes[*register..register + 4].copy_from_slice(&value.to_le_bytes());
            }
            LapicState::from_bytes(bytes)
        };
        // One shot, with the vector 0x40, and the request for that.
        let timer = [(0x320, 0x40), (0x380, 1000)];
        let requested = with(&[timer[0], timer[1], (0x220, 1)]);
        given.lapic = with(&timer);
        let mut now = given.clone();
        now.lapic = requested;
        assert!(given.special.apic_base & ENABLED != 0);
        assert_eq!(now.check_kept(&given), Ok(()));
        for state in [&mut given, &mut now] {
            state.special.apic_base &= !ENABLED;
        }
        assert_eq!(now.check_kept(&given), Err(StateError::Changed("LAPIC")));
    }

    #[test]
    fn a_state_that_cannot_be_restored_is_an_error_of_the_save() {
        let vm = vm();
        let vcpu = vm.create_vcpus().unwrap().remove(0);
        let mut bytes = *vcpu.state().unwrap().lapic.as_bytes();
        // One shot, with steps of 128 ns.
        for (register, value) in [(0x3e0, 0b1010), (0x380, 1000u32), (0x390, 1000)] {
            bytes[register..register + 4].copy_from_slice(&value.to_le_bytes());
        }
        let lapic = LapicState::from_bytes(bytes).to_kvm();
        vcpu.fd().set_lapic(&lapic).unwrap();
        let clock = vcpu.clock().unwrap();
        let moment = read_clocks(&vm, std::slice::from_ref(&clock)).1;
        assert!(vcpu.state_since(&moment).is_ok());
        // Stands for a mistake in the calculation. This is much longer than the test.
        let mut wrong = clock;
        wrong.lapic.set_timer_remaining(u32::MAX);
        let moment = read_clocks(&vm, &[wrong]).1;
        let conflict = StateError::Conflict("count of the timer", "initial count");
        assert_eq!(vcpu.state_since(&moment).err(), Some(conflict));
    }

    /// The save has the same check as the restore, while the VM still exists.
    #[test]
    fn a_bit_of_efer_that_the_guest_cannot_have_is_an_error_of_the_save() {
        const NXE: u64 = 1 << 11;
        const NX: u32 = 1 << 20;
        let cpuid = {
            let vcpu = vm().create_vcpus().unwrap().remove(0);
            vcpu.fd().get_cpuid2(KVM_MAX_CPUID_ENTRIES).unwrap()
        };
        let mut without_nx = cpuid.clone();
        let mut leaves = without_nx.as_mut_slice().iter_mut();
        leaves.find(|l| l.function == 0x8000_0001).unwrap().edx &= !NX;
        for (shown, expected) in [
            (&cpuid, None),
            (&without_nx, Some(StateError::UnusableEfer(NXE))),
        ] {
            let vm = vm();
            let shown = VcpuConfiguration::new(shown);
            let NewVcpus(vcpus) = vm.create_saved_vcpus(&[shown]).unwrap();
            let vcpu = &vcpus[0];
            // Stands for a KVM that lets the guest set too much.
            vcpu.fd().set_cpuid2(&cpuid).unwrap();
            let mut special = special_registers(vcpu.fd()).unwrap();
            special.efer |= NXE;
            set_special_registers(vcpu.fd(), &special).unwrap();
            let clocks = read_clocks(&vm, &[vcpu.clock().unwrap()]).1;
            assert_eq!(vcpu.state_since(&clocks).err(), expected);
        }
    }

    /// The timer can have ended at any time since the LAPIC was read for the first time, or
    /// shortly before.
    #[test]
    fn a_request_of_the_timer_is_taken_back_if_it_may_have_ended() {
        const VECTOR: u8 = 0x40;
        let vm = vm();
        let vcpu = vm.create_vcpus().unwrap().remove(0);
        let write = |requested: bool| {
            let mut bytes = *vcpu.state().unwrap().lapic.as_bytes();
            // One shot, with steps of 1 ns, that ends after about 1 s.
            for (register, value) in [
                (0xf0, 0x1ff),
                (0x320, u32::from(VECTOR)),
                (0x3e0, 0b1011),
                (0x380, 1 << 30),
                (0x390, 1 << 30),
                (0x220, u32::from(requested)),
            ] {
                bytes[register..register + 4].copy_from_slice(&value.to_le_bytes());
            }
            let lapic = LapicState::from_bytes(bytes).to_kvm();
            vcpu.fd().set_lapic(&lapic).unwrap();
        };
        // How long before the end of the reading it began, and whether the timer may have ended.
        for (age, ended) in [(0, false), (3600, true)] {
            write(false);
            let start = Instant::now();
            let mut clock = vcpu.clock().unwrap();
            assert!(!clock.lapic.is_requested(VECTOR));
            clock.read[0] -= Duration::from_secs(age);
            let moment = read_clocks(&vm, &[clock]).1;
            write(true);
            let state = vcpu.state_since(&moment).unwrap();
            if !ended && start.elapsed() > Duration::from_secs(1) {
                println!("skipped: the host was too busy");
                continue;
            }
            assert_eq!(state.lapic.is_requested(VECTOR), !ended, "{age}");
        }
    }

    #[test]
    fn only_segments_without_a_descriptor_lose_their_attributes() {
        let segment = |unusable| kvm_segment {
            base: 1 << 40,
            limit: 0xffff,
            selector: 3,
            type_: 3,
            present: 1 - unusable,
            dpl: 3,
            db: 1,
            s: 1,
            g: 1,
            unusable,
            ..Default::default()
        };
        let without = |dpl| kvm_segment {
            base: 1 << 40,
            limit: 0xffff,
            selector: 3,
            dpl,
            unusable: 1,
            ..Default::default()
        };
        let mut registers = kvm_sregs2 {
            cs: segment(0),
            ds: segment(1),
            ss: segment(1),
            ..Default::default()
        };
        remove_unused_attributes(&mut registers);
        assert_eq!(registers.cs, segment(0));
        assert_eq!(registers.ds, without(0));
        assert_eq!(registers.ss, without(3));
    }

    #[test]
    fn xsave_data_of_other_hosts_fits_if_nothing_is_lost() {
        const SIZE: usize = 4096;
        let data = |len| {
            let mut data = vec![0; len];
            data[SIZE - 1] = 1;
            data
        };
        for (found, size) in [(SIZE, SIZE), (SIZE, 3 * SIZE), (3 * SIZE, SIZE)] {
            let mut fitted = data(found);
            fit_xsave(&mut fitted, size).unwrap();
            assert_eq!(fitted, data(size));
        }
        for (mut lost, size) in [
            (vec![0; SIZE - 1], SIZE),
            (data(2 * SIZE + 1), SIZE),
            (data(2 * SIZE), 2 * SIZE - 1),
        ] {
            let found = lost.len();
            // The last byte.
            if found > SIZE {
                lost[found - 1] = 1;
            }
            let error = StateError::XsaveSize {
                expected: size,
                found,
            };
            assert_eq!(fit_xsave(&mut lost, size), Err(error));
        }
    }

    #[test]
    fn errors_name_the_item() {
        let error = failed("read the events")(kvm_ioctls::Error::new(libc::EIO));
        assert!(error.to_string().starts_with("cannot read the events: "));
        let size = StateError::XsaveSize {
            expected: 4096,
            found: 7,
        };
        assert!(size.to_string().contains("7 bytes"));
    }
}
