//! A list of the system calls that a thread may make, as a filter for the kernel.
//!
//! A call that is not allowed ends the process with the signal `SIGSYS`. The kernel then writes
//! the name of the thread and the number of the call to its audit log.

use std::io;
use std::os::fd::RawFd;

/// A condition for an argument of a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Argument {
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
    /// The argument with this index has at least one of these bits. The others do not matter.
    HasOneOf(usize, u32),
}

/// A test of 32 bits of an argument.
#[derive(Debug, Clone, Copy)]
enum Test {
    Equal(u32),
    NoneOf(u32),
    OneOf(u32),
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
            Self::HasOneOf(index, bits) => vec![(8 * index as u32, Test::OneOf(bits))],
        }
    }

    /// Whether every argument that fulfils this also fulfils `other`. False if in doubt.
    fn implies(self, other: Self) -> bool {
        match (self, other) {
            (Self::LongIs(i, value), Self::Is(j, wanted)) => i == j && value == wanted,
            _ => self == other,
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

impl Rule {
    /// Whether every call that fits `other` also fits this.
    fn includes(&self, other: &Self) -> bool {
        let is_fulfilled = |wanted: &Argument| other.conditions.iter().any(|c| c.implies(*wanted));
        self.call == other.call && self.conditions.iter().all(is_fulfilled)
    }
}

/// The system calls that a thread may make.
#[derive(Debug, Clone)]
pub struct Allowed {
    rules: Vec<Rule>,
    /// Calls that fail with an error. The kernel looks at these only if none of the others fits,
    /// so that an exception can be added later.
    refused: Vec<Rule>,
}

/// Calls that a thread needs whatever it does, because of the C library and the standard library.
///
/// Every thread of every program gets a call that is here. So what only one program or thread needs
/// belongs into its own list. A test of the crate `tivisor` fails after each change of this part.
const ALWAYS: [libc::c_long; 22] = [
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
    // The standard library waits with it if another thread already ends the process.
    libc::SYS_pause,
    // The start and the end of a thread.
    libc::SYS_sigaltstack,
    libc::SYS_rseq,
    libc::SYS_set_robust_list,
    libc::SYS_exit,
    // Together with `tgkill` below, the end of the process by an abort.
    libc::SYS_getpid,
    libc::SYS_gettid,
];

/// The length of a read or write of an eventfd.
pub const SIGNAL_LEN: u32 = 8;

/// The standard library tries these to find the names of functions for a backtrace. They fail,
/// which only makes the backtrace worse. Ending the process would turn the failure of one
/// device into the end of the VM.
///
/// With more than one arena, the C library also opens a file at times when it returns memory. It
/// goes on without the file. `tivisor run` has one arena, unless the user chooses more.
const REFUSED: [libc::c_long; 4] = [
    libc::SYS_openat,
    libc::SYS_getcwd,
    libc::SYS_readlink,
    libc::SYS_statx,
];

impl Allowed {
    /// What all threads need.
    pub fn common() -> Self {
        let mut allowed = Self {
            rules: Vec::new(),
            refused: Vec::new(),
        };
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
            allowed.refuse(call, libc::EACCES);
        }
        allowed
    }

    /// Lets this call fail with an error, unless it is allowed too.
    ///
    /// # Panics
    ///
    /// If the kernel has no such error. Zero would be a success, and larger numbers would change
    /// what the kernel does.
    pub fn refuse(&mut self, call: libc::c_long, error: libc::c_int) {
        assert!((1..=4095).contains(&error), "{error} is not an error");
        self.refused.push(Rule {
            call,
            conditions: Vec::new(),
            action: libc::SECCOMP_RET_ERRNO | error as u32,
        });
    }

    /// What `other` allows and this does not, for messages. If in doubt, a rule is among them.
    pub fn missing(&self, other: &Self) -> Vec<String> {
        let is_missing = |rule: &&Rule| !self.rules.iter().any(|own| own.includes(rule));
        let missing = other.rules.iter().filter(is_missing);
        let text = |rule: &Rule| format!("{} {:x?}", rule.call, rule.conditions);
        missing.map(text).collect()
    }

    /// Also allows this call if all conditions are true. There can be one for each of the six
    /// arguments. With many more, the jumps in the program would be too long.
    ///
    /// ```
    /// # use tivisor_common::seccomp::{Allowed, Argument};
    /// Allowed::common().add(libc::SYS_ioctl, [Argument::Is(1, 0); 6]);
    /// ```
    /// ```compile_fail
    /// # use tivisor_common::seccomp::{Allowed, Argument};
    /// Allowed::common().add(libc::SYS_ioctl, [Argument::Is(1, 0); 7]);
    /// ```
    pub fn add<const N: usize>(&mut self, call: libc::c_long, conditions: [Argument; N]) {
        const { assert!(N <= 6, "a call has six arguments") };
        self.rules.push(Rule {
            call,
            conditions: conditions.into(),
            action: libc::SECCOMP_RET_ALLOW,
        });
    }

    /// Also allows this call for one file.
    pub fn add_for_file(&mut self, call: libc::c_long, file: RawFd) {
        self.add(call, [Argument::Is(0, file as u32)]);
    }

    /// Also allows this operation of `ioctl`, with all descriptors. Those of a VM are not known
    /// when a thread gets its list, or change with each reset.
    pub fn add_operation(&mut self, operation: libc::Ioctl) {
        self.add(libc::SYS_ioctl, [Argument::Is(1, operation as u32)]);
    }

    /// As [`Self::add_operation`], for an operation that is much more frequent than all other
    /// calls. The kernel then compares it first.
    pub fn add_frequent_operation(&mut self, operation: libc::Ioctl) {
        self.add_operation(operation);
        self.rules.rotate_right(1);
    }

    /// Also allows this signal to a thread of this process.
    pub fn add_signal(&mut self, signal: libc::c_int) {
        let this_process = Argument::Is(0, std::process::id());
        let signal = Argument::Is(2, signal as u32);
        self.add(libc::SYS_tgkill, [this_process, signal]);
    }

    /// All rules: the call, the conditions, and what the kernel does (`SECCOMP_RET_...`). Those with
    /// an error come last.
    pub fn rules(&self) -> impl Iterator<Item = (libc::c_long, &[Argument], u32)> {
        let all = self.rules.iter().chain(&self.refused);
        all.map(|rule| (rule.call, &*rule.conditions, rule.action))
    }

    /// The same as a program for the kernel.
    pub fn program(&self) -> Vec<libc::sock_filter> {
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
            // A rule has at most twelve tests, see `add`.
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
        for rule in self.rules.iter().chain(&self.refused) {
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
                    Test::OneOf(bits) => jump(ANY_BIT, bits, 0, failed),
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
    pub fn apply(&self) -> io::Result<()> {
        let failed = |e: io::Error| {
            let text = format!("cannot restrict the system calls of a thread (seccomp): {e}");
            io::Error::new(e.kind(), text)
        };
        let check = |result: libc::c_long| match result {
            0 => Ok(()),
            _ => Err(failed(io::Error::last_os_error())),
        };
        let mut program = self.program();
        let len = u16::try_from(program.len()).map_err(|_| {
            let text = "the program for the kernel is too long";
            failed(io::Error::new(io::ErrorKind::InvalidInput, text))
        })?;
        let program = libc::sock_fprog {
            len,
            filter: program.as_mut_ptr(),
        };
        no_new_privileges().map_err(failed)?;
        // SAFETY: the kernel only reads the program, which has the given length.
        check(unsafe {
            libc::syscall(
                libc::SYS_seccomp,
                libc::SECCOMP_SET_MODE_FILTER,
                0,
                &program,
            )
        })
    }
}

/// Lets no program give this thread more privileges. Without that, only root can restrict itself.
/// It affects only this thread, and those that it creates.
pub fn no_new_privileges() -> io::Result<()> {
    let [on, unused] = [1, 0] as [libc::c_ulong; 2];
    // SAFETY: the call has no memory operand.
    match unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, on, unused, unused, unused) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Whether the host supports what [`Allowed::apply`] does. This restricts nothing.
pub fn check() -> io::Result<()> {
    let action = libc::SECCOMP_RET_KILL_PROCESS;
    // SAFETY: the kernel only reads the number.
    let result = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_GET_ACTION_AVAIL,
            0,
            &action,
        )
    };
    match result {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(test)]
mod tests;
