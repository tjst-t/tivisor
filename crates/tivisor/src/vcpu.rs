//! The vCPU run loop (S-V3, S-V5).

use std::fmt;
use std::os::fd::AsRawFd;
use std::sync::Arc;

use kvm_bindings::{
    KVM_INTERNAL_ERROR_EMULATION, KVM_MAX_CPUID_ENTRIES, KVM_MP_STATE_RUNNABLE, KVM_RUN_X86_SMM,
    KVM_VCPU_TSC_CTRL, KVM_VCPU_TSC_OFFSET, Msrs, kvm_device_attr, kvm_fpu, kvm_mp_state,
    kvm_msr_entry, kvm_regs, kvm_segment, kvm_sregs,
};
use kvm_ioctls::{VcpuExit, VcpuFd};

use crate::bus::{Bus, ConfigChange};
use crate::control::{ControlHandle, Outcome};
use crate::interrupts::Interrupts;
use crate::stop::{Running, StopHandle};
use crate::stop_time::Outside;
use crate::vcpu_state::{LapicState, MsrList};
use crate::vm::{VmError, VmKeepAlive, kvm_error};

// `_IOW(KVMIO, 0xe1, struct kvm_device_attr)` and `_IOW(KVMIO, 0xe2, struct
// kvm_device_attr)`. `VcpuFd` has methods for these only on other architectures.
const KVM_SET_DEVICE_ATTR: libc::Ioctl = 0x4018_aee1;
const KVM_GET_DEVICE_ATTR: libc::Ioctl = 0x4018_aee2;
const _: () = assert!(size_of::<kvm_device_attr>() == 0x18);

const MSR_IA32_TSC: u32 = 0x10;
const MSR_IA32_TSC_DEADLINE: u32 = 0x6e0;
const MSR_IA32_MISC_ENABLE: u32 = 0x1a0;
const FAST_STRINGS: u64 = 1 << 0;
const MSR_MTRR_DEF_TYPE: u32 = 0x2ff;
const MTRR_ENABLE: u64 = 1 << 11;
const MTRR_WRITE_BACK: u64 = 6;

const LAPIC_SPURIOUS: usize = 0xf0;
const LAPIC_TIMER: usize = 0x320;
const LAPIC_LINT0: usize = 0x350;
const LAPIC_LINT1: usize = 0x360;
const LVT_NMI: u32 = 0b100 << 8;
const LVT_EXTINT: u32 = 0b111 << 8;

/// Why [`Vcpu::run`] returned without an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// The caller asked to stop. No PIO, MMIO or MSR access is pending, and every
    /// change that this vCPU requested is done.
    Requested,
    /// The VM is ending, for example because of a reset. The vCPU must not run again.
    Terminated,
}

/// Why `Vcpu::run_nowhere` has failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirstRunError {
    /// The vCPU could not be prepared for it.
    Prepare(String),
    /// `KVM_RUN` has ended in another way than expected.
    Unexpected(String),
    /// The vCPU could not be as before again.
    Restore(String),
    /// It took too long.
    Stopped,
}

impl fmt::Display for FirstRunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Prepare(e) | Self::Restore(e) => e.fmt(f),
            Self::Unexpected(end) => {
                write!(
                    f,
                    "its first run without the guest ended in an unexpected way: {end}"
                )
            }
            Self::Stopped => write!(f, "its first run without the guest did not end"),
        }
    }
}

impl std::error::Error for FirstRunError {}

/// An exit after which the vCPU cannot continue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExitReason {
    /// The guest caused a triple fault. S-V5 treats this as a guest reset, so it
    /// is separate from the other reasons.
    TripleFault,
    /// KVM could not continue, for example because it cannot emulate an instruction.
    InternalError {
        /// `KVM_INTERNAL_ERROR_*`.
        suberror: u32,
        /// Additional data, whose meaning depends on `suberror`.
        data: Vec<u64>,
    },
    /// The CPU refused to enter the guest.
    EntryFailure {
        /// Reason reported by the hardware.
        hardware_reason: u64,
        /// Host CPU on which it happened.
        cpu: u32,
    },
    /// An exit that is not handled.
    Unexpected {
        /// `KVM_EXIT_*`.
        number: u32,
        /// The decoded exit.
        detail: String,
    },
    /// The guest caused an SMI. TiVisor does not offer SMM, so it ends the VM.
    SmiWithoutSmm,
    /// `KVM_RUN` itself failed.
    RunFailed(kvm_ioctls::Error),
}

/// Keeps only the failures that tell why the VM ended, if there are any.
pub(crate) fn keep_causes<T>(failures: &mut Vec<T>, reason: impl Fn(&T) -> Option<&ExitReason>) {
    let is_cause = |f: &T| reason(f) == Some(&ExitReason::SmiWithoutSmm);
    let follows =
        |f: &T| matches!(reason(f), Some(ExitReason::RunFailed(e)) if e.errno() == libc::EIO);
    if failures.iter().any(is_cause) {
        failures.retain(|f| !follows(f));
    }
}

impl ExitReason {
    /// Whether KVM could not execute anything, as at an address without memory. KVM has this error for
    /// every instruction that it cannot emulate.
    fn found_no_instruction(&self) -> bool {
        matches!(self, Self::InternalError { suberror, .. } if *suberror == KVM_INTERNAL_ERROR_EMULATION)
    }
}

impl fmt::Display for ExitReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TripleFault => write!(f, "triple fault"),
            Self::InternalError { suberror, data } => {
                write!(f, "KVM internal error {suberror}, data {data:#x?}")
            }
            Self::EntryFailure {
                hardware_reason,
                cpu,
            } => write!(
                f,
                "guest entry failed with hardware reason {hardware_reason:#x} on host CPU {cpu}"
            ),
            Self::Unexpected { number, detail } => {
                write!(f, "unexpected KVM exit {number} ({detail})")
            }
            Self::SmiWithoutSmm => {
                write!(f, "the guest caused an SMI, but TiVisor does not offer SMM")
            }
            Self::RunFailed(e) => write!(f, "KVM_RUN failed: {e}"),
        }
    }
}

/// General and special registers of a vCPU.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Registers {
    /// General registers, RIP and RFLAGS.
    pub general: kvm_regs,
    /// Segments, control registers and descriptor tables.
    pub special: kvm_sregs,
}

impl fmt::Display for Registers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (r, s) = (&self.general, &self.special);
        let rows: [[(&str, u64); 4]; 6] = [
            [
                ("rip", r.rip),
                ("rfl", r.rflags),
                ("rsp", r.rsp),
                ("rbp", r.rbp),
            ],
            [
                ("rax", r.rax),
                ("rbx", r.rbx),
                ("rcx", r.rcx),
                ("rdx", r.rdx),
            ],
            [("rsi", r.rsi), ("rdi", r.rdi), ("r8", r.r8), ("r9", r.r9)],
            [
                ("r10", r.r10),
                ("r11", r.r11),
                ("r12", r.r12),
                ("r13", r.r13),
            ],
            [
                ("r14", r.r14),
                ("r15", r.r15),
                ("cr0", s.cr0),
                ("cr2", s.cr2),
            ],
            [
                ("cr3", s.cr3),
                ("cr4", s.cr4),
                ("cr8", s.cr8),
                ("efer", s.efer),
            ],
        ];
        for row in rows {
            for (name, value) in row {
                write!(f, "  {name:<4} {value:016x}")?;
            }
            writeln!(f)?;
        }
        let segments: [(&str, &kvm_segment); 8] = [
            ("cs", &s.cs),
            ("ds", &s.ds),
            ("es", &s.es),
            ("fs", &s.fs),
            ("gs", &s.gs),
            ("ss", &s.ss),
            ("tr", &s.tr),
            ("ldt", &s.ldt),
        ];
        for (name, seg) in segments {
            writeln!(
                f,
                "  {name:<4} selector {:04x} base {:016x} limit {:08x} type {:x} dpl {} present {} \
                 db {} l {}",
                seg.selector, seg.base, seg.limit, seg.type_, seg.dpl, seg.present, seg.db, seg.l
            )?;
        }
        write!(
            f,
            "  gdt  base {:016x} limit {:04x}\n  idt  base {:016x} limit {:04x}",
            s.gdt.base, s.gdt.limit, s.idt.base, s.idt.limit
        )
    }
}

/// Shows which interrupts a vCPU waits for, for messages about a guest that stands still. A
/// saved vCPU needs [`VcpuState`](crate::vcpu_state::VcpuState), which has all of the LAPIC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterruptReport {
    lapic: LapicState,
    tsc_deadline: u64,
    tsc: u64,
}

impl fmt::Display for InterruptReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let list = |is_set: fn(&LapicState, u8) -> bool| -> Vec<String> {
            let set = (0..=255).filter(|v| is_set(&self.lapic, *v));
            set.map(|v| format!("{v:02x}")).collect()
        };
        write!(
            f,
            "irr [{}] isr [{}] svr {:x} tpr {:x} timer {:x} deadline ",
            list(LapicState::is_requested).join(" "),
            list(LapicState::is_in_service).join(" "),
            self.lapic.register(LAPIC_SPURIOUS),
            self.lapic.task_priority(),
            self.lapic.register(LAPIC_TIMER),
        )?;
        match self.tsc_deadline {
            0 => write!(f, "none"),
            deadline => write!(f, "{:+}", deadline.wrapping_sub(self.tsc).cast_signed()),
        }
    }
}

/// Record of a vCPU that stopped because of an error (D-9).
#[derive(Debug)]
pub struct AbnormalExit {
    /// ID of the vCPU.
    pub vcpu: u32,
    /// Why it stopped.
    pub reason: ExitReason,
    /// Registers when it stopped, or why they could not be read.
    pub registers: Result<Registers, VmError>,
}

impl fmt::Display for AbnormalExit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "vCPU {} stopped: {}", self.vcpu, self.reason)?;
        match &self.registers {
            Ok(registers) => write!(f, "{registers}"),
            Err(e) => write!(f, "  registers are unavailable: {e}"),
        }
    }
}

impl std::error::Error for AbnormalExit {}

fn one_msr(index: u32, data: u64) -> Result<Msrs, VmError> {
    Msrs::from_entries(&[kvm_msr_entry {
        index,
        data,
        ..Default::default()
    }])
    .map_err(|_| kvm_ioctls::Error::new(libc::E2BIG))
    .map_err(kvm_error("list an MSR"))
}

/// KVM reports a refused MSR only through the number of MSRs that it handled.
fn only_msr_done(count: Result<usize, kvm_ioctls::Error>) -> Result<(), kvm_ioctls::Error> {
    match count? {
        1 => Ok(()),
        _ => Err(kvm_ioctls::Error::new(libc::EINVAL)),
    }
}

/// Result of one `KVM_RUN`.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    /// Go on with the next `KVM_RUN`.
    Continue,
    /// `KVM_RUN` returned `EINTR`. Pending accesses were completed before that.
    Interrupted,
    Terminated,
    Abnormal(ExitReason),
}

impl Step {
    fn from_error(error: kvm_ioctls::Error) -> Self {
        match error.errno() {
            libc::EINTR => Self::Interrupted,
            // Returned when an AP that waits for INIT/SIPI wakes up.
            libc::EAGAIN => Self::Continue,
            _ => Self::Abnormal(ExitReason::RunFailed(error)),
        }
    }
}

/// One virtual CPU.
#[derive(Debug)]
pub struct Vcpu {
    id: u32,
    // Dropped before `vm`, so guest RAM outlives the vCPU.
    fd: VcpuFd,
    vm: VmKeepAlive,
    interrupts: Interrupts,
    msrs: MsrList,
    stop: StopHandle,
    outside: Arc<Outside>,
    /// No access is pending. False during and after a run that a stop request did not end.
    complete: bool,
    /// How often [`Self::run`] was called. What was read before a run is out of date after it.
    runs: u64,
    /// Why the guest was not told about the last pause. The next run reports it.
    pause_error: Option<kvm_ioctls::Error>,
}

impl Vcpu {
    pub(crate) fn new(
        id: u32,
        fd: VcpuFd,
        vm: VmKeepAlive,
        interrupts: Interrupts,
        msrs: MsrList,
    ) -> Result<Self, VmError> {
        let stop = StopHandle::new(fd.as_raw_fd(), vm.clone()).map_err(VmError::MapVcpu)?;
        Ok(Self {
            id,
            fd,
            vm,
            interrupts,
            msrs,
            stop,
            outside: Arc::default(),
            complete: true,
            runs: 0,
            pause_error: None,
        })
    }

    /// Lets other threads stop this vCPU.
    pub fn stop_handle(&self) -> StopHandle {
        self.stop.clone()
    }

    /// Tells other threads when this vCPU is not in `KVM_RUN`.
    pub(crate) fn outside(&self) -> Arc<Outside> {
        Arc::clone(&self.outside)
    }

    /// The ID, which is also the APIC ID.
    pub fn id(&self) -> u32 {
        self.id
    }

    pub(crate) fn fd(&self) -> &VcpuFd {
        &self.fd
    }

    pub(crate) fn vm(&self) -> &VmKeepAlive {
        &self.vm
    }

    /// EAX and EDX of the CPUID leaf 1: the model, and features that do not depend on the vCPU.
    /// Both are 0 if there is no such leaf.
    pub(crate) fn processor_signature(&self) -> Result<[u32; 2], VmError> {
        let cpuid = self.fd.get_cpuid2(KVM_MAX_CPUID_ENTRIES);
        let cpuid = cpuid.map_err(kvm_error("read the CPUID"))?;
        let leaf = cpuid.as_slice().iter().find(|entry| entry.function == 1);
        Ok(leaf.map_or([0; 2], |leaf| [leaf.eax, leaf.edx]))
    }

    /// The MSRs that belong to its state.
    pub(crate) fn msrs(&self) -> &MsrList {
        &self.msrs
    }

    /// Whether no access is pending (S-V3).
    ///
    /// KVM can still hold an EOI that it has not reported to the IOAPIC. The next run
    /// reports it, but the saved state does not contain it (S-L1).
    pub(crate) fn is_complete(&self) -> bool {
        self.complete
    }

    /// Changes with each run.
    pub(crate) fn runs(&self) -> u64 {
        self.runs
    }

    /// Reads the registers.
    pub fn registers(&self) -> Result<Registers, VmError> {
        Ok(Registers {
            general: self
                .fd
                .get_regs()
                .map_err(kvm_error("read the general registers"))?,
            special: self
                .fd
                .get_sregs()
                .map_err(kvm_error("read the special registers"))?,
        })
    }

    /// Tells which interrupts the vCPU waits for, to find out why a guest stands still.
    pub fn interrupt_report(&self) -> Result<InterruptReport, VmError> {
        let state = self.fd.get_lapic();
        let state = state.map_err(kvm_error("read the LAPIC state"))?;
        // Before the TSC, so that a deadline that has passed is not overlooked.
        let tsc_deadline = self.msr(MSR_IA32_TSC_DEADLINE)?;
        Ok(InterruptReport {
            lapic: LapicState::from_kvm(&state),
            tsc_deadline,
            tsc: self.tsc()?,
        })
    }

    /// Writes the registers.
    pub fn set_registers(&mut self, registers: &Registers) -> Result<(), VmError> {
        self.fd
            .set_sregs(&registers.special)
            .map_err(kvm_error("write the special registers"))?;
        self.fd
            .set_regs(&registers.general)
            .map_err(kvm_error("write the general registers"))
    }

    fn msr(&self, index: u32) -> Result<u64, VmError> {
        let mut msrs = one_msr(index, 0)?;
        let count = self.fd.get_msrs(&mut msrs);
        only_msr_done(count).map_err(kvm_error("read an MSR"))?;
        Ok(msrs.as_slice()[0].data)
    }

    fn set_msr(&self, index: u32, data: u64) -> Result<(), VmError> {
        let count = self.fd.set_msrs(&one_msr(index, data)?);
        only_msr_done(count).map_err(kvm_error("write an MSR"))
    }

    /// The difference between the TSC of the guest and that of the host, which is scaled
    /// first if the guest has another frequency. It wraps around.
    pub(crate) fn tsc_offset(&self) -> Result<u64, VmError> {
        let mut offset = 0;
        self.tsc_offset_call(KVM_GET_DEVICE_ATTR, &mut offset)
            .map_err(kvm_error("read a TSC offset"))?;
        Ok(offset)
    }

    /// The TSC that the guest would read now.
    pub(crate) fn tsc(&self) -> Result<u64, VmError> {
        self.msr(MSR_IA32_TSC)
    }

    pub(crate) fn set_tsc_offset(&self, mut offset: u64) -> Result<(), VmError> {
        self.tsc_offset_call(KVM_SET_DEVICE_ATTR, &mut offset)
            .map_err(kvm_error("write a TSC offset"))
    }

    fn tsc_offset_call(
        &self,
        call: libc::Ioctl,
        offset: &mut u64,
    ) -> Result<(), kvm_ioctls::Error> {
        let attribute = kvm_device_attr {
            flags: 0,
            group: KVM_VCPU_TSC_CTRL,
            attr: KVM_VCPU_TSC_OFFSET.into(),
            addr: &raw mut *offset as u64,
        };
        // SAFETY: KVM reads the attribute, whose size is right, and reads or writes the 8
        // bytes of `offset`.
        match unsafe { libc::ioctl(self.fd.as_raw_fd(), call, &attribute) } {
            0 => Ok(()),
            _ => Err(kvm_ioctls::Error::last()),
        }
    }

    /// Makes the settings that firmware would make, for guests without it (S-V2).
    pub(crate) fn set_firmware_defaults(&mut self) -> Result<(), VmError> {
        self.fd
            .set_fpu(&kvm_fpu {
                fcw: 0x37f,
                mxcsr: 0x1f80,
                ..Default::default()
            })
            .map_err(kvm_error("write the FPU state"))?;

        self.enable_fast_strings()?;
        self.set_msr(MSR_MTRR_DEF_TYPE, MTRR_ENABLE | MTRR_WRITE_BACK)?;

        let mut lapic = self
            .fd
            .get_lapic()
            .map_err(kvm_error("read the LAPIC state"))?;
        for (register, value) in [(LAPIC_LINT0, LVT_EXTINT), (LAPIC_LINT1, LVT_NMI)] {
            for (to, from) in lapic.regs[register..].iter_mut().zip(value.to_le_bytes()) {
                *to = from as _;
            }
        }
        self.fd
            .set_lapic(&lapic)
            .map_err(kvm_error("write the LAPIC state"))
    }

    /// Lets the string instructions be fast, as they are on a real CPU after a reset. KVM turns that
    /// off for a new vCPU. Firmware does not change it, and Linux then does not use them.
    pub(crate) fn enable_fast_strings(&self) -> Result<(), VmError> {
        let misc = self.msr(MSR_IA32_MISC_ENABLE)?;
        self.set_msr(MSR_IA32_MISC_ENABLE, misc | FAST_STRINGS)
    }

    /// Tells the guest that it was paused, so that Linux does not report a stuck CPU
    /// (S-T4).
    ///
    /// The guest can run in any case. If this fails, [`Self::run`] lets the control thread
    /// report it, before the guest runs. Whoever calls this calls that next, so the report is not
    /// late. It can be lost if the VM ends or resets at that moment, and then it does not matter.
    pub(crate) fn announce_pause(&mut self) {
        let result = self.fd.kvmclock_ctrl();
        // Without an error if the guest does not use the clock of KVM, because then nothing is
        // needed.
        self.pause_error = result.err().filter(|e| e.errno() != libc::EINVAL);
    }

    /// Lets a new vCPU enter KVM without executing anything, which `address` must make impossible: there
    /// is nothing at this guest physical address below 4 GiB. The registers must still be as after a
    /// reset, because others could lead to the memory of the guest. This changes some of them and the MP
    /// state, so they have to be written later.
    ///
    /// Returns what else has happened as an error. No device gets an access. A signal does not matter,
    /// but a [`StopHandle`] ends this.
    pub(crate) fn run_nowhere(&mut self, address: u64) -> Result<(), FirstRunError> {
        let prepared = self.prepare_run_nowhere(address);
        prepared.map_err(|e| FirstRunError::Prepare(e.to_string()))?;
        let stop = self.stop_handle();
        let running = stop.enter();
        while !running.stop_requested() {
            // Not in `outside`, because this is not the guest.
            let other = match self.fd.run() {
                Ok(VcpuExit::InternalError) => match self.internal_error() {
                    end if end.found_no_instruction() => return Ok(()),
                    other => other.to_string(),
                },
                Ok(other) => format!("{other:?}"),
                Err(e) if e.errno() == libc::EINTR => continue,
                Err(e) => e.to_string(),
            };
            return Err(FirstRunError::Unexpected(other));
        }
        Err(FirstRunError::Stopped)
    }

    fn prepare_run_nowhere(&mut self, address: u64) -> Result<(), VmError> {
        // In real mode, as after a reset, but with the segment there. Nothing can interrupt the vCPU,
        // because its LAPIC and its flags are as after a reset too.
        let mut registers = self.registers()?;
        registers.special.cs.base = address;
        registers.general.rip = 0;
        self.set_registers(&registers)?;
        // Otherwise, all but the first vCPU would wait for an INIT.
        let runnable = kvm_mp_state {
            mp_state: KVM_MP_STATE_RUNNABLE,
        };
        self.fd
            .set_mp_state(runnable)
            .map_err(kvm_error("write the MP state"))
    }

    /// Runs the guest until a stop is requested, the VM ends, or an error occurs.
    ///
    /// A guest that executes HLT, or that waits for INIT and SIPI, waits inside
    /// `KVM_RUN`. A [`StopHandle`] ends the run in any case. Signals do not.
    ///
    /// Changes that devices ask for are sent to `control`. The guest continues when
    /// they are done (D-5). That can take long if it asks for many of them, and a stop
    /// request does not make it shorter. [`VcpuThreads`](crate::vcpu_threads::VcpuThreads)
    /// takes care of that.
    pub fn run(
        &mut self,
        bus: &dyn Bus,
        control: &ControlHandle,
    ) -> Result<Stop, Box<AbnormalExit>> {
        if let Some(error) = self.pause_error.take() {
            control.report_pause_error(&error);
        }
        self.complete = false;
        self.runs += 1;
        let result = self.run_until_stop(bus, control);
        self.complete = matches!(result, Ok(Stop::Requested));
        result
    }

    fn run_until_stop(
        &mut self,
        bus: &dyn Bus,
        control: &ControlHandle,
    ) -> Result<Stop, Box<AbnormalExit>> {
        let stop = self.stop_handle();
        let running = stop.enter();
        loop {
            if running.stop_requested() {
                return self.complete_pending_access(bus, control, &running);
            }
            match self.step(bus, control) {
                Step::Continue | Step::Interrupted => {}
                Step::Terminated => return Ok(Stop::Terminated),
                Step::Abnormal(reason) => return Err(self.abnormal_exit(reason)),
            }
        }
    }

    /// Completes a pending PIO, MMIO or MSR access without running more guest code.
    ///
    /// KVM finishes such an access only in the next `KVM_RUN`, and one instruction
    /// can need several of them, so repeat until `EINTR` (S-V3).
    fn complete_pending_access(
        &mut self,
        bus: &dyn Bus,
        control: &ControlHandle,
        running: &Running,
    ) -> Result<Stop, Box<AbnormalExit>> {
        loop {
            running.exit_immediately();
            match self.step(bus, control) {
                Step::Continue => {}
                Step::Interrupted => return Ok(Stop::Requested),
                Step::Terminated => return Ok(Stop::Terminated),
                Step::Abnormal(reason) => return Err(self.abnormal_exit(reason)),
            }
        }
    }

    /// Calls `KVM_RUN` once and handles the exit.
    fn step(&mut self, bus: &dyn Bus, control: &ControlHandle) -> Step {
        // Makes the change that a device returned, and tells whether the VM is ending.
        let ends = |change: Option<ConfigChange>| {
            change.is_some_and(|c| control.request(c) == Outcome::Terminated)
        };
        self.outside.enter_guest();
        let result = self.fd.run();
        self.outside.leave_guest();
        let exit = match result {
            Ok(exit) => exit,
            Err(e) => {
                if e.errno() == libc::EIO && self.is_in_smm() {
                    return Step::Abnormal(ExitReason::SmiWithoutSmm);
                }
                return Step::from_error(e);
            }
        };
        match exit {
            VcpuExit::IoIn(port, data) => {
                let data: *mut [u8] = data;
                let size = self.port_access_size();
                // SAFETY: `data` is inside the mapping of `kvm_run`, which lives as
                // long as `self.fd`. The borrow in `port_access_size` has ended and
                // KVM does not touch the buffer until the next `KVM_RUN`.
                let data = unsafe { &mut *data };
                // Never show the guest what earlier accesses left in the buffer (S-V5).
                data.fill(0xff);
                for item in data.chunks_mut(size) {
                    if ends(bus.port_read(port, item)) {
                        return Step::Terminated;
                    }
                }
                Step::Continue
            }
            VcpuExit::IoOut(port, data) => {
                let data: *const [u8] = data;
                let size = self.port_access_size();
                // SAFETY: as for `IoIn`.
                let data = unsafe { &*data };
                for item in data.chunks(size) {
                    if ends(bus.port_write(port, item)) {
                        return Step::Terminated;
                    }
                }
                Step::Continue
            }
            VcpuExit::MmioRead(address, data) => {
                data.fill(0xff);
                if ends(bus.mmio_read(address, data)) {
                    return Step::Terminated;
                }
                Step::Continue
            }
            VcpuExit::MmioWrite(address, data) => {
                if ends(bus.mmio_write(address, data)) {
                    return Step::Terminated;
                }
                Step::Continue
            }
            VcpuExit::IoapicEoi(vector) => {
                self.interrupts.end_of_interrupt(vector);
                Step::Continue
            }
            VcpuExit::Shutdown => Step::Abnormal(ExitReason::TripleFault),
            VcpuExit::FailEntry(hardware_reason, cpu) => Step::Abnormal(ExitReason::EntryFailure {
                hardware_reason,
                cpu,
            }),
            VcpuExit::InternalError => Step::Abnormal(self.internal_error()),
            other => {
                let detail = format!("{other:?}");
                let number = self.fd.get_kvm_run().exit_reason;
                Step::Abnormal(ExitReason::Unexpected { number, detail })
            }
        }
    }

    /// Whether the vCPU was in SMM at the end of the last `KVM_RUN`.
    fn is_in_smm(&mut self) -> bool {
        u32::from(self.fd.get_kvm_run().flags) & KVM_RUN_X86_SMM != 0
    }

    /// Size of one element of the current port access.
    ///
    /// String instructions transfer several elements in one exit, and `VcpuExit`
    /// gives only the total length.
    fn port_access_size(&mut self) -> usize {
        let run = self.fd.get_kvm_run();
        // SAFETY: called only for `KVM_EXIT_IO`, for which KVM fills `io`. Its
        // fields are integers, so any content is valid.
        let io = unsafe { run.__bindgen_anon_1.io };
        usize::from(io.size).max(1)
    }

    /// Details of `KVM_EXIT_INTERNAL_ERROR`.
    fn internal_error(&mut self) -> ExitReason {
        let run = self.fd.get_kvm_run();
        // SAFETY: called only for `KVM_EXIT_INTERNAL_ERROR`, for which KVM fills
        // `internal`. Its fields are integers, so any content is valid.
        let internal = unsafe { run.__bindgen_anon_1.internal };
        let len = internal.data.len().min(internal.ndata as usize);
        ExitReason::InternalError {
            suberror: internal.suberror,
            data: internal.data[..len].to_vec(),
        }
    }

    fn abnormal_exit(&self, reason: ExitReason) -> Box<AbnormalExit> {
        Box::new(AbnormalExit {
            vcpu: self.id,
            reason,
            registers: self.registers(),
        })
    }
}

#[cfg(test)]
mod tests {
    use kvm_bindings::{
        KVM_INTERNAL_ERROR_DELIVERY_EV, KVM_INTERNAL_ERROR_SIMUL_EX,
        KVM_INTERNAL_ERROR_UNEXPECTED_EXIT_REASON,
    };

    use super::*;

    /// The others would mean that KVM did something else with the vCPU.
    #[test]
    fn only_one_internal_error_means_that_there_was_no_instruction() {
        let error = |suberror| ExitReason::InternalError {
            suberror,
            data: vec![1, 2],
        };
        assert!(error(KVM_INTERNAL_ERROR_EMULATION).found_no_instruction());
        for other in [
            0,
            KVM_INTERNAL_ERROR_SIMUL_EX,
            KVM_INTERNAL_ERROR_DELIVERY_EV,
            KVM_INTERNAL_ERROR_UNEXPECTED_EXIT_REASON,
            u32::MAX,
        ] {
            assert!(!error(other).found_no_instruction(), "{other}");
        }
        assert!(!ExitReason::TripleFault.found_no_instruction());
    }

    #[test]
    fn interruption_and_ap_wakeup_are_not_errors() {
        let step = |errno| Step::from_error(kvm_ioctls::Error::new(errno));
        assert_eq!(step(libc::EINTR), Step::Interrupted);
        assert_eq!(step(libc::EAGAIN), Step::Continue);
        assert_eq!(
            step(libc::EFAULT),
            Step::Abnormal(ExitReason::RunFailed(kvm_ioctls::Error::new(libc::EFAULT)))
        );
    }

    #[test]
    fn failures_that_follow_from_an_smi_are_left_out() {
        let failed = |errno| ExitReason::RunFailed(kvm_ioctls::Error::new(errno));
        let (smi, eio, other) = (
            ExitReason::SmiWithoutSmm,
            failed(libc::EIO),
            failed(libc::EFAULT),
        );
        let kept = |reasons: &[&ExitReason]| {
            // A thread that panicked has no reason.
            let reasons = reasons.iter().map(|r| Some((*r).clone())).chain([None]);
            let mut reasons: Vec<_> = reasons.collect();
            keep_causes(&mut reasons, Option::as_ref);
            assert_eq!(reasons.pop(), Some(None));
            reasons.into_iter().flatten().collect::<Vec<_>>()
        };
        assert_eq!(kept(&[&eio, &smi, &other, &eio]), [smi, other.clone()]);
        assert_eq!(kept(&[&eio, &other]), [eio, other]);
    }

    #[test]
    fn waiting_interrupts_are_named_by_their_vectors() {
        let mut bytes = [0; 1024];
        // The second word of the IRR, the last one of the ISR, and the spurious vector.
        bytes[0x210] = 0b10;
        bytes[0x173] = 0x80;
        bytes[0xf1] = 1;
        let mut report = InterruptReport {
            lapic: LapicState::from_bytes(bytes),
            tsc_deadline: 1000,
            tsc: 1500,
        };
        let text = "irr [21] isr [ff] svr 100 tpr 0 timer 0 deadline ";
        assert_eq!(report.to_string(), format!("{text}-500"));
        report.tsc_deadline = 0;
        assert_eq!(report.to_string(), format!("{text}none"));
    }

    #[test]
    fn record_without_registers_still_names_the_reason() {
        let record = AbnormalExit {
            vcpu: 2,
            reason: ExitReason::Unexpected {
                number: 99,
                detail: "Unsupported(99)".to_owned(),
            },
            registers: Err(VmError::Kvm {
                operation: "read the general registers",
                source: kvm_ioctls::Error::new(libc::EIO),
            }),
        };
        let text = record.to_string();
        assert!(text.contains("vCPU 2 stopped: unexpected KVM exit 99"));
        assert!(text.contains("registers are unavailable"));
    }
}
