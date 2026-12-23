//! Interface between vCPUs and emulated devices.

/// Receives port and MMIO accesses of the guest.
///
/// Every access is passed exactly as KVM reported it. One guest instruction can
/// cause several accesses, and their lengths are not always a power of two: an
/// access that crosses a page is split (S-V3). The guest chooses addresses and
/// lengths, so implementations must accept any of them without panicking (S-G4).
///
/// For reads, `data` is already filled with ones. Leaving it untouched gives the
/// value that S-V5 requires where no device exists.
pub trait Bus {
    /// Reads `data.len()` bytes from an I/O port.
    fn port_read(&self, port: u16, data: &mut [u8]);
    /// Writes `data` to an I/O port.
    fn port_write(&self, port: u16, data: &[u8]);
    /// Reads `data.len()` bytes from a guest physical address without RAM.
    fn mmio_read(&self, address: u64, data: &mut [u8]);
    /// Writes `data` to a guest physical address without RAM.
    fn mmio_write(&self, address: u64, data: &[u8]);
}
