//! The structs of the KVM API that are in a saved state.
//!
//! All fields are here, in the order of the API and with the padding. So the bytes are the same as
//! in the memory of the kernel, and the document does not have to list them.

use kvm_bindings::{
    kvm_debugregs, kvm_dtable, kvm_regs, kvm_segment, kvm_sregs2, kvm_vcpu_events,
    kvm_vcpu_events__bindgen_ty_1, kvm_vcpu_events__bindgen_ty_2, kvm_vcpu_events__bindgen_ty_3,
    kvm_vcpu_events__bindgen_ty_4, kvm_vcpu_events__bindgen_ty_5,
};

use super::format::{Item, ItemError, record};

record!(kvm_regs {
    rax: u64,
    rbx: u64,
    rcx: u64,
    rdx: u64,
    rsi: u64,
    rdi: u64,
    rsp: u64,
    rbp: u64,
    r8: u64,
    r9: u64,
    r10: u64,
    r11: u64,
    r12: u64,
    r13: u64,
    r14: u64,
    r15: u64,
    rip: u64,
    rflags: u64,
});

record!(kvm_segment {
    base: u64,
    limit: u32,
    selector: u16,
    type_: u8,
    present: u8,
    dpl: u8,
    db: u8,
    s: u8,
    l: u8,
    g: u8,
    avl: u8,
    unusable: u8,
    padding: u8,
});

record!(kvm_dtable {
    base: u64,
    limit: u16,
    padding: [u16; 3],
});

record!(kvm_sregs2 {
    cs: kvm_segment,
    ds: kvm_segment,
    es: kvm_segment,
    fs: kvm_segment,
    gs: kvm_segment,
    ss: kvm_segment,
    tr: kvm_segment,
    ldt: kvm_segment,
    gdt: kvm_dtable,
    idt: kvm_dtable,
    cr0: u64,
    cr2: u64,
    cr3: u64,
    cr4: u64,
    cr8: u64,
    efer: u64,
    apic_base: u64,
    flags: u64,
    pdptrs: [u64; 4],
});

record!(kvm_debugregs {
    db: [u64; 4],
    dr6: u64,
    dr7: u64,
    flags: u64,
    reserved: [u64; 9],
});

record!(kvm_vcpu_events {
    exception: kvm_vcpu_events__bindgen_ty_1,
    interrupt: kvm_vcpu_events__bindgen_ty_2,
    nmi: kvm_vcpu_events__bindgen_ty_3,
    sipi_vector: u32,
    flags: u32,
    smi: kvm_vcpu_events__bindgen_ty_4,
    triple_fault: kvm_vcpu_events__bindgen_ty_5,
    reserved: [u8; 26],
    exception_has_payload: u8,
    exception_payload: u64,
});

// The exception.
record!(kvm_vcpu_events__bindgen_ty_1 {
    injected: u8,
    nr: u8,
    has_error_code: u8,
    pending: u8,
    error_code: u32,
});

// The interrupt.
record!(kvm_vcpu_events__bindgen_ty_2 {
    injected: u8,
    nr: u8,
    soft: u8,
    shadow: u8,
});

// The NMI.
record!(kvm_vcpu_events__bindgen_ty_3 {
    injected: u8,
    pending: u8,
    masked: u8,
    pad: u8,
});

// The SMI.
record!(kvm_vcpu_events__bindgen_ty_4 {
    smm: u8,
    pending: u8,
    smm_inside_nmi: u8,
    latched_init: u8,
});

// The triple fault.
record!(kvm_vcpu_events__bindgen_ty_5 { pending: u8 });

/// Whether the struct has no padding without a name. Its bytes would be missing here.
const fn is_complete<T: Item<ItemError>>() -> bool {
    T::MIN_LEN == size_of::<T>()
}
const _: () = assert!(
    is_complete::<kvm_regs>()
        && is_complete::<kvm_sregs2>()
        && is_complete::<kvm_debugregs>()
        && is_complete::<kvm_vcpu_events>()
);

#[cfg(test)]
mod tests {
    use super::*;

    /// Each byte of the struct has another value than those next to it.
    fn same_as_in_memory<T: Item<ItemError> + Copy + PartialEq + std::fmt::Debug>() {
        let bytes: Vec<u8> = (0..size_of::<T>()).map(|i| (i % 251) as u8 + 1).collect();
        // SAFETY: `T` consists of integers, so any bytes are valid, and there are as many as it has.
        let value: T = unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast()) };
        let mut written = Vec::new();
        value.write(&mut written).unwrap();
        assert_eq!(written, bytes);
        let read = crate::saved::format::read_all::<T>(&bytes, 1 << 10);
        assert_eq!(read, Ok(value));
    }

    #[test]
    fn the_bytes_are_those_in_the_memory_of_the_kernel() {
        same_as_in_memory::<kvm_regs>();
        same_as_in_memory::<kvm_sregs2>();
        same_as_in_memory::<kvm_debugregs>();
        same_as_in_memory::<kvm_vcpu_events>();
    }
}
