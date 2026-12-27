//! What the whole process of `tivisor run` gives up before it handles anything of a guest (D-41,
//! D-43).
//!
//! This is for the command `tivisor`. It is not a part of the interface for other programs and can
//! change at any time.
//!
//! The threads share their memory. A guest that takes over one of them can therefore let the
//! others make every call that is in their lists. So the border is what no thread can do: open or
//! create a file, a process or a socket. The only exception is the ownership record, if there is one.
//!
//! Most of these restrictions are only for one thread and those that it creates. The main thread
//! needs files until all of them are open, but some threads must exist before that. So each of
//! those restricts itself at its start, for which [`Isolation::begin`] is enough. Then the main
//! thread calls [`Isolation::restrict`].
//!
//! - [`landlock`]: which files can be opened or removed

mod landlock;
#[cfg(test)]
pub(crate) mod tests;

use std::cell::{Cell, RefCell};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::sync::Arc;

use crate::api::SocketFile;
use crate::host::{CheckItem, Host};
use crate::ownership::FileStore;
use crate::seccomp::{self, Allowed, Argument};
use landlock::Ruleset;

/// What a VM uses, and what the process therefore has to be able to do.
#[derive(Debug, Default)]
pub struct Uses<'a> {
    /// The management API.
    pub api: bool,
    /// The file of its socket, if it is removed at the end.
    pub socket: Option<&'a SocketFile>,
    /// At least one disk.
    pub disks: bool,
    /// At least one network interface.
    pub nics: bool,
    /// The VM comes from saved data.
    pub restore: bool,
    /// The ownership record, which the main thread reads and replaces while the VM exists. This needs
    /// a host that can restrict the files: see [`Isolation::landlock_error`].
    pub ownership: Option<&'a FileStore>,
}

/// For which parts of a VM the process needs further system calls.
#[derive(Debug, Clone, Copy, Default)]
struct Parts {
    disks: bool,
    nics: bool,
    restore: bool,
    api: bool,
    /// Whether the file of the socket is removed at the end.
    remove_socket: bool,
    /// The directory of the ownership record.
    ownership: Option<RawFd>,
}

/// What is the same for all threads.
#[derive(Debug)]
pub(crate) struct Restrictions {
    /// Every call that any thread makes.
    calls: Allowed,
    /// Or why the host does not support it.
    files: io::Result<Ruleset>,
}

impl Restrictions {
    fn new(mut parts: Parts, files: io::Result<Ruleset>) -> Self {
        // Without the rules for the files, nothing limits which ones are removed.
        parts.remove_socket &= files.is_ok();
        // The same for which ones are opened and replaced.
        parts.ownership = parts.ownership.filter(|_| files.is_ok());
        let calls = calls_of_the_process(parts);
        Self { calls, files }
    }

    /// Restricts this thread and those that it creates. This cannot be undone.
    fn apply(&self) -> io::Result<()> {
        drop_capabilities()?;
        self.apply_without_capabilities()
    }

    /// As [`Self::apply`], if the capabilities are already gone.
    fn apply_without_capabilities(&self) -> io::Result<()> {
        seccomp::no_new_privileges()
            .map_err(failed("give up the possibility of new privileges"))?;
        if let Ok(files) = &self.files {
            files
                .apply()
                .map_err(failed("restrict the files (Landlock)"))?;
        }
        // The last one, because it forbids the calls for the others.
        self.calls.apply()
    }
}

fn failed(what: &'static str) -> impl FnOnce(io::Error) -> io::Error {
    move |e| io::Error::new(e.kind(), format!("cannot {what}: {e}"))
}

fn check(result: libc::c_long) -> io::Result<()> {
    match result {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Gives up the privileges of root, for this thread and those that it creates. What root owns
/// stays accessible.
fn drop_capabilities() -> io::Result<()> {
    /// `_LINUX_CAPABILITY_VERSION_3` in `linux/capability.h`, and the calling thread.
    const HEADER: [u32; 2] = [0x2008_0522, 0];
    /// Two times the effective, the permitted and the inheritable ones.
    const NONE: [u32; 6] = [0; 6];
    // SAFETY: the kernel only reads the two structures, which have these sizes.
    check(unsafe { libc::syscall(libc::SYS_capset, &HEADER, &NONE) })
        .map_err(failed("give up the capabilities"))
}

/// Keeps other processes of the same user from reading the memory of this one, and from using its files
/// through `/proc`. The kernel does not write the memory to a file either.
///
/// Only root, or a process with `CAP_SYS_PTRACE`, can still do that. It counts from this call until the
/// next `exec`. What another process has opened before stays open.
pub fn protect_memory() -> io::Result<()> {
    let [off, unused]: [libc::c_ulong; 2] = [0; 2];
    // SAFETY: the call has no memory operand.
    let result = unsafe { libc::prctl(libc::PR_SET_DUMPABLE, off, unused, unused, unused) };
    check(result.into()).map_err(failed("protect the memory of the process"))
}

/// What a new thread does before anything else, besides its own list.
#[derive(Debug, Clone, Default)]
pub(crate) enum NewThread {
    /// Nothing. The process is not `tivisor run`, or the thread that creates it has not begun.
    #[default]
    OnlyOwnList,
    /// The user does not want the isolation. Some threads still get their lists.
    OnlyNecessaryList,
    /// Everything, because the thread that creates it is not restricted yet.
    Everything(Arc<Restrictions>),
    /// Nothing, because it gets the restrictions from the thread that creates it.
    Inherits(Arc<Restrictions>),
}

thread_local! {
    /// For the threads that this one creates.
    static NEW_THREADS: RefCell<NewThread> = const { RefCell::new(NewThread::OnlyOwnList) };
}

/// For a thread that this one creates.
pub(crate) fn for_new_thread(name: &str, allowed: &Allowed) -> NewThread {
    let new = NEW_THREADS.with_borrow(NewThread::clone);
    if let NewThread::Everything(all) | NewThread::Inherits(all) = &new {
        // The kernel uses the strictest list, so the thread could not make these calls.
        if cfg!(debug_assertions) {
            let missing = all.calls.missing(allowed);
            assert!(
                missing.is_empty(),
                "the list of the process does not have these calls of the thread {name}: \
                 {missing:?}"
            );
        }
    }
    new
}

impl NewThread {
    pub(crate) fn apply(&self, own: &Allowed) -> io::Result<()> {
        match self {
            Self::OnlyNecessaryList if own.is_optional() => return Ok(()),
            Self::Everything(all) => all.apply()?,
            _ => {}
        }
        own.apply()
    }
}

/// What the process has given up, for the operator. The default is the one before the VM exists.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IsolationStatus {
    pub system_calls: SystemCalls,
    pub files: Files,
}

/// Which threads can only make the system calls in a list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SystemCalls {
    /// The main thread still opens files. All others are restricted.
    #[default]
    Pending,
    /// All.
    Restricted,
    /// Only those that handle data of the guest or of a client, because the user wants that.
    SomeThreads,
}

/// Whether Landlock restricts the files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Files {
    /// The main thread still opens files.
    #[default]
    Pending,
    /// It does.
    Restricted,
    /// The host does not support it, for this reason.
    Unsupported(String),
    /// The user does not want it.
    Off,
}

impl IsolationStatus {
    /// Whether the user wants the isolation.
    pub fn is_enabled(&self) -> bool {
        self.system_calls != SystemCalls::SomeThreads
    }
}

/// The restrictions of the whole process.
#[derive(Debug)]
pub struct Isolation {
    /// Or nothing, because the user does not want them.
    restrictions: Option<Arc<Restrictions>>,
    /// Whether they apply to the main thread already.
    is_complete: Cell<bool>,
}

impl Isolation {
    /// From now on, every thread that this one creates restricts itself at its start, or inherits
    /// that after [`Self::restrict`].
    pub fn begin(uses: &Uses<'_>) -> io::Result<Self> {
        let files = match landlock::version() {
            Ok(_) => Ok(allowed_files(uses)?),
            Err(e) => Err(e),
        };
        let parts = Parts {
            disks: uses.disks,
            nics: uses.nics,
            restore: uses.restore,
            api: uses.api || uses.socket.is_some(),
            remove_socket: uses.socket.is_some(),
            ownership: uses.ownership.map(|store| store.directory().as_raw_fd()),
        };
        let restrictions = Arc::new(Restrictions::new(parts, files));
        NEW_THREADS.set(NewThread::Everything(Arc::clone(&restrictions)));
        Ok(Self {
            restrictions: Some(restrictions),
            is_complete: Cell::new(false),
        })
    }

    /// As [`Self::begin`], but only threads that handle data of the guest or of a client are
    /// restricted.
    pub fn off() -> Self {
        NEW_THREADS.set(NewThread::OnlyNecessaryList);
        Self {
            restrictions: None,
            is_complete: Cell::new(false),
        }
    }

    /// Why the files are not restricted (Landlock), if the host does not support that.
    pub fn landlock_error(&self) -> Option<&io::Error> {
        self.restrictions.as_ref()?.files.as_ref().err()
    }

    /// What applies now.
    pub fn status(&self) -> IsolationStatus {
        if self.restrictions.is_none() {
            return IsolationStatus {
                system_calls: SystemCalls::SomeThreads,
                files: Files::Off,
            };
        }
        let (system_calls, files) = match self.is_complete.get() {
            true => (SystemCalls::Restricted, Files::Restricted),
            false => (SystemCalls::Pending, Files::Pending),
        };
        let error = self.landlock_error();
        IsolationStatus {
            system_calls,
            files: error.map_or(files, |e| Files::Unsupported(e.to_string())),
        }
    }

    /// Whether threads with [`SocketFile::allow_remove`] can remove the socket at the end.
    ///
    /// Not if nothing would keep them from removing other files.
    pub fn can_remove_socket(&self) -> bool {
        self.landlock_error().is_none()
    }

    /// The same for the main thread. As long as it is not restricted, it always can.
    pub fn main_can_remove_socket(&self) -> bool {
        !self.is_complete.get() || self.can_remove_socket()
    }

    /// Restricts this thread, and with it all that it creates. After this, nothing in the process
    /// can open a file, except for those of [`Uses::ownership`]. All threads that exist already must have been created after
    /// [`Self::begin`], and must be restricted.
    ///
    /// `host` gets the file about the pages of this process. The order matters: with the
    /// capabilities of root, the file would also tell the addresses in the memory of the host. After
    /// the protection of the memory, a normal user could not open it.
    pub fn restrict(&self, host: &mut Host) -> io::Result<()> {
        let Some(restrictions) = &self.restrictions else {
            return Ok(());
        };
        drop_capabilities()?;
        host.open_page_map();
        protect_memory()?;
        restrictions.apply_without_capabilities()?;
        self.is_complete.set(true);
        NEW_THREADS.set(NewThread::Inherits(Arc::clone(restrictions)));
        Ok(())
    }
}

/// The rules for a host that supports them. An error is therefore not a reason to go on without.
fn allowed_files(uses: &Uses<'_>) -> io::Result<Ruleset> {
    let mut files =
        Ruleset::new().map_err(failed("prepare the restriction of the files (Landlock)"))?;
    if let Some(socket) = uses.socket {
        let directory = socket.directory();
        let result = directory.and_then(|directory| files.allow_remove(&directory));
        result.map_err(failed("find the directory of the socket"))?;
    }
    if let Some(store) = uses.ownership {
        let result = files.allow_replace(store.directory());
        result.map_err(failed("allow the directory of the ownership record"))?;
    }
    Ok(files)
}

/// Which of the restrictions the host supports.
pub(crate) fn check_host() -> [CheckItem; 2] {
    let seccomp = seccomp::check();
    let landlock = landlock::version();
    [
        CheckItem {
            name: "seccomp filters",
            spec: "D-41, D-43",
            purpose: "limit the system calls",
            ok: seccomp.is_ok(),
            found: seccomp.map_or_else(|e| e.to_string(), |()| "supported".into()),
            required: true,
        },
        CheckItem {
            name: "Landlock",
            spec: "D-41",
            purpose: "second protection of files",
            ok: landlock.is_ok(),
            found: landlock.map_or_else(|e| e.to_string(), |version| format!("ABI {version}")),
            required: false,
        },
    ]
}

/// The operations of `ioctl`, with the names from `linux/kvm.h` and the other headers.
///
/// The descriptors do not matter, because those of a VM change with each reset.
const OPERATIONS: [u32; 38] = [
    // Every start of a VM, on the main thread.
    0xae01,      // KVM_CREATE_VM
    0xc004_ae02, // KVM_GET_MSR_INDEX_LIST
    0xae03,      // KVM_CHECK_EXTENSION, also vcpu-N
    0xae04,      // KVM_GET_VCPU_MMAP_SIZE
    0xc008_ae05, // KVM_GET_SUPPORTED_CPUID
    0xc004_ae0a, // KVM_GET_MSR_FEATURE_INDEX_LIST
    0xae41,      // KVM_CREATE_VCPU
    0x4020_ae46, // KVM_SET_USER_MEMORY_REGION
    0xae47,      // KVM_SET_TSS_ADDR
    0x4008_ae48, // KVM_SET_IDENTITY_MAP_ADDR
    0x4040_ae79, // KVM_IOEVENTFD, also when the guest moves a device
    0x4030_ae7b, // KVM_SET_CLOCK
    0x8030_ae7c, // KVM_GET_CLOCK
    0x4090_ae82, // KVM_SET_REGS
    0x4138_ae84, // KVM_SET_SREGS
    0x4008_ae89, // KVM_SET_MSRS
    0x41a0_ae8d, // KVM_SET_FPU
    0x4400_ae8f, // KVM_SET_LAPIC
    0x4008_ae90, // KVM_SET_CPUID2
    0xc008_ae91, // KVM_GET_CPUID2
    0xaea3,      // KVM_GET_TSC_KHZ
    0x4068_aea3, // KVM_ENABLE_CAP
    0x4018_aee1, // KVM_SET_DEVICE_ATTR
    0xc060_6610, // PAGEMAP_SCAN
    // vcpu-N, and some of them the main thread too.
    0x8090_ae81, // KVM_GET_REGS
    0x8138_ae83, // KVM_GET_SREGS
    0xc008_ae88, // KVM_GET_MSRS
    0x8400_ae8e, // KVM_GET_LAPIC
    0x8004_ae98, // KVM_GET_MP_STATE
    0x8040_ae9f, // KVM_GET_VCPU_EVENTS
    0x8080_aea1, // KVM_GET_DEBUGREGS
    0x8188_aea6, // KVM_GET_XCRS
    0xaead,      // KVM_KVMCLOCK_CTRL
    0xc080_aebe, // KVM_GET_NESTED_STATE
    0x8140_aecc, // KVM_GET_SREGS2
    0x9000_aecf, // KVM_GET_XSAVE2
    0x4018_aee2, // KVM_GET_DEVICE_ATTR
    0x4008_ae6a, // KVM_SET_GSI_ROUTING, by every thread that sends interrupts
];

/// What only a restore needs, on the main thread. A guest that has taken over the process could
/// change the state of its own vCPUs with these. Other processes do not have them, only because they
/// never need them.
const RESTORE_OPERATIONS: [u32; 7] = [
    0x4004_ae99, // KVM_SET_MP_STATE
    0x4040_aea0, // KVM_SET_VCPU_EVENTS
    0xaea2,      // KVM_SET_TSC_KHZ, also after a reset
    0x4080_aea2, // KVM_SET_DEBUGREGS
    0x5000_aea5, // KVM_SET_XSAVE
    0x4188_aea7, // KVM_SET_XCRS
    0x4140_aecd, // KVM_SET_SREGS2
];

/// What all threads together may do after the start. No thread can do anything else, whatever its
/// own list says.
///
/// This is one list and not the sum of the others, so that it shows at a glance what a guest can do
/// that has taken over the process. [`for_new_thread`] checks that nothing is missing.
///
/// Descriptors are not compared. Whoever controls the process has all of them, and most change
/// with each reset.
fn calls_of_the_process(parts: Parts) -> Allowed {
    /// What the C library gives to `clone` for a thread. The first ones are necessary, the others
    /// depend on the version. Without these, there are no namespaces and no processes.
    const THREAD: u32 = (libc::CLONE_VM
        | libc::CLONE_FS
        | libc::CLONE_FILES
        | libc::CLONE_SIGHAND
        | libc::CLONE_THREAD
        | libc::CLONE_SYSVSEM
        | libc::CLONE_SETTLS
        | libc::CLONE_PARENT_SETTID
        | libc::CLONE_CHILD_CLEARTID
        | libc::CLONE_CHILD_SETTID
        | libc::CLONE_DETACHED) as u32;

    let mut allowed = Allowed::common();
    // New threads, which then restrict themselves further. The kernel refuses `CLONE_THREAD`
    // without the other flags that a thread needs.
    allowed.add(
        libc::SYS_clone,
        [
            Argument::HasOneOf(0, libc::CLONE_THREAD as u32),
            Argument::LongWithout(0, !THREAD),
        ],
    );
    // Its flags are in the memory, where nothing can check them. The C library then uses `clone`.
    allowed.refuse(libc::SYS_clone3, libc::ENOSYS);
    let name = Argument::Is(0, libc::PR_SET_NAME as u32);
    allowed.add(libc::SYS_prctl, [name]);
    let no_new_privileges = Argument::Is(0, libc::PR_SET_NO_NEW_PRIVS as u32);
    allowed.add(libc::SYS_prctl, [no_new_privileges]);
    let filter = [
        Argument::Is(0, libc::SECCOMP_SET_MODE_FILTER),
        Argument::Is(1, 0),
    ];
    allowed.add(libc::SYS_seccomp, filter);
    allowed.add_stops();

    // The RAM, and the memory that KVM shares for each vCPU.
    allowed.add(libc::SYS_memfd_create, []);
    allowed.add(libc::SYS_ftruncate, []);
    allowed.add(libc::SYS_fcntl, [Argument::Is(1, libc::F_ADD_SEALS as u32)]);
    let not_executable = Argument::LongWithout(2, libc::PROT_EXEC as u32);
    allowed.add(libc::SYS_mmap, [not_executable]);
    // The files of the host that were opened before.
    allowed.add(libc::SYS_pread64, []);

    // Signals between the threads.
    allowed.add(libc::SYS_eventfd2, []);
    allowed.add(libc::SYS_epoll_create1, []);
    allowed.add(libc::SYS_epoll_ctl, []);
    allowed.add(libc::SYS_epoll_wait, []);
    let len = Argument::LongIs(2, seccomp::SIGNAL_LEN);
    allowed.add(libc::SYS_read, [len]);
    // The output, and the signals of the process.
    allowed.add(libc::SYS_write, []);
    let forever = Argument::Is(2, -1_i32 as u32);
    allowed.add(libc::SYS_poll, [Argument::Is(1, 1), forever]);
    allowed.add(libc::SYS_rt_sigtimedwait, []);
    allowed.add(libc::SYS_exit_group, []);

    if parts.disks {
        for call in [
            libc::SYS_preadv2,
            libc::SYS_pwritev2,
            libc::SYS_fdatasync,
            libc::SYS_fallocate,
        ] {
            allowed.add(call, []);
        }
        allowed.add_operation(0x1277); // BLKDISCARD
    }
    if parts.nics {
        allowed.add(libc::SYS_readv, []);
        allowed.add(libc::SYS_writev, []);
        allowed.add_operation(libc::TUNSETOFFLOAD);
        if parts.restore {
            // The main thread only checks the tap, which must not change then. A start sets the
            // length of the header before the restrictions, but here the device does it later.
            allowed.add_operation(libc::TUNGETIFF);
            allowed.add_operation(libc::TUNSETVNETHDRSZ);
        }
    }
    if parts.restore {
        // The file with the RAM, and the file behind the RAM.
        for call in [libc::SYS_fstat, libc::SYS_lseek, libc::SYS_preadv] {
            allowed.add(call, []);
        }
        for operation in RESTORE_OPERATIONS {
            allowed.add_operation(operation as libc::Ioctl);
        }
    }
    if parts.api {
        crate::api::add_calls(&mut allowed);
        allowed.add_signal(crate::api::END_SIGNAL);
    }
    if parts.remove_socket {
        SocketFile::allow_remove(&mut allowed);
    }
    if let Some(directory) = parts.ownership {
        FileStore::add_calls(directory, &mut allowed);
    }
    for operation in OPERATIONS {
        allowed.add_operation(operation as libc::Ioctl);
    }
    // The last one is the first that the kernel compares.
    for operation in [
        0x4020_aea5, // KVM_SIGNAL_MSI
        0xae80,      // KVM_RUN
    ] {
        allowed.add_frequent_operation(operation);
    }
    allowed
}
