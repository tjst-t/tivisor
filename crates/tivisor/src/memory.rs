//! Guest RAM: the minimum needed to run a vCPU.
//!
//! Backlog item #11 replaces this with sealed shared memory (D-11) and an
//! address map (D-4).

use std::io;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU8, Ordering};

/// Zeroed anonymous memory that backs one range of guest RAM.
#[derive(Debug)]
pub(crate) struct RamRegion {
    guest_address: u64,
    host: NonNull<AtomicU8>,
    len: usize,
}

// SAFETY: `host` points to a mapping owned by this value and not tied to a thread.
unsafe impl Send for RamRegion {}
// SAFETY: shared access goes only through `AtomicU8`.
unsafe impl Sync for RamRegion {}

impl RamRegion {
    pub(crate) fn new(guest_address: u64, len: usize) -> io::Result<Self> {
        // SAFETY: a new anonymous mapping at an address chosen by the kernel does
        // not affect existing memory. The result is checked below.
        let host = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        if host == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let host = NonNull::new(host.cast())
            .ok_or_else(|| io::Error::other("mmap returned a null address"))?;
        Ok(Self {
            guest_address,
            host,
            len,
        })
    }

    pub(crate) fn guest_address(&self) -> u64 {
        self.guest_address
    }

    pub(crate) fn host_address(&self) -> u64 {
        self.host.as_ptr() as u64
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// The `len` bytes at `guest_address`, if all of them are in this region.
    ///
    /// The guest may change the bytes at any time, hence atomics instead of `&[u8]`.
    fn bytes(&self, guest_address: u64, len: usize) -> Option<&[AtomicU8]> {
        // SAFETY: `host` is valid for `len` bytes until `self` is dropped, any byte
        // is a valid `AtomicU8`, and this process accesses them only as atomics.
        let all = unsafe { std::slice::from_raw_parts(self.host.as_ptr(), self.len) };
        let start = usize::try_from(guest_address.checked_sub(self.guest_address)?).ok()?;
        all.get(start..start.checked_add(len)?)
    }

    /// Copies `data` into the region. Returns `None` if it does not fit.
    pub(crate) fn write(&self, guest_address: u64, data: &[u8]) -> Option<()> {
        for (to, from) in self.bytes(guest_address, data.len())?.iter().zip(data) {
            to.store(*from, Ordering::Relaxed);
        }
        Some(())
    }

    /// Fills `data` from the region. Returns `None` if the range is not inside it.
    pub(crate) fn read(&self, guest_address: u64, data: &mut [u8]) -> Option<()> {
        for (from, to) in self.bytes(guest_address, data.len())?.iter().zip(data) {
            *to = from.load(Ordering::Relaxed);
        }
        Some(())
    }
}

impl Drop for RamRegion {
    fn drop(&mut self) {
        // SAFETY: this is exactly the mapping created in `new`. The VM keeps the
        // region until its file descriptors are closed, so no guest can use it.
        unsafe { libc::munmap(self.host.as_ptr().cast(), self.len) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_stays_inside_the_region() {
        let ram = RamRegion::new(0x1000, 0x1000).unwrap();
        let mut two = [0xff; 2];

        ram.read(0x1000, &mut two).unwrap();
        assert_eq!(two, [0, 0]);
        ram.write(0x1ffe, &[1, 2]).unwrap();
        ram.read(0x1ffe, &mut two).unwrap();
        assert_eq!(two, [1, 2]);

        for address in [0, 0xfff, 0x1fff, 0x2000, u64::MAX] {
            assert!(ram.write(address, &[1, 2]).is_none(), "{address:#x}");
            assert!(ram.read(address, &mut two).is_none(), "{address:#x}");
        }
    }

    #[test]
    fn empty_region_is_rejected() {
        assert!(RamRegion::new(0, 0).is_err());
    }
}
