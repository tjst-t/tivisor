//! The state of a vCPU, for saving and restoring a VM (S-L1, S-L2, D-6).
//!
//! [`Vcpu::state`] reads everything from a vCPU that is stopped. A state can only be
//! given to a vCPU that has never run: [`Vm::create_vcpus_to_restore`] returns
//! [`NewVcpu`]s, and only the last step returns a [`Vcpu`], which can run.
//!
//! | Item | KVM calls | Step of S-L2 |
//! |---|---|---|
//! | Whether the vCPU runs, is halted, or waits for INIT or SIPI | `MP_STATE` | 4 |
//! | General registers, RIP, RFLAGS | `REGS` | 4 |
//! | Segments, descriptor tables, control registers, EFER, base and mode of the LAPIC, PDPTRs | `SREGS2` | 4 |
//! | x87, SSE, AVX and later extensions, PKRU | `GET_XSAVE2`, `SET_XSAVE` | 4 |
//! | XCR0 | `XCRS` | 4 |
//! | DR0 to DR3, DR6, DR7 | `DEBUGREGS` | 4 |
//! | Exceptions, interrupts and NMIs on their way to the guest, the NMI mask, the interrupt shadow, SMM, a latched INIT, a triple fault | `VCPU_EVENTS` | 8 |
//!
//! Not part of the state:
//!
//! - MSRs and the LAPIC are not saved yet.
//! - Nested virtualization is not saved. [`Vcpu::state`] fails if the guest uses it.
//! - The vector of a SIPI. Reading the MP state makes KVM deliver it.
//! - An SMI for a vCPU that waits for a SIPI. Linux 6.12 cannot restore both, and the VMs
//!   have no SMM. [`VcpuState::discarded_smi`] tells that it happened.
//! - The EOI of a level-triggered interrupt that KVM has not reported to the IOAPIC yet.
//!   No call shows it. The state of the IOAPIC has to be corrected instead (S-L1).
//! - `SREGS` and `FPU` contain nothing that is not in the table.
//! - The CPUID belongs to the configuration of the VM, and the TSC to its clocks.
//!
//! A state that comes from a file is not trusted. KVM refuses some wrong values, but it
//! ignores or changes others without an error. [`PreparedVcpu::finish`] therefore reads
//! everything again, and fails if anything differs. Some values that no CPU can have stay
//! as they are, such as reserved bits of RFLAGS. The guest then stops when it runs, and
//! nothing else is harmed.

use std::fmt;
use std::os::fd::AsRawFd;

use kvm_bindings::{
    KVM_MP_STATE_HALTED, KVM_MP_STATE_INIT_RECEIVED, KVM_MP_STATE_RUNNABLE,
    KVM_MP_STATE_UNINITIALIZED, KVM_STATE_NESTED_FORMAT_SVM, KVM_STATE_NESTED_FORMAT_VMX,
    KVM_STATE_NESTED_GIF_SET, KVM_VCPUEVENT_VALID_NMI_PENDING, KVM_VCPUEVENT_VALID_PAYLOAD,
    KVM_VCPUEVENT_VALID_SHADOW, KVM_VCPUEVENT_VALID_SMM, KVM_VCPUEVENT_VALID_TRIPLE_FAULT,
    kvm_debugregs, kvm_mp_state, kvm_nested_state, kvm_regs, kvm_segment, kvm_sregs2,
    kvm_vcpu_events, kvm_xcr, kvm_xcrs, kvm_xsave,
};
use kvm_ioctls::{Cap, KvmNestedStateBuffer, VcpuFd};

use crate::vcpu::Vcpu;
#[cfg(doc)]
use crate::vm::Vm;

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
    /// The XSAVE data does not have the size that this host uses.
    XsaveSize {
        /// The size that KVM uses.
        expected: usize,
        /// The size of the data.
        found: usize,
    },
    /// This item has a form that is not known.
    Unknown(&'static str),
    /// No vCPU can have these two items together.
    Conflict(&'static str, &'static str),
    /// KVM did not keep the value of this item.
    Changed(&'static str),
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
            Self::Conflict(one, other) => write!(f, "the {one} contradicts the {other}"),
            Self::Changed(item) => write!(f, "KVM does not keep the value of this item: {item}"),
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
    /// What the guest has not received yet, and what delays it.
    pub events: kvm_vcpu_events,
    /// Whether an SMI was removed from `events`. This is only for the log. A restore
    /// ignores it.
    pub discarded_smi: bool,
}

impl VcpuState {
    /// The first item that differs.
    fn difference(&self, other: &Self) -> Option<&'static str> {
        // Names all fields, so that none can be forgotten.
        let Self {
            id,
            mp_state,
            general,
            special,
            xsave,
            xcr0,
            debug,
            events,
            discarded_smi: _,
        } = self;
        let items = [
            (*id == other.id, "ID"),
            (*mp_state == other.mp_state, "MP state"),
            (*general == other.general, "general registers"),
            (*special == other.special, "special registers"),
            (*xsave == other.xsave, "XSAVE data"),
            (*xcr0 == other.xcr0, "XCR0"),
            (*debug == other.debug, "debug registers"),
            (*events == other.events, "events"),
        ];
        items.iter().find(|(same, _)| !same).map(|(_, name)| *name)
    }
}

impl Vcpu {
    /// Reads the state (S-L1). This does not change what the guest will do, so the vCPU
    /// can also continue.
    ///
    /// The vCPU must not have run, or its last run must have ended because of a stop
    /// request. This is always so in [`Paused::on_each`](crate::vcpu_threads::Paused).
    pub fn state(&self) -> Result<VcpuState, StateError> {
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
        let mut state = VcpuState {
            id: self.id(),
            mp_state,
            general: fd
                .get_regs()
                .map_err(failed("read the general registers"))?,
            special: special_registers(fd)?,
            xsave: xsave(self)?,
            xcr0: xcr0(fd)?,
            debug: debug_registers(fd)?,
            // Last, because the other calls can change the events.
            events: events(fd)?,
            discarded_smi: false,
        };
        if state.mp_state == KVM_MP_STATE_INIT_RECEIVED && state.events.smi.pending != 0 {
            state.events.smi.pending = 0;
            state.discarded_smi = true;
        }
        Ok(state)
    }
}

/// A vCPU that has never run and still has its initial state.
#[derive(Debug)]
pub struct NewVcpu(Vcpu);

impl NewVcpu {
    pub(crate) fn new(vcpu: Vcpu) -> Self {
        Self(vcpu)
    }

    /// Writes the part of the state that does not depend on the clocks (step 4 of S-L2).
    /// The RAM must already have its content.
    ///
    /// After an error, the VM is of no use.
    pub fn prepare(self, state: VcpuState) -> Result<PreparedVcpu, StateError> {
        let Self(vcpu) = self;
        if state.id != vcpu.id() {
            return Err(StateError::WrongVcpu {
                vcpu: vcpu.id(),
                state: state.id,
            });
        }
        check_mp_state(state.mp_state)?;
        check_events(&state.events)?;
        let smi = &state.events.smi;
        if state.mp_state == KVM_MP_STATE_INIT_RECEIVED && (smi.pending != 0 || smi.smm != 0) {
            return Err(StateError::Conflict("MP state", "SMI"));
        }
        let fd = vcpu.fd();
        fd.set_regs(&state.general)
            .map_err(failed("write the general registers"))?;
        set_special_registers(fd, &state.special)?;
        // After the special registers, because writing them makes the first vCPU runnable if
        // all registers are as after a reset.
        fd.set_mp_state(kvm_mp_state {
            mp_state: state.mp_state,
        })
        .map_err(failed("write the MP state"))?;
        set_xsave(&vcpu, &state.xsave)?;
        set_xcr0(fd, state.xcr0)?;
        fd.set_debug_regs(&state.debug)
            .map_err(failed("write the debug registers"))?;
        Ok(PreparedVcpu { vcpu, state })
    }
}

/// A vCPU that has a part of its state, and needs the clocks of the VM next (step 5 of
/// S-L2).
#[derive(Debug)]
pub struct PreparedVcpu {
    vcpu: Vcpu,
    state: VcpuState,
}

impl PreparedVcpu {
    /// Writes the rest of the state (step 8 of S-L2), and checks that KVM has kept all of
    /// it. The vCPU can run then.
    ///
    /// After an error, the VM is of no use.
    pub fn finish(self) -> Result<Vcpu, StateError> {
        let Self { vcpu, state } = self;
        // Last, because writing registers discards exceptions.
        vcpu.fd()
            .set_vcpu_events(&state.events)
            .map_err(failed("write the events"))?;
        match vcpu.state()?.difference(&state) {
            None => Ok(vcpu),
            Some(item) => Err(StateError::Changed(item)),
        }
    }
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
    let expected = xsave_size(vcpu)?;
    if data.len() != expected {
        return Err(StateError::XsaveSize {
            expected,
            found: data.len(),
        });
    }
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
    use crate::control::Control;
    use crate::host::Host;
    use crate::topology::Topology;
    use crate::vcpu::ExitReason;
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

    fn vm() -> Vm {
        let host = Host::open().unwrap();
        let map = AddressMap::direct_boot(2 << 20, host.guest_address_bits().unwrap()).unwrap();
        let vm = VmBuilder::new(&host, &map, Topology::one_package(1));
        vm.unwrap().build()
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

        let new = vm().create_vcpus_to_restore().unwrap().remove(0);
        let mut vcpu = new.prepare(state).unwrap().finish().unwrap();
        let control = Control::new(DeviceBus::new(AddressMap::new([]).unwrap()).1).0;
        let end = vcpu.run(&NoBus, &control).unwrap_err();
        assert_eq!(end.reason, ExitReason::TripleFault);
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
