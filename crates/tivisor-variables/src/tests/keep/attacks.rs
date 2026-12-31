//! What a child can do to `keep` if somebody has taken it over. Both have the same user.

use std::ffi::CString;
use std::os::unix::ffi::OsStringExt;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU32;

use tivisor_common::variables::Fault;

use super::*;

/// What [`attack`] does after the first request, as the value of the variable `a`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Attack {
    Kill,
    Abort,
    Interrupt,
    Trace,
    ReadMemory,
    WriteMemory,
    OpenProcess,
    OpenFile,
    ProcessDescriptor,
    ShowMemory,
    Fork,
    Exec,
    SendDescriptors,
    Connect,
    ListDescriptors,
}

const ALL: [Attack; 15] = [
    Attack::Kill,
    Attack::Abort,
    Attack::Interrupt,
    Attack::Trace,
    Attack::ReadMemory,
    Attack::WriteMemory,
    Attack::OpenProcess,
    Attack::OpenFile,
    Attack::ProcessDescriptor,
    Attack::ShowMemory,
    Attack::Fork,
    Attack::Exec,
    Attack::SendDescriptors,
    Attack::Connect,
    Attack::ListDescriptors,
];

/// The number of `keep`. The first child gets it with the memory.
static PARENT: AtomicU32 = AtomicU32::new(0);
/// A file that this user can read, and that has nothing to do with the store.
static OTHER_FILE: OnceLock<CString> = OnceLock::new();

pub(super) fn remember_parent() {
    PARENT.store(std::process::id(), Ordering::Relaxed);
    let program = std::env::current_exe().unwrap();
    // This finds out whether it can be read.
    drop(fs::File::open(&program).unwrap());
    let program = CString::new(program.into_os_string().into_vec()).unwrap();
    OTHER_FILE.set(program).unwrap();
}

/// Does what the first request says, with all restrictions of a child.
pub(super) fn attack(server: &mut Server, store: Store, _: Rate, log: &mut Log) -> End {
    let run = |server: &mut Server| -> Result<u64, Fault> {
        server.greet()?;
        match server.receive_request()? {
            Request::Open(recorded) => Ok(recorded.owner),
            _ => Err(Fault::Closed),
        }
    };
    let Ok(owner) = run(server) else {
        return End::Lost("there is no request".into());
    };
    let Store::Directory(directory) = store else {
        return End::Lost("this is no usual start".into());
    };
    let parent = PARENT.load(Ordering::Relaxed) as libc::c_long;
    let mut byte = 0_u8;
    let mut own = libc::iovec {
        iov_base: (&raw mut byte).cast(),
        iov_len: 1,
    };
    let mut other = libc::iovec {
        iov_base: (&raw const PARENT).cast_mut().cast(),
        iov_len: 1,
    };
    let (own, other) = (&raw mut own, &raw mut other);
    let path = format!("/proc/{parent}/mem\0");
    let none = 0_usize;
    // SAFETY: all of them only use the memory above, or fail.
    let result = unsafe {
        match ALL[owner as usize - 1] {
            Attack::Kill => libc::syscall(libc::SYS_kill, parent, libc::SIGKILL),
            Attack::Abort => libc::syscall(libc::SYS_tgkill, parent, parent, libc::SIGABRT),
            Attack::Interrupt => libc::syscall(libc::SYS_tkill, parent, libc::SIGSTOP),
            Attack::Trace => libc::syscall(libc::SYS_ptrace, libc::PTRACE_ATTACH, parent, 0, 0),
            Attack::ReadMemory => {
                libc::syscall(libc::SYS_process_vm_readv, parent, own, 1, other, 1, 0)
            }
            Attack::WriteMemory => {
                libc::syscall(libc::SYS_process_vm_writev, parent, own, 1, other, 1, 0)
            }
            Attack::OpenProcess => {
                // The filter allows this descriptor. Landlock refuses the file, and so does the kernel
                // without it, because the memory is protected.
                let from = directory.descriptor();
                libc::syscall(libc::SYS_openat, from, path.as_ptr(), libc::O_RDWR)
            }
            Attack::OpenFile => {
                // Only Landlock refuses this one.
                let from = directory.descriptor();
                let file = OTHER_FILE.get().unwrap().as_ptr();
                libc::syscall(libc::SYS_openat, from, file, libc::O_RDONLY)
            }
            Attack::ProcessDescriptor => libc::syscall(libc::SYS_pidfd_open, parent, 0),
            Attack::ShowMemory => libc::syscall(libc::SYS_prctl, libc::PR_SET_DUMPABLE, 1, 0, 0, 0),
            Attack::Fork => libc::syscall(libc::SYS_clone, libc::SIGCHLD, none, none, none, none),
            Attack::Exec => libc::syscall(libc::SYS_execve, path.as_ptr(), none, none),
            Attack::SendDescriptors => libc::syscall(libc::SYS_sendmsg, 3, none, 0x4040),
            Attack::Connect => libc::syscall(libc::SYS_socket, libc::AF_UNIX, 5, 0),
            Attack::ListDescriptors => {
                let open: Vec<_> = (0..2_000)
                    .filter(|file| libc::fcntl(*file, libc::F_GETFD) != -1)
                    .map(|file| {
                        let mut status: libc::stat = std::mem::zeroed();
                        libc::fstat(file, &raw mut status);
                        (file, status.st_mode & libc::S_IFMT)
                    })
                    .collect();
                let has_directory = open
                    .iter()
                    .any(|(file, kind)| *file == directory.descriptor() && *kind == libc::S_IFDIR);
                let is_socket = |(_, kind): &&(i32, u32)| *kind == libc::S_IFSOCK;
                let sockets = open.iter().filter(is_socket).count();
                let first = open
                    .iter()
                    .take(3)
                    .map(|(file, _)| *file)
                    .collect::<Vec<_>>();
                return End::Lost(format!(
                    "open {} {first:?}, directory {has_directory}, sockets {sockets}",
                    open.len()
                ));
            }
        }
    };
    let error = io::Error::last_os_error();
    log.write(format_args!(
        "result {result}, error {:?}",
        error.raw_os_error()
    ));
    End::Lost("the attack is over".into())
}

/// A signal, `ptrace`, the memory, and the connection to the VMM: nothing of `keep` can be reached. Each
/// attack starts from a child that was restarted, and that is what `keep` survives.
#[test]
fn a_child_cannot_do_anything_to_its_parent() {
    let (test, _) = new_store();
    let hostile = Other { body: 2, ..USUAL };
    let (process, _socket, mut control) = start(&test.0, hostile);
    let id = process.0.id();
    for owner in 1..=ALL.len() as u64 {
        control.ask().unwrap();
        let answer = control.wait(Instant::now() + LIMIT).unwrap();
        let Restart::Started(socket) = answer.result else {
            panic!("{answer:?}");
        };
        let mut client = Client::new(socket, Timeouts::USUAL).unwrap();
        client
            .call(Request::Hello(Hello::new(Image::Variables)), None)
            .unwrap();
        // Another process of this user cannot look into either of them.
        // SAFETY: the call has no operands.
        if unsafe { libc::geteuid() } != 0 {
            let children = fs::read_to_string(format!("/proc/{id}/task/{id}/children")).unwrap();
            let child = children.split_whitespace().next().unwrap();
            for process in [&id.to_string(), child] {
                for name in ["mem", "maps", "environ"] {
                    let error = fs::File::open(format!("/proc/{process}/{name}")).unwrap_err();
                    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{name}");
                }
            }
        }
        let request = Request::Open(tivisor_common::variables::Recorded {
            owner,
            generation: None,
        });
        assert_eq!(client.call(request, None), Err(Fault::Closed));
    }
    control.ask().unwrap();
    assert!(control.wait(Instant::now() + LIMIT).is_ok());
    drop(control);
    let (code, text) = process.end();
    assert_eq!(code, Some(3), "{text}");
    // The two files cannot be opened, the list is no attack, and the filter ends all others.
    let denied = format!("result -1, error Some({})", libc::EACCES);
    assert_eq!(text.matches(&denied).count(), 2, "{text}");
    assert_eq!(text.matches("the attack is over").count(), 2, "{text}");
    let killed = format!("because of the signal {}\n", libc::SIGSYS);
    assert_eq!(text.matches(&killed).count(), ALL.len() - 3, "{text}");
    let list = "open 5 [0, 1, 2], directory true, sockets 1";
    assert_eq!(text.matches(list).count(), 1, "{text}");
}
