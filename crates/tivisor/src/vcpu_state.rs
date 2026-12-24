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
//! - `SREGS` and `FPU` contain nothing that is not in the table.
//! - The CPUID belongs to the configuration of the VM, and the TSC to its clocks.
//!
//! A state that comes from a file is not trusted. KVM checks the values. What KVM would
//! ignore, or read beyond its end, is checked here.

use std::fmt;
use std::os::fd::AsRawFd;

use kvm_bindings::{
    KVM_STATE_NESTED_FORMAT_SVM, KVM_STATE_NESTED_FORMAT_VMX, KVM_STATE_NESTED_GIF_SET,
    KVM_VCPUEVENT_VALID_NMI_PENDING, KVM_VCPUEVENT_VALID_PAYLOAD, KVM_VCPUEVENT_VALID_SHADOW,
    KVM_VCPUEVENT_VALID_SMM, KVM_VCPUEVENT_VALID_TRIPLE_FAULT, kvm_debugregs, kvm_mp_state,
    kvm_nested_state, kvm_regs, kvm_sregs2, kvm_vcpu_events, kvm_xcr, kvm_xcrs, kvm_xsave,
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
            Self::Unknown(item) => write!(f, "the {item} have an unknown form"),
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
        if !nested_state_is_empty(self)? {
            return Err(StateError::Nested);
        }
        Ok(VcpuState {
            id: self.id(),
            mp_state: mp_state.mp_state,
            general: fd
                .get_regs()
                .map_err(failed("read the general registers"))?,
            special: special_registers(fd)?,
            xsave: xsave(self)?,
            xcr0: xcr0(fd)?,
            debug: debug_registers(fd)?,
            // Last, because the other calls can change the events.
            events: events(fd)?,
        })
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
        check_events(&state.events)?;
        let fd = vcpu.fd();
        fd.set_mp_state(kvm_mp_state {
            mp_state: state.mp_state,
        })
        .map_err(failed("write the MP state"))?;
        // Before the special registers, because KVM makes the first vCPU runnable if both
        // together are the state after a reset.
        fd.set_regs(&state.general)
            .map_err(failed("write the general registers"))?;
        set_special_registers(fd, &state.special)?;
        set_xsave(&vcpu, &state.xsave)?;
        set_xcr0(fd, state.xcr0)?;
        fd.set_debug_regs(&state.debug)
            .map_err(failed("write the debug registers"))?;
        Ok(PreparedVcpu {
            vcpu,
            events: state.events,
        })
    }
}

/// A vCPU that has a part of its state, and needs the clocks of the VM next (step 5 of
/// S-L2).
#[derive(Debug)]
pub struct PreparedVcpu {
    vcpu: Vcpu,
    events: kvm_vcpu_events,
}

impl PreparedVcpu {
    /// Writes the rest of the state (step 8 of S-L2). The vCPU can run then.
    ///
    /// After an error, the VM is of no use.
    pub fn finish(self) -> Result<Vcpu, StateError> {
        let Self { vcpu, events } = self;
        // Last, because writing registers discards exceptions.
        vcpu.fd()
            .set_vcpu_events(&events)
            .map_err(failed("write the events"))?;
        Ok(vcpu)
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
    Ok(registers)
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
    let events = fd.get_vcpu_events().map_err(failed("read the events"))?;
    check_events(&events)?;
    Ok(events)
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
    use super::*;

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
