//! Files of the host that are read while VMs are created (D-42).
//!
//! All of them are opened once, before the first VM. A VM that starts after a reset uses the same
//! descriptors, so that this process does not have to open files any more when a guest has run.
//! The number of CPUs is here too, because it needs files.

use std::fs::File;
use std::io::{self, ErrorKind};
use std::os::unix::fs::FileExt;
use std::thread;

use crate::memory::{HugePagePool, HugePageSize, PoolFiles};

/// The largest difference between the TSC frequencies that KVM ignores. The host can change it.
pub(crate) const KVM_TOLERANCE_PATH: &str = "/sys/module/kvm/parameters/tsc_tolerance_ppm";

/// A file, or why it could not be opened. That only matters to those who need the file.
#[derive(Debug)]
pub(crate) struct HostFile(io::Result<File>);

impl HostFile {
    pub(crate) fn open(path: &str) -> Self {
        Self(File::open(path))
    }

    /// The open file. Returns the error of opening it as often as this is called.
    pub(crate) fn file(&self) -> io::Result<&File> {
        self.0.as_ref().map_err(|e| match e.raw_os_error() {
            Some(code) => io::Error::from_raw_os_error(code),
            None => e.kind().into(),
        })
    }

    /// What the file contains now. The kernel creates the content when somebody reads the start.
    pub(crate) fn read(&self) -> io::Result<String> {
        let file = self.file()?;
        let mut content = Vec::new();
        let mut buffer = [0; 4096];
        loop {
            match file.read_at(&mut buffer, content.len() as u64) {
                Ok(0) => break,
                Ok(count) => content.extend(&buffer[..count]),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        String::from_utf8(content).map_err(io::Error::other)
    }
}

#[cfg(test)]
impl From<io::Result<File>> for HostFile {
    fn from(file: io::Result<File>) -> Self {
        Self(file)
    }
}

/// The files.
#[derive(Debug)]
pub(crate) struct HostFiles {
    /// `/proc/self/pagemap`, which tells the size of the pages of this process. That includes
    /// memory that is mapped after the file was opened.
    pub(crate) pagemap: HostFile,
    /// `/proc/meminfo`.
    pub(crate) meminfo: HostFile,
    /// [`KVM_TOLERANCE_PATH`].
    pub(crate) kvm_tolerance: HostFile,
    /// How many CPUs this process could use when it began, with the limit of its cgroup. A limit
    /// that changes later has no effect here.
    pub(crate) cpus: usize,
    /// The numbers of the pages that the host has reserved. Only for VMs that use them.
    pub(crate) huge_pages: Option<PoolFiles>,
}

impl HostFiles {
    /// Opens the files. Most VMs do not need all of them, so an error is only returned when
    /// somebody uses the file.
    pub(crate) fn open() -> Self {
        Self {
            pagemap: Self::open_page_map(),
            meminfo: HostFile::open("/proc/meminfo"),
            kvm_tolerance: HostFile::open(KVM_TOLERANCE_PATH),
            cpus: thread::available_parallelism().map_or(1, usize::from),
            huge_pages: None,
        }
    }

    /// How many pages of this size the host has now. An error if nobody has opened the files for it.
    pub(crate) fn huge_page_pool(&self, page: HugePageSize) -> io::Result<HugePagePool> {
        let files = self.huge_pages.as_ref().filter(|files| files.page == page);
        files.ok_or(ErrorKind::NotFound)?.read()
    }

    /// The privileges of this moment decide what the file tells.
    pub(crate) fn open_page_map() -> HostFile {
        HostFile::open("/proc/self/pagemap")
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    /// The test of the available memory would otherwise use the value from the start of the
    /// process.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot read /proc")]
    fn every_read_returns_the_current_content() {
        // This one changes with every reader of the clock, whatever the host does.
        let uptime = HostFile::open("/proc/uptime");
        let meminfo = HostFiles::open().meminfo;
        for file in [uptime, meminfo] {
            let first = file.read().unwrap();
            assert!(first.ends_with('\n'), "{first}");
            let start = Instant::now();
            // The numbers of the memory change when somebody uses some.
            let mut used = Vec::new();
            while file.read().unwrap() == first {
                assert!(start.elapsed() < Duration::from_secs(300), "{first}");
                if used.len() < 64 {
                    used.push(vec![1_u8; 1 << 20]);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot read /proc")]
    fn an_error_is_returned_every_time() {
        let missing = HostFile::open("/proc/there-is-no-such-file");
        for _ in 0..2 {
            let error = missing.file().unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::ENOENT));
            assert_eq!(missing.read().unwrap_err().kind(), ErrorKind::NotFound);
        }
        // This one can be opened and not be read.
        let directory = HostFile::open("/proc");
        assert_eq!(
            directory.read().unwrap_err().raw_os_error(),
            Some(libc::EISDIR)
        );
    }
}
