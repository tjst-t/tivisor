//! RAM in pages that the host has reserved (hugetlb, D-11, D-52).
//!
//! The pages belong to a pool of the host. A mapping of the file reserves all of them, or fails.
//! Allocating them can still fail, for example because of a limit of the cgroup, and an access would
//! then end in SIGBUS. So all of them are allocated before the VM uses its RAM.

use std::fmt;
use std::io;
use std::time::Duration;

use crate::host_files::HostFile;

/// Size of the pages that the host has reserved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HugePageSize {
    /// 2 MiB.
    TwoMib,
    /// 1 GiB. Not every CPU has such pages.
    OneGib,
}

impl HugePageSize {
    /// The size in bytes.
    pub const fn bytes(self) -> u64 {
        match self {
            Self::TwoMib => 2 << 20,
            Self::OneGib => 1 << 30,
        }
    }

    /// The flags for `memfd_create`.
    #[cfg_attr(miri, expect(dead_code, reason = "Miri has no memfd"))]
    pub(super) fn memfd_flags(self) -> libc::c_uint {
        libc::MFD_HUGETLB
            | match self {
                Self::TwoMib => libc::MFD_HUGE_2MB,
                Self::OneGib => libc::MFD_HUGE_1GB,
            }
    }

    /// The directory of the kernel with the numbers of these pages.
    pub(crate) fn directory(self) -> &'static str {
        match self {
            Self::TwoMib => "/sys/kernel/mm/hugepages/hugepages-2048kB",
            Self::OneGib => "/sys/kernel/mm/hugepages/hugepages-1048576kB",
        }
    }

    /// The start of the names of the limits of a cgroup.
    fn limit(self) -> &'static str {
        match self {
            Self::TwoMib => "hugetlb.2MB",
            Self::OneGib => "hugetlb.1GB",
        }
    }
}

impl fmt::Display for HugePageSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TwoMib => "2 MiB",
            Self::OneGib => "1 GiB",
        })
    }
}

/// How many pages of a size the host has at a moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HugePagePool {
    /// Pages that nobody uses.
    pub free: u64,
    /// How many of the free ones are promised to somebody.
    pub reserved: u64,
    /// How many the kernel may add if it finds memory for them.
    pub can_add: u64,
    /// How many of all pages the kernel has added. It takes them away when nobody uses them any more.
    pub added: u64,
}

impl HugePagePool {
    /// How many pages somebody could get, if the kernel finds memory for all that it may add.
    pub(crate) fn available(self) -> u64 {
        self.unused().saturating_add(self.can_add)
    }

    /// The free ones that nobody was promised.
    fn unused(self) -> u64 {
        self.free.saturating_sub(self.reserved)
    }

    /// How many bytes somebody could get in these pages, if the host has this much memory for those that
    /// the kernel may add. `memory` is only called if there can be such pages.
    pub(crate) fn available_with(
        self,
        page: HugePageSize,
        memory: impl FnOnce() -> io::Result<u64>,
    ) -> io::Result<u64> {
        if self.can_add == 0 {
            return Ok(self.unused().saturating_mul(page.bytes()));
        }
        let most = self.can_add.saturating_mul(page.bytes());
        let unused = self.unused().saturating_mul(page.bytes());
        Ok(unused.saturating_add(memory()?.min(most)))
    }

    /// How many pages have to be added for somebody who wants this many.
    pub(super) fn missing(self, needed: u64) -> u64 {
        needed.saturating_sub(self.unused())
    }
}

/// The files with the numbers of [`HugePagePool`].
#[derive(Debug)]
pub(crate) struct PoolFiles {
    pub(crate) page: HugePageSize,
    /// In the order of [`Self::NAMES`].
    pub(crate) files: [HostFile; 4],
}

impl PoolFiles {
    const NAMES: [&str; 4] = [
        "free_hugepages",
        "resv_hugepages",
        "nr_overcommit_hugepages",
        "surplus_hugepages",
    ];

    pub(crate) fn open(page: HugePageSize) -> Self {
        let open = |name| HostFile::open(&format!("{}/{name}", page.directory()));
        Self {
            page,
            files: Self::NAMES.map(open),
        }
    }

    /// The numbers of this moment. They are read one after the other, so they may not fit to each
    /// other if somebody else gets or returns pages.
    pub(crate) fn read(&self) -> io::Result<HugePagePool> {
        let mut numbers = [0; 4];
        for (number, file) in numbers.iter_mut().zip(&self.files) {
            let text = file.read()?;
            *number = text.trim().parse::<u64>().map_err(io::Error::other)?;
        }
        let [free, reserved, most_added, added] = numbers;
        Ok(HugePagePool {
            free,
            reserved,
            can_add: most_added.saturating_sub(added),
            added,
        })
    }
}

/// Why the RAM is not in pages that the host has reserved.
#[derive(Debug)]
#[non_exhaustive]
pub enum HugePageError {
    /// The RAM does not consist of whole pages.
    Size {
        /// Bytes of RAM.
        ram: u64,
        /// The size of the pages.
        page: HugePageSize,
    },
    /// The host does not have pages of this size.
    Unsupported {
        /// The size of the pages.
        page: HugePageSize,
        /// The error of the kernel.
        error: io::Error,
    },
    /// The host has too few pages, even if the kernel adds all that it may. The kernel was not asked,
    /// because it would first take the memory of the host for those.
    TooFewPages {
        /// The size of the pages.
        page: HugePageSize,
        /// How many pages the RAM needs.
        needed: u64,
        /// What the host has.
        pool: HugePagePool,
        /// How long a reset has waited for the memory of the last VM.
        waited: Duration,
    },
    /// The host would have to add pages, and has too little memory for them. The kernel was not
    /// asked, because it would end processes until there is enough, and these can be other VMs.
    TooLittleMemory {
        /// The size of the pages.
        page: HugePageSize,
        /// How many pages the RAM needs.
        needed: u64,
        /// What the host has.
        pool: HugePagePool,
        /// Bytes of memory that the host has available for more pages.
        available: u64,
        /// How long a reset has waited for the memory of the last VM.
        waited: Duration,
    },
    /// The host did not reserve the pages. Nothing was allocated.
    NotReserved {
        /// The size of the pages.
        page: HugePageSize,
        /// How many pages the RAM needs.
        needed: u64,
        /// What the host had after the failure. `None` if that is unknown.
        pool: Option<HugePagePool>,
        /// How long a reset has waited for the memory of the last VM.
        waited: Duration,
        /// The error of the kernel.
        error: io::Error,
    },
    /// The pages were reserved, but the host did not give all of them.
    NotAllocated {
        /// The size of the pages.
        page: HugePageSize,
        /// The error of the kernel.
        error: io::Error,
    },
}

/// The multiples of `page` below and above `size`. The first can be 0.
pub fn multiples_around(size: u64, page: HugePageSize) -> (u64, Option<u64>) {
    let below = size - size % page.bytes();
    (below, below.checked_add(page.bytes()))
}

impl fmt::Display for HugePageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Size { ram, page } => {
                write!(
                    f,
                    "{} KiB of guest RAM are not a multiple of {page}, the size of the pages; ",
                    ram >> 10
                )?;
                match multiples_around(*ram, *page) {
                    (below @ 1.., Some(above)) => {
                        write!(f, "{} or {} MiB are", below >> 20, above >> 20)
                    }
                    (_, above) => write!(f, "{} MiB are", above.unwrap_or(page.bytes()) >> 20),
                }
            }
            Self::Unsupported { page, error } => {
                write!(f, "the host has no reserved pages of {page}: {error}")
            }
            Self::TooFewPages {
                page,
                needed,
                pool,
                waited,
            } => write!(
                f,
                "the guest RAM needs {needed} pages of {page}, but the host has only {} free ones that \
                 are not promised to others, and may add only {}{}",
                pool.unused(),
                pool.can_add,
                Waited(*waited)
            ),
            Self::TooLittleMemory {
                page,
                needed,
                pool,
                available,
                waited,
            } => write!(
                f,
                "the guest RAM needs {needed} pages of {page}, but the host has only {} free ones that \
                 are not promised to others. It may add more, but {} MiB are necessary for that, and \
                 only {} MiB of memory are available{}",
                pool.unused(),
                pool.missing(*needed).saturating_mul(page.bytes()) >> 20,
                available >> 20,
                Waited(*waited)
            ),
            Self::NotReserved {
                page,
                needed,
                pool,
                waited,
                error,
            } => {
                write!(
                    f,
                    "the host did not reserve {needed} pages of {page} for the guest RAM: {error}{}",
                    Waited(*waited)
                )?;
                let Some(pool) = pool else {
                    return write!(f, "; {} does not tell how many it has", page.directory());
                };
                let HugePagePool {
                    free,
                    reserved,
                    can_add,
                    added: _,
                } = pool;
                write!(
                    f,
                    "; it has {free} free ones now, of which {reserved} are promised to others"
                )?;
                if *can_add > 0 {
                    write!(f, ", and may add {can_add} if it has the memory")?;
                }
                if pool.available() >= *needed {
                    write!(
                        f,
                        ". This looks like enough, so possible reasons are the limit {}.rsvd.max of \
                         the cgroup, a NUMA policy or cpuset that does not allow the nodes with free \
                         pages, a limit for the addresses of the process (ulimit -v), or that the \
                         numbers have just changed",
                        page.limit()
                    )?;
                    if *can_add > 0 {
                        write!(f, ", or too little free memory for more pages")?;
                    }
                }
                Ok(())
            }
            Self::NotAllocated { page, error } => write!(
                f,
                "the host has reserved the pages of {page} for the guest RAM, but did not give all \
                 of them: {error}. Possible reasons are the limits {}.max and memory.max of the \
                 cgroup, or a NUMA policy or cpuset that does not allow the nodes with free pages",
                page.limit()
            ),
        }
    }
}

/// The part of an error about a wait, if that was long enough to notice.
struct Waited(Duration);

impl fmt::Display for Waited {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0.as_secs() {
            0 => Ok(()),
            seconds => write!(
                f,
                " (after {seconds} s of waiting for the memory of the last VM)"
            ),
        }
    }
}

impl std::error::Error for HugePageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Size { .. } | Self::TooFewPages { .. } | Self::TooLittleMemory { .. } => None,
            Self::Unsupported { error, .. }
            | Self::NotReserved { error, .. }
            | Self::NotAllocated { error, .. } => Some(error),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
