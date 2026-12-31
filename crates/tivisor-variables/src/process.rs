//! The process: what it keeps open, how the VMM connects, and what it gives up before it reads
//! anything (06-variable-service.md, 8.2 and 8.3).
//!
//! It has one thread. Nothing of the VMM, the guest or the store is read before the restrictions.

use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{fs, io, mem, thread};

use tivisor_common::landlock::{self, Ruleset};
use tivisor_common::process::{close_other_descriptors, drop_capabilities, protect_memory};
use tivisor_common::seccomp::{Allowed, Argument};
use tivisor_common::variables::{self, Server};

use crate::arguments::{Connection, Start};
use crate::content::{About, Content, Limits, Settings};
use crate::log::{Log, Repeated};
use crate::rate::Rate;
use crate::serve::{End, LOCK_TIMEOUT, Store, serve};
use crate::store::{Directory, Locked, NewGeneration, Recorded};
use tivisor_common::generation::{Generation, Reason};

/// How long a restore can need until its VMM connects (7.4).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// After a connection of somebody else. Whoever connects again and again cannot use up the CPU.
const PAUSE: Duration = Duration::from_millis(10);
/// The signals that ask a process to end.
const SIGNALS: [libc::c_int; 3] = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP];

pub(crate) fn check(result: libc::c_int) -> io::Result<libc::c_int> {
    match result {
        -1 => Err(io::Error::last_os_error()),
        result => Ok(result),
    }
}

/// Takes the descriptor from whoever has started this process.
pub(crate) fn take(number: RawFd) -> Result<OwnedFd, String> {
    // SAFETY: the call has no memory operand.
    check(unsafe { libc::fcntl(number, libc::F_GETFD) })
        .map_err(|e| format!("the descriptor {number} cannot be used: {e}"))?;
    // SAFETY: it is open, and this process does not know it from anywhere else.
    Ok(unsafe { OwnedFd::from_raw_fd(number) })
}

/// Before anything else, for all commands.
pub(crate) fn prepare(kept: &[OwnedFd]) -> Result<(), String> {
    close_other_descriptors(kept).map_err(|e| format!("cannot close other files: {e}"))?;
    protect_memory().map_err(|e| e.to_string())
}

/// Whether anybody can get what this process shows.
///
/// If the standard output is closed, the standard library opens `/dev/null` instead before `main`. So
/// that is refused too, also if whoever has started this process has chosen it.
pub(crate) fn check_output() -> Result<(), &'static str> {
    // SAFETY: the call has no memory operand.
    let flags = check(unsafe { libc::fcntl(libc::STDOUT_FILENO, libc::F_GETFL) });
    let is_writable = flags.is_ok_and(|flags| flags & libc::O_ACCMODE != libc::O_RDONLY);
    if !is_writable {
        return Err("it is closed, or cannot be written");
    }
    let copy = io::stdout().as_fd().try_clone_to_owned();
    let status = copy.and_then(|copy| fs::File::from(copy).metadata());
    let status = status.map_err(|_| "it cannot be used")?;
    match status.file_type().is_char_device() && status.rdev() == libc::makedev(1, 3) {
        true => Err("it is closed, or is /dev/null"),
        false => Ok(()),
    }
}

/// What the process can do with files and the host after this.
pub(crate) struct Restrictions {
    files: Ruleset,
    calls: Allowed,
}

impl Restrictions {
    /// `files` of the directory of the store. There is no way to go on without them.
    pub(crate) fn new(directory: &Directory, calls: Allowed) -> Result<Self, String> {
        let files = landlock::version().and_then(|_| {
            let mut files = Ruleset::new()?;
            directory.allow_changes(&mut files)?;
            Ok(files)
        });
        let files = files.map_err(|e| format!("cannot restrict the files (Landlock): {e}"))?;
        Ok(Self { files, calls })
    }

    pub(crate) fn apply(self) -> Result<(), String> {
        drop_capabilities()
            .and_then(|()| tivisor_common::seccomp::no_new_privileges())
            .and_then(|()| self.files.apply())
            .and_then(|()| {
                drop(self.files);
                self.calls.apply()
            })
            .map_err(|e| format!("cannot restrict this process: {e}"))
    }
}

/// What the only thread needs for the store and the end of the process.
fn allowed(directory: &Directory) -> Allowed {
    let mut allowed = Allowed::common();
    directory.add_calls(&mut allowed);
    // The usual end of a process.
    allowed.add(libc::SYS_exit_group, []);
    allowed
}

/// For `serve`.
pub(crate) fn allowed_to_serve(directory: &Directory) -> Allowed {
    let mut allowed = allowed(directory);
    // Also for the look at the standard error before a message.
    variables::add_calls(&mut allowed, 1);
    allowed
}

/// For `create`.
pub(crate) fn allowed_to_create(directory: &Directory) -> Allowed {
    let mut allowed = allowed(directory);
    allowed.add(
        libc::SYS_write,
        [Argument::Is(0, libc::STDOUT_FILENO as u32)],
    );
    allowed.add(libc::SYS_poll, [Argument::LongIs(1, 1)]);
    allowed
}

/// Writes the first generation of a new store. The record has to name it before a VM can use it.
pub(crate) fn create(path: &Path) -> Result<Generation, String> {
    prepare(&[])?;
    let directory = Directory::open_new(path).map_err(|e| e.to_string())?;
    let calls = allowed_to_create(&directory);
    let restrictions = Restrictions::new(&directory, calls)?;
    restrictions.apply()?;

    let deadline = Instant::now() + LOCK_TIMEOUT;
    let locked = Locked::lock(directory, deadline).map_err(|e| e.to_string())?;
    // The record of a new VM says the same.
    let recorded = Recorded {
        owner: 1,
        generation: None,
    };
    let opened = locked.open_new(recorded).map_err(|e| e.to_string())?;
    let prepared = opened.prepare(Some(NewGeneration {
        about: About {
            reason: Reason::Created,
            note: String::new(),
            source: None,
        },
        content: Content {
            settings: Settings {
                secure_boot: true,
                limits: Limits::MAX,
            },
            variables: Vec::new(),
        },
    }));
    prepared
        .map(|prepared| prepared.finish())
        .map_err(|e| e.to_string())
}

/// Answers one VMM.
pub(crate) fn run(path: &Path, connection: Connection, start: Start, log: &mut Log) -> End {
    match connect(path, connection, start, log) {
        Ok((mut server, store)) => serve(&mut server, store, Rate::default(), log),
        Err(text) => End::NotActivated(text),
    }
}

/// Only before the process restricts itself.
pub(crate) fn open_directory(path: &Path, start: Start) -> Result<Directory, String> {
    let directory = match start {
        Start::Restore { is_new: true } => Directory::open_new(path),
        Start::Usual | Start::Restore { is_new: false } => Directory::open(path),
    };
    directory.map_err(|e| e.to_string())
}

fn store_for(directory: Directory, start: Start) -> Result<Store, String> {
    match start {
        Start::Usual => Ok(Store::Directory(directory)),
        // No VM can use the store while this waits for the VMM.
        Start::Restore { is_new } => {
            let deadline = Instant::now() + LOCK_TIMEOUT;
            let locked = Locked::lock(directory, deadline).map_err(|e| e.to_string())?;
            Ok(Store::Locked { locked, is_new })
        }
    }
}

/// The rest of the start for a child of `keep`, which has everything open already. The list of its parent
/// has to allow all of this.
pub(crate) fn begin(
    directory: Directory,
    socket: OwnedFd,
    start: Start,
) -> Result<(Server, Store), String> {
    let calls = allowed_to_serve(&directory);
    let restrictions = Restrictions::new(&directory, calls)?;
    let store = store_for(directory, start)?;
    let server = server(socket, start)?;
    restrictions.apply()?;
    Ok((server, store))
}

fn server(socket: OwnedFd, start: Start) -> Result<Server, String> {
    Server::new(socket, start != Start::Usual)
        .map_err(|e| format!("cannot use the connection to the VMM: {e}"))
}

fn connect(
    path: &Path,
    connection: Connection,
    start: Start,
    log: &mut Log,
) -> Result<(Server, Store), String> {
    let given = match connection {
        Connection::Connected(number) | Connection::Listening { socket: number, .. } => {
            Some(take(number)?)
        }
        Connection::Socket { .. } => None,
    };
    prepare(given.as_slice())?;
    // They stay blocked, so after this only `wait_for_vmm` looks at them.
    let signals = Signals::block().map_err(|e| format!("cannot block signals: {e}"))?;

    let directory = open_directory(path, start)?;
    let calls = allowed_to_serve(&directory);
    let restrictions = Restrictions::new(&directory, calls)?;
    let store = store_for(directory, start)?;

    let deadline = (start != Start::Usual).then(|| Instant::now() + CONNECT_TIMEOUT);
    let mut wait = |listener: &OwnedFd, user| {
        check_user(user, log)?;
        wait_for_vmm(listener, &signals, user, deadline, log)
    };
    let socket = match (connection, given) {
        (Connection::Socket { path, user }, _) => {
            // It is removed when this ends, whatever happens.
            let socket = OwnSocket::create(path)?;
            wait(&socket.listener, user)?
        }
        (Connection::Listening { user, .. }, Some(listener)) => {
            check_listener(&listener)?;
            wait(&listener, user)?
        }
        (_, Some(socket)) => {
            warn_about(&socket, log);
            socket
        }
        (_, None) => return Err("there is no connection".into()),
    };
    drop(signals);
    let server = server(socket, start)?;
    restrictions.apply()?;
    Ok((server, store))
}

fn set_of(signals: &[libc::c_int]) -> libc::sigset_t {
    let mut set = mem::MaybeUninit::uninit();
    // SAFETY: the first call fills the set, and all numbers are signals.
    unsafe {
        libc::sigemptyset(set.as_mut_ptr());
        for signal in signals {
            libc::sigaddset(set.as_mut_ptr(), *signal);
        }
        set.assume_init()
    }
}

/// For this thread, and for all processes that it creates.
fn block(signals: &[libc::c_int]) {
    let set = set_of(signals);
    // SAFETY: the set is valid, and nobody needs the old one.
    unsafe { libc::sigprocmask(libc::SIG_BLOCK, &raw const set, std::ptr::null_mut()) };
}

/// For `keep`: ignores what would end the process, and shows when a child has ended.
///
/// Whoever has started this process may ignore the ends of children. Then the kernel would forget them at
/// once, and nobody could find out whether they have ended.
pub(crate) fn watch_children() -> io::Result<OwnedFd> {
    // SAFETY: there is no handler, only the usual behavior.
    if unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) } == libc::SIG_ERR {
        return Err(io::Error::last_os_error());
    }
    block(&SIGNALS);
    block(&[libc::SIGCHLD]);
    Signals::of(&[libc::SIGCHLD]).map(|signals| signals.0)
}

/// Shows signals that would otherwise end the process.
struct Signals(OwnedFd);

impl Signals {
    fn block() -> io::Result<Self> {
        block(&SIGNALS);
        Self::of(&SIGNALS)
    }

    /// Of these signals, which are blocked already.
    fn of(signals: &[libc::c_int]) -> io::Result<Self> {
        let set = set_of(signals);
        let flags = libc::SFD_CLOEXEC | libc::SFD_NONBLOCK;
        // SAFETY: the set is valid for the call.
        let file = check(unsafe { libc::signalfd(-1, &raw const set, flags) })?;
        // SAFETY: it was just created and has no other owner.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(file) }))
    }
}

/// A socket with a name, until this is dropped.
struct OwnSocket {
    listener: OwnedFd,
    path: PathBuf,
    /// Its device and inode.
    identity: Option<(u64, u64)>,
}

fn identity(path: &Path) -> Option<(u64, u64)> {
    let status = fs::symlink_metadata(path).ok()?;
    Some((status.dev(), status.ino()))
}

impl OwnSocket {
    fn create(path: PathBuf) -> Result<Self, String> {
        let failed = |e: io::Error| match e.kind() {
            io::ErrorKind::AddrInUse => {
                "cannot create the socket, because the name exists already. \
                                         If no other process uses it, remove it"
                    .to_string()
            }
            _ => format!("cannot create the socket: {e}"),
        };
        // SAFETY: all fields can be zero.
        let mut address: libc::sockaddr_un = unsafe { mem::zeroed() };
        address.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let name = path.as_os_str().as_bytes();
        // The zero at the end has to fit too. A name with a zero at its start would not be a file.
        if name.is_empty() || name.contains(&0) || name.len() >= address.sun_path.len() {
            let max = address.sun_path.len() - 1;
            return Err(format!("the path of the socket needs 1 to {max} bytes"));
        }
        for (to, from) in address.sun_path.iter_mut().zip(name) {
            *to = *from as libc::c_char;
        }
        let kind = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
        // SAFETY: the call has no memory operand.
        let listener = check(unsafe { libc::socket(libc::AF_UNIX, kind, 0) }).map_err(failed)?;
        // SAFETY: it was just created and has no other owner.
        let listener = unsafe { OwnedFd::from_raw_fd(listener) };
        // The socket has its permissions from the beginning: 0666. This is the only thread.
        // SAFETY: the call has no memory operand.
        unsafe { libc::umask(0o111) };
        let len = size_of_val(&address) as libc::socklen_t;
        // SAFETY: the address is valid for the call and has this length.
        let bound =
            check(unsafe { libc::bind(listener.as_raw_fd(), (&raw const address).cast(), len) });
        // SAFETY: as before. Files of the store are only for this user.
        unsafe { libc::umask(0o077) };
        bound.map_err(failed)?;
        let socket = Self {
            identity: identity(&path),
            listener,
            path,
        };
        // SAFETY: the call has no memory operand.
        check(unsafe { libc::listen(socket.listener.as_raw_fd(), 16) }).map_err(failed)?;
        Ok(socket)
    }
}

impl Drop for OwnSocket {
    fn drop(&mut self) {
        // Somebody may have put something else there.
        if self.identity.is_some() && identity(&self.path) == self.identity {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn option(socket: &OwnedFd, option: libc::c_int) -> io::Result<libc::c_int> {
    let mut value: libc::c_int = 0;
    let mut len = size_of_val(&value) as libc::socklen_t;
    // SAFETY: the value and its length are valid for the call.
    check(unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            option,
            (&raw mut value).cast(),
            &raw mut len,
        )
    })?;
    Ok(value)
}

fn check_listener(socket: &OwnedFd) -> Result<(), String> {
    let is_right = option(socket, libc::SO_DOMAIN).ok() == Some(libc::AF_UNIX)
        && option(socket, libc::SO_TYPE).ok() == Some(libc::SOCK_SEQPACKET)
        && option(socket, libc::SO_ACCEPTCONN).ok() == Some(1);
    match is_right {
        true => Ok(()),
        false => Err(
            "--listen-fd needs a UNIX socket of the type SOCK_SEQPACKET that waits for \
                      connections"
                .into(),
        ),
    }
}

/// Fails for a number that the kernel also gives for users that this one cannot name.
fn check_user(user: u32, log: &mut Log) -> Result<(), String> {
    const UNKNOWN_USER_SETTING: &str = "/proc/sys/kernel/overflowuid";
    let unknown = fs::read_to_string(UNKNOWN_USER_SETTING);
    let unknown = unknown
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok());
    let unknown = unknown.ok_or(format!("cannot read {UNKNOWN_USER_SETTING}"))?;
    if [65534, unknown].contains(&user) {
        return Err(format!(
            "--peer-user cannot be {user}, which can be anybody"
        ));
    }
    if own_user() == user {
        log.write(
            "the VMM has the same user as this process. Whoever takes the VMM over can then change \
             the UEFI variables",
        );
    }
    Ok(())
}

/// What to say about a connection that was made before. The kernel only knows who has made it, which is
/// often neither of the two processes that use it.
pub(crate) fn warning_about(maker: Option<u32>, own: u32) -> Option<&'static str> {
    (maker == Some(own)).then_some(
        "the connection was made by the user of this process. If the VMM has this user too, whoever \
         takes it over can change the UEFI variables",
    )
}

pub(crate) fn warn_about(socket: &OwnedFd, log: &mut Log) {
    if let Some(text) = warning_about(user_of(socket).ok(), own_user()) {
        log.write(text);
    }
}

fn own_user() -> u32 {
    // SAFETY: the call has no operands.
    unsafe { libc::geteuid() }
}

/// Closes the connections of others, which do not change the deadline.
fn wait_for_vmm(
    listener: &OwnedFd,
    signals: &Signals,
    user: u32,
    deadline: Option<Instant>,
    log: &mut Log,
) -> Result<OwnedFd, String> {
    let mut others = Repeated::default();
    let entry = |file: &OwnedFd| libc::pollfd {
        fd: file.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let left = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
        if left == Some(Duration::ZERO) {
            return Err("the VMM has not connected in time".into());
        }
        let timeout = left.map_or(-1, |left| left.as_millis() as libc::c_int + 1);
        let mut entries = [entry(&signals.0), entry(listener)];
        // SAFETY: the entries are valid for the call.
        let result = check(unsafe {
            libc::poll(entries.as_mut_ptr(), entries.len() as libc::nfds_t, timeout)
        });
        match result {
            Err(e) if e.kind() != io::ErrorKind::Interrupted => {
                return Err(format!("cannot wait for the VMM: {e}"));
            }
            _ => {}
        }
        if entries[0].revents != 0 {
            return Err(
                "a signal has asked this process to end before the VMM has connected".into(),
            );
        }
        if entries[1].revents == 0 {
            continue;
        }
        let (address, len) = (std::ptr::null_mut(), std::ptr::null_mut());
        // SAFETY: the kernel does not write an address without a place for it.
        let accepted =
            check(unsafe { libc::accept4(listener.as_raw_fd(), address, len, libc::SOCK_CLOEXEC) });
        match accepted {
            Ok(file) => {
                // SAFETY: it was just created and has no other owner.
                let file = unsafe { OwnedFd::from_raw_fd(file) };
                if user_of(&file).map_err(|e| format!("cannot find out who has connected: {e}"))?
                    == user
                {
                    return Ok(file);
                }
                if let Some(count) = others.add(Instant::now()) {
                    log.write(format_args!(
                        "closed {count} connections of other users than {user}"
                    ));
                }
            }
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(libc::EMFILE | libc::ENFILE | libc::EINVAL | libc::EBADF)
                ) =>
            {
                return Err(format!("cannot accept the VMM: {e}"));
            }
            // Whoever has connected may be gone.
            Err(_) => {}
        }
        thread::sleep(PAUSE);
    }
}

/// The user who has connected.
fn user_of(socket: &OwnedFd) -> io::Result<u32> {
    let mut who = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: 0,
    };
    let mut len = size_of_val(&who) as libc::socklen_t;
    // SAFETY: the structure and its length are valid for the call.
    check(unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut who).cast(),
            &raw mut len,
        )
    })?;
    Ok(who.uid)
}
