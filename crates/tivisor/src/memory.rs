//! Guest RAM in sealed shared memory (S-M3, D-11).

use std::ffi::CStr;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU8, Ordering};

use crate::range_map::AddressRange;

const NAME: &CStr = c"tivisor-ram";

/// Creates zeroed shared memory whose size can never change.
///
/// Without the seals, a process that shares the file could shrink it, and the next
/// access of the VMM would end in SIGBUS (S-M3).
fn sealed_memfd(len: u64) -> io::Result<File> {
    // SAFETY: `NAME` is a valid C string and the call has no other memory operand.
    let fd = unsafe {
        libc::memfd_create(
            NAME.as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING | libc::MFD_NOEXEC_SEAL,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` was just created and has no other owner.
    let file = unsafe { File::from_raw_fd(fd) };
    file.set_len(len)?;
    let seals = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
    // SAFETY: the call has no memory operand.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, seals) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

/// A shared, writable mapping of a whole file.
#[derive(Debug)]
struct Mapping {
    host: NonNull<AtomicU8>,
    len: usize,
}

// SAFETY: `host` points to a mapping owned by this value and not tied to a thread.
unsafe impl Send for Mapping {}
// SAFETY: shared access goes only through `AtomicU8`.
unsafe impl Sync for Mapping {}

impl Mapping {
    /// Maps `len` bytes of `file`, which must be the size of the file.
    fn new(file: &File, len: usize) -> io::Result<Self> {
        // SAFETY: a new mapping at an address chosen by the kernel does not affect
        // existing memory. The result is checked below.
        let host = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if host == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let host = NonNull::new(host.cast())
            .ok_or_else(|| io::Error::other("mmap returned a null address"))?;
        let mapping = Self { host, len };
        // Core dumps must not contain data of the guest (D-9).
        // SAFETY: the range is exactly the new mapping, and the advice does not
        // change its content.
        if unsafe { libc::madvise(host.as_ptr().cast(), len, libc::MADV_DONTDUMP) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(mapping)
    }

    /// The guest may change the bytes at any time, hence atomics instead of `&[u8]`.
    fn bytes(&self) -> &[AtomicU8] {
        // SAFETY: `host` is valid for `len` bytes until `self` is dropped, because the
        // seals keep the file at its size. Any byte is a valid `AtomicU8`, and this
        // process accesses them only as atomics.
        unsafe { std::slice::from_raw_parts(self.host.as_ptr(), self.len) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: this is exactly the mapping created in `new`. The VM keeps it until
        // its file descriptors are closed, so no guest can use it.
        unsafe { libc::munmap(self.host.as_ptr().cast(), self.len) };
    }
}

/// A range of guest RAM and where it is in the mapping.
#[derive(Debug, Clone, Copy)]
struct Placement {
    guest: AddressRange,
    offset: usize,
}

/// All RAM of a VM, in one file.
///
/// [`GuestMemory::write`] is the only way for the VMM to change it, so that no write
/// can miss the record of changed pages (S-M6).
#[derive(Debug)]
pub(crate) struct GuestMemory {
    mapping: Mapping,
    placements: Vec<Placement>,
}

impl GuestMemory {
    /// Allocates zeroed RAM for ranges that do not overlap.
    pub(crate) fn new(ranges: &[AddressRange]) -> io::Result<Self> {
        let mut placements = Vec::new();
        let mut len = 0usize;
        for &guest in ranges {
            placements.push(Placement { guest, offset: len });
            len = usize::try_from(guest.len())
                .ok()
                .and_then(|l| len.checked_add(l))
                .ok_or_else(|| io::Error::from(io::ErrorKind::FileTooLarge))?;
        }
        // The mapping keeps the file alive after the descriptor is closed.
        let file = sealed_memfd(len as u64)?;
        let mapping = Mapping::new(&file, len)?;
        Ok(Self {
            mapping,
            placements,
        })
    }

    /// Each range with the host address of its first byte.
    pub(crate) fn host_addresses(&self) -> impl Iterator<Item = (AddressRange, u64)> {
        let base = self.mapping.host.as_ptr() as u64;
        let placements = self.placements.iter();
        placements.map(move |p| (p.guest, base + p.offset as u64))
    }

    /// The `len` bytes at `address`, if all of them are in one range.
    fn bytes(&self, address: u64, len: usize) -> Option<&[AtomicU8]> {
        let mut placements = self.placements.iter();
        let p = placements.find(|p| p.guest.contains(address, len as u64))?;
        let start = p.offset + usize::try_from(address - p.guest.start()).ok()?;
        self.mapping.bytes().get(start..start.checked_add(len)?)
    }

    /// Copies `data` to RAM. Returns `None`, without writing, if it does not fit.
    pub(crate) fn write(&self, address: u64, data: &[u8]) -> Option<()> {
        for (to, from) in self.bytes(address, data.len())?.iter().zip(data) {
            to.store(*from, Ordering::Relaxed);
        }
        self.record_write(address, data.len());
        Some(())
    }

    /// Records changed pages. Called after the bytes are written, with the length
    /// that was written (S-M6).
    ///
    /// Nothing reads the record until VMs can be saved, so it is not kept yet.
    fn record_write(&self, _address: u64, _len: usize) {}

    /// Fills `data` from RAM. Returns `None` if the range is not inside it.
    pub(crate) fn read(&self, address: u64, data: &mut [u8]) -> Option<()> {
        for (from, to) in self.bytes(address, data.len())?.iter().zip(data) {
            *to = from.load(Ordering::Relaxed);
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory(ranges: &[(u64, u64)]) -> GuestMemory {
        let ranges: Vec<_> = ranges
            .iter()
            .map(|&(start, len)| AddressRange::new(start, len).unwrap())
            .collect();
        GuestMemory::new(&ranges).unwrap()
    }

    #[test]
    fn size_of_the_file_is_sealed() {
        let file = sealed_memfd(0x2000).unwrap();
        // SAFETY: the call has no memory operand.
        let seals = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GET_SEALS) };
        let expected = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
        assert_eq!(seals & expected, expected);

        for len in [0, 0x1000, 0x3000] {
            let error = file.set_len(len).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::EPERM), "{len:#x}");
        }
        assert_eq!(file.metadata().unwrap().len(), 0x2000);
    }

    #[test]
    fn mapping_shares_the_file() {
        use std::os::unix::fs::FileExt;
        let file = sealed_memfd(0x1000).unwrap();
        let mapping = Mapping::new(&file, 0x1000).unwrap();
        file.write_all_at(&[7], 5).unwrap();
        assert_eq!(mapping.bytes()[5].load(Ordering::Relaxed), 7);
    }

    #[test]
    fn access_stays_inside_one_range() {
        let ram = memory(&[(0x1000, 0x1000), (0x8000, 0x1000)]);
        let mut two = [0xff; 2];

        ram.read(0x1000, &mut two).unwrap();
        assert_eq!(two, [0, 0]);
        ram.write(0x1ffe, &[1, 2]).unwrap();
        ram.write(0x8000, &[3, 4]).unwrap();
        ram.read(0x1ffe, &mut two).unwrap();
        assert_eq!(two, [1, 2]);
        ram.read(0x8000, &mut two).unwrap();
        assert_eq!(two, [3, 4]);

        for address in [0, 0xfff, 0x1fff, 0x2000, 0x7fff, 0x8fff, u64::MAX] {
            assert!(ram.write(address, &[9, 9]).is_none(), "{address:#x}");
            assert!(ram.read(address, &mut two).is_none(), "{address:#x}");
        }
        // A rejected write changes nothing, not even the part that would fit.
        ram.read(0x1ffe, &mut two).unwrap();
        assert_eq!(two, [1, 2]);
        ram.read(0x8000, &mut two).unwrap();
        assert_eq!(two, [3, 4]);
    }

    #[test]
    fn ranges_do_not_share_memory() {
        let starts = [0x1000, 0x8000, 0x2_0000];
        let ram = memory(&starts.map(|start| (start, 0x1000)));
        for (value, start) in (1..).zip(starts) {
            ram.write(start, &[value; 0x1000]).unwrap();
        }
        for (value, start) in (1..).zip(starts) {
            let mut page = [0; 0x1000];
            ram.read(start, &mut page).unwrap();
            assert_eq!(page, [value; 0x1000], "{start:#x}");
        }
    }

    #[test]
    fn a_vm_without_ram_is_rejected() {
        assert!(GuestMemory::new(&[]).is_err());
    }
}
