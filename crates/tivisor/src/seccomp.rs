//! Threads that may only make a few system calls (D-35).
//!
//! The threads that work on the requests of the guest need few of them. If the guest finds a
//! bug that lets it take over such a thread, this keeps it from most of the kernel. It is not a
//! border, because the thread shares the memory of the whole process.
//!
//! A call that is not allowed ends the process with the signal `SIGSYS`. The kernel then writes
//! the name of the thread and the number of the call to its audit log.

use std::io;
use std::os::fd::RawFd;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

/// A condition for an argument of a call.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Argument {
    /// The argument with this index has this value. Only for arguments that are an `int` for the
    /// kernel, such as a descriptor or the number of an `ioctl`. It ignores their upper 32 bits,
    /// and so does this.
    Is(usize, u32),
    /// The argument with this index has none of these bits, and none of the upper 32 bits. For
    /// flags that are a `long` for the kernel.
    LongWithout(usize, u32),
    /// The argument with this index has this value, with all of its 64 bits. For lengths and
    /// other numbers that are a `long` for the kernel.
    LongIs(usize, u32),
}

/// A test of 32 bits of an argument.
#[derive(Debug, Clone, Copy)]
enum Test {
    Equal(u32),
    NoneOf(u32),
}

impl Argument {
    /// The tests, each with the position of the bits in the arguments.
    fn tests(self) -> Vec<(u32, Test)> {
        // The lower half comes first.
        match self {
            Self::Is(index, value) => vec![(8 * index as u32, Test::Equal(value))],
            Self::LongWithout(index, bits) => vec![
                (8 * index as u32, Test::NoneOf(bits)),
                (8 * index as u32 + 4, Test::Equal(0)),
            ],
            Self::LongIs(index, value) => vec![
                (8 * index as u32, Test::Equal(value)),
                (8 * index as u32 + 4, Test::Equal(0)),
            ],
        }
    }
}

#[derive(Debug, Clone)]
struct Rule {
    call: libc::c_long,
    /// All of them have to be true. Otherwise the next rules are tried.
    conditions: Vec<Argument>,
    /// What the kernel does then.
    action: u32,
}

/// The system calls that a thread may make.
#[derive(Debug, Clone)]
pub(crate) struct Allowed(Vec<Rule>);

/// Calls that a thread needs whatever it does.
const ALWAYS: [libc::c_long; 21] = [
    // Locks, and waiting for other threads.
    libc::SYS_futex,
    libc::SYS_sched_yield,
    libc::SYS_clock_nanosleep,
    // Without a time source that can be read directly.
    libc::SYS_clock_gettime,
    // The end of the last user of a file or of the RAM can be here.
    libc::SYS_close,
    libc::SYS_munmap,
    // The allocator, which also asks for the number of CPUs.
    libc::SYS_brk,
    libc::SYS_madvise,
    libc::SYS_mremap,
    libc::SYS_sched_getaffinity,
    // Random numbers for the guest and for hash maps.
    libc::SYS_getrandom,
    // Signals of the process can arrive on any thread. An overflow of the stack is one too.
    libc::SYS_rt_sigreturn,
    libc::SYS_restart_syscall,
    libc::SYS_rt_sigaction,
    libc::SYS_rt_sigprocmask,
    // The end of a thread.
    libc::SYS_sigaltstack,
    libc::SYS_rseq,
    libc::SYS_set_robust_list,
    libc::SYS_exit,
    // Together with `tgkill` below, the end of the process by an abort.
    libc::SYS_getpid,
    libc::SYS_gettid,
];

/// The length of a read or write of an eventfd.
pub(crate) const SIGNAL_LEN: u32 = 8;

/// The standard library tries these to find the names of functions for a backtrace. They fail,
/// which only makes the backtrace worse. Ending the process would turn the failure of one
/// device into the end of the VM.
const REFUSED: [libc::c_long; 4] = [
    libc::SYS_openat,
    libc::SYS_getcwd,
    libc::SYS_readlink,
    libc::SYS_statx,
];

impl Allowed {
    /// What all threads need.
    pub(crate) fn common() -> Self {
        let mut allowed = Self(Vec::new());
        for call in ALWAYS {
            allowed.add(call, []);
        }
        // Signals to other threads (eventfd). A list of the descriptors would have to exist before
        // the thread, but some of them come later. Data of the guest is longer.
        allowed.add(libc::SYS_write, [Argument::LongIs(2, SIGNAL_LEN)]);
        // The messages of the standard library about panics.
        let stderr = Argument::Is(0, libc::STDERR_FILENO as u32);
        allowed.add(libc::SYS_write, [stderr]);
        // Those of the C library, for example if it finds a broken heap.
        allowed.add(libc::SYS_writev, [stderr]);
        // The allocator names its memory if the user asks for that
        // (`glibc.mem.decorate_maps`).
        let name = [
            Argument::Is(0, libc::PR_SET_VMA as u32),
            Argument::LongIs(1, libc::PR_SET_VMA_ANON_NAME as u32),
        ];
        allowed.add(libc::SYS_prctl, name);
        // Memory must not become executable.
        let not_executable = Argument::LongWithout(2, libc::PROT_EXEC as u32);
        // Nor show a file, which the thread could then read or change without a call. The C
        // library may extend the -1 for no file to 64 bits or not, and this accepts both.
        let no_file = Argument::Is(4, -1_i32 as u32);
        allowed.add(libc::SYS_mmap, [not_executable, no_file]);
        allowed.add(libc::SYS_mprotect, [not_executable]);
        let this_process = Argument::Is(0, std::process::id());
        let abort = Argument::Is(2, libc::SIGABRT as u32);
        allowed.add(libc::SYS_tgkill, [this_process, abort]);
        // Builds with more checks do this before they close a descriptor.
        allowed.add(libc::SYS_fcntl, [Argument::Is(1, libc::F_GETFD as u32)]);
        for call in REFUSED {
            allowed.0.push(Rule {
                call,
                conditions: Vec::new(),
                action: libc::SECCOMP_RET_ERRNO | libc::EACCES as u32,
            });
        }
        allowed
    }

    /// Also allows this call if all conditions are true.
    pub(crate) fn add<const N: usize>(&mut self, call: libc::c_long, conditions: [Argument; N]) {
        self.0.push(Rule {
            call,
            conditions: conditions.into(),
            action: libc::SECCOMP_RET_ALLOW,
        });
    }

    /// Also allows this call for one file.
    pub(crate) fn add_for_file(&mut self, call: libc::c_long, file: RawFd) {
        self.add(call, [Argument::Is(0, file as u32)]);
    }

    /// The same as a program for the kernel.
    fn program(&self) -> Vec<libc::sock_filter> {
        const LOAD: u32 = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
        const EQUAL: u32 = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
        const ANY_BIT: u32 = libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K;
        const RETURN: u32 = libc::BPF_RET | libc::BPF_K;
        /// `AUDIT_ARCH_X86_64` in `linux/audit.h`: 64 bits, little endian, and the number of
        /// the architecture in ELF files.
        const ARCH: u32 = 0xc000_0000 | libc::EM_X86_64 as u32;

        let statement = |code: u32, k: u32| libc::sock_filter {
            code: code as u16,
            jt: 0,
            jf: 0,
            k,
        };
        let jump = |code: u32, k: u32, jt: usize, jf: usize| libc::sock_filter {
            code: code as u16,
            // A rule has at most a few tests.
            jt: jt as u8,
            jf: jf as u8,
            k,
        };
        let number = std::mem::offset_of!(libc::seccomp_data, nr) as u32;
        let arch = std::mem::offset_of!(libc::seccomp_data, arch) as u32;
        let arguments = std::mem::offset_of!(libc::seccomp_data, args) as u32;
        let kill = statement(RETURN, libc::SECCOMP_RET_KILL_PROCESS);

        // The numbers mean something else for programs with 32 bits. Those of the x32 ABI have
        // an additional bit, so no rule fits.
        let mut program = vec![
            statement(LOAD, arch),
            jump(EQUAL, ARCH, 1, 0),
            kill,
            statement(LOAD, number),
        ];
        for rule in &self.0 {
            // Two instructions for each test, the action, and the number again for the next
            // rule. Without tests, the number is still there.
            let tests = rule
                .conditions
                .iter()
                .flat_map(|condition| condition.tests());
            let tests: Vec<_> = tests.collect();
            let count = tests.len();
            let reload = usize::from(count != 0);
            program.push(jump(EQUAL, rule.call as u32, 0, 2 * count + 1 + reload));
            for (i, &(offset, test)) in tests.iter().enumerate() {
                program.push(statement(LOAD, arguments + offset));
                let failed = 2 * (count - i - 1) + 1;
                program.push(match test {
                    Test::Equal(value) => jump(EQUAL, value, 0, failed),
                    Test::NoneOf(bits) => jump(ANY_BIT, bits, failed, 0),
                });
            }
            program.push(statement(RETURN, rule.action));
            if count != 0 {
                program.push(statement(LOAD, number));
            }
        }
        program.push(kill);
        program
    }

    /// Restricts the calling thread, and all that it creates. This cannot be undone.
    fn apply(&self) -> io::Result<()> {
        let check = |result: libc::c_long| match result {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        };
        let mut program = self.program();
        let program = libc::sock_fprog {
            len: program.len() as u16,
            filter: program.as_mut_ptr(),
        };
        let [on, unused] = [1, 0] as [libc::c_ulong; 2];
        // Without it, only root can use a filter. It affects only this thread.
        // SAFETY: the call has no memory operand.
        let result = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, on, unused, unused, unused) };
        check(result.into())?;
        // SAFETY: the kernel only reads the program, which has the given length.
        check(unsafe {
            libc::syscall(
                libc::SYS_seccomp,
                libc::SECCOMP_SET_MODE_FILTER,
                unused,
                &program,
            )
        })
    }
}

/// Starts a thread that can only make these system calls. Returns an error if the host does not
/// support that.
pub(crate) fn spawn(
    name: &str,
    allowed: Allowed,
    run: impl FnOnce() + Send + 'static,
) -> io::Result<JoinHandle<()>> {
    let (sender, result) = mpsc::channel();
    let thread = thread::Builder::new().name(name.into()).spawn(move || {
        let applied = allowed.apply();
        let is_applied = applied.is_ok();
        let _ = sender.send(applied);
        drop((sender, allowed));
        if is_applied {
            run();
        }
    })?;
    match result.recv() {
        Ok(Ok(())) => Ok(thread),
        Ok(Err(e)) => Err(io::Error::new(
            e.kind(),
            format!("cannot restrict the system calls of a thread (seccomp): {e}"),
        )),
        Err(_) => Err(io::Error::other("a thread ended at its start")),
    }
}

#[cfg(test)]
mod tests;
