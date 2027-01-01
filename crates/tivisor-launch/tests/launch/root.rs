//! What only root can do, in a VM that ends with the tests.

use std::fs::File;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, symlink};
use std::process::Child;
use std::sync::atomic::{AtomicU32, Ordering};

use super::*;

#[path = "root_variables.rs"]
mod variables;

pub const VMM: u32 = 50_001;
/// Of `tivisor-variables`.
pub const VARIABLES: u32 = 50_002;
/// Whoever is in it can connect, but has no other rights.
const OPERATOR: u32 = 50_003;
const STRANGER: u32 = 50_004;
/// Of `/dev/kvm`.
const KVM: u32 = 50_010;

fn is_possible() -> bool {
    let is_possible = is_root() && std::env::var_os("TIVISOR_TEST_VM").is_some();
    if !is_possible {
        println!("NOT TESTED, this needs root in the VM of scripts/test-on-kernel.sh");
    }
    is_possible
}

/// A name or a number that no other test has.
fn new_number() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn busybox(arguments: &[&str]) {
    must_run("/bin/busybox", arguments);
}

/// A tap that stays without a process, until the VM ends.
fn create_tap(owner: u32, kind: libc::c_int) -> String {
    let name = format!("tap{}", new_number());
    let file = open_tap(&name, kind);
    // SAFETY: the calls have no memory operand.
    unsafe {
        check(libc::ioctl(file.as_raw_fd(), libc::TUNSETOWNER, owner));
        check(libc::ioctl(file.as_raw_fd(), libc::TUNSETPERSIST, 1));
    }
    name
}

fn open_tap(name: &str, kind: libc::c_int) -> File {
    let file = File::options()
        .read(true)
        .write(true)
        .open("/dev/net/tun")
        .unwrap();
    // SAFETY: all bytes of this structure can be zero.
    let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
    for (to, from) in request.ifr_name.iter_mut().zip(name.bytes()) {
        *to = from as libc::c_char;
    }
    let flags = kind | libc::IFF_NO_PI | libc::IFF_VNET_HDR;
    request.ifr_ifru.ifru_flags = flags as libc::c_short;
    // SAFETY: the kernel only uses the structure.
    check(unsafe { libc::ioctl(file.as_raw_fd(), libc::TUNSETIFF, &raw mut request) });
    file
}

/// A block device with the content of the file.
fn create_block(file: &Path) -> String {
    let device = format!("/dev/loop{}", new_number());
    busybox(&["losetup", &device, file.to_str().unwrap()]);
    device
}

/// Runs this before the program.
fn before(command: &mut Command, mut action: impl FnMut() + Send + Sync + 'static) -> &mut Command {
    let action = move || {
        action();
        Ok(())
    };
    // SAFETY: all users only make system calls, and end the test if one fails.
    unsafe { command.pre_exec(action) }
}

/// Whether there is a process of this user, also one that has ended until it is gone.
pub fn is_left(user: u32) -> bool {
    fs::read_dir("/proc").unwrap().any(|entry| {
        let status = fs::read_to_string(entry.unwrap().path().join("status"));
        status.is_ok_and(|status| status.contains(&format!("Uid:\t{user}\t")))
    })
}

/// Also processes that nobody waits for any more, and those that have ended until they are gone.
pub fn wait_for_the_end() {
    let start = Instant::now();
    while is_left(VMM) || is_left(VARIABLES) {
        assert!(start.elapsed() < TIMEOUT);
        thread::sleep(Duration::from_millis(1));
    }
}

/// Only the operator can use it.
fn create_saved(directory: &Path) {
    fs::create_dir(directory).unwrap();
    fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
    for name in ["ram", "state"] {
        let file = directory.join(name);
        fs::write(&file, name).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        give(&file, OPERATOR);
    }
    give(directory, OPERATOR);
}

/// The command `restore` of another program than `tivisor`.
fn add_restore(files: &Directory, script: &str, command: &mut Command) {
    let program = files.0.join("program");
    write_script(&program, script);
    command.arg("--").arg(program).arg("restore");
}

/// Everything that the VMM can get.
struct Setup {
    files: Directory,
    tap: String,
    /// By another name, and as the kernel calls it.
    blocks: [(String, String); 2],
}

impl Setup {
    fn new() -> Self {
        let files = Directory::for_sockets();
        fs::set_permissions(&files.0, fs::Permissions::from_mode(0o755)).unwrap();
        fs::create_dir_all("/dev/disk/by-id").unwrap();
        let blocks = ["one", "two"].map(|name| {
            let file = files.0.join(name);
            fs::write(&file, vec![0; 1 << 20]).unwrap();
            let device = create_block(&file);
            let link = format!("/dev/disk/by-id/test-{}", new_number());
            symlink(Path::new("../..").join(&device[5..]), &link).unwrap();
            (link, device)
        });
        let tap = create_tap(VMM, libc::IFF_TAP);
        busybox(&["ip", "link", "set", &tap, "mtu", "1400"]);
        create_saved(&files.0.join("saved"));
        let store = files.0.join("store");
        fs::create_dir(&store).unwrap();
        fs::set_permissions(&store, fs::Permissions::from_mode(0o700)).unwrap();
        give(&store, VARIABLES);
        let setup = Self { files, tap, blocks };
        let service = setup.files.0.join("tivisor-variables");
        write_script(&service, &show_service(&setup.state_of_service()));
        fs::write(setup.state_of_service(), "").unwrap();
        give(&setup.state_of_service(), VARIABLES);
        setup
    }

    /// What `tivisor-variables` has got.
    fn state_of_service(&self) -> PathBuf {
        self.files.0.join("state-of-service")
    }

    fn api(&self) -> PathBuf {
        self.files.0.join("api")
    }

    /// The arguments before the program.
    fn add_arguments(&self, command: &mut Command) {
        command.arg(format!("--vmm-user={VMM}:{VMM}"));
        command.arg(format!("--vmm-group={KVM}"));
        command.arg(format!("--operator-user={OPERATOR}:{OPERATOR}"));
        command.arg("--api").arg(self.api());
        command.arg("--saved").arg(self.files.0.join("saved"));
        command.arg(format!("--variables-user={VARIABLES}:{VARIABLES}"));
        command.arg("--variables").arg(self.files.0.join("store"));
        command.args(["--for-restore", "--new-store"]);
        command.arg(format!("--tap=lan={}", self.tap));
        command.arg(format!("--block=data={}", self.blocks[0].0));
        command.arg(format!("--read-only-block=cd={}", self.blocks[1].0));
        command.args(NO_LIMITS);
    }

    fn add_shell(&self, command: &mut Command) {
        add_restore(&self.files, super::SHOW, command);
        command.args([
            "--nic-with",
            "mac=M,mtu=@lan,fd=@lan",
            "--disk-with",
            "discard,fd=@data",
            "--disk-with",
            "read-only,fd=@cd",
        ]);
    }
}

/// The name of a key.
const KEY: &str = "tivisor-secret";

/// Gives this process a session keyring with a key of root.
fn add_key() {
    // SAFETY: the strings end with a zero, and the value has this length.
    unsafe {
        let join = libc::KEYCTL_JOIN_SESSION_KEYRING;
        check(libc::syscall(libc::SYS_keyctl, join, c"test".as_ptr()) as i32);
        let (kind, name) = (c"user".as_ptr(), c"tivisor-secret".as_ptr());
        let (value, session) = (c"1".as_ptr(), libc::KEY_SPEC_SESSION_KEYRING);
        check(libc::syscall(libc::SYS_add_key, kind, name, value, 1, session) as i32);
    }
}

/// The two tables of 3.3 for the VMM and that for `tivisor-variables`, with only the capabilities of 10.2.
#[test]
fn nothing_of_root_is_left() {
    if !is_possible() {
        return;
    }
    let setup = Setup::new();
    let start = |capabilities: &str, arguments: &[&str]| {
        let mut command = Command::new("/bin/setpriv");
        command
            .env_clear()
            .env("SECRET", "1")
            .env("MALLOC_ARENA_MAX", "2");
        command.arg(format!("--bounding-set=-all{capabilities}"));
        // The groups of root, and one that the VMM must not have.
        command.arg("--groups=0,7,50099");
        if capabilities.contains("+setuid") {
            command.arg("--inh-caps=+setuid");
        }
        command.arg(env!("CARGO_BIN_EXE_tivisor-launch"));
        setup.add_arguments(command.args(arguments));
        setup.add_shell(&mut command);
        before(&mut command, add_key);
        before(&mut command, || {
            fs::write("/proc/self/oom_score_adj", "-500").unwrap();
        });
        run(&mut command)
    };
    // Another user can read a key of root, if the session keyring stays.
    let mut other = Command::new("/bin/setpriv");
    other.args([
        "--reuid=50001",
        "--regid=50001",
        "--clear-groups",
        "/bin/cat",
        "/proc/keys",
    ]);
    let other = run(before(&mut other, add_key));
    assert!(other.output.contains(KEY), "{}", other.output);

    let ended = start(",+setuid,+setgid,+sys_admin", &[]);
    let state = State::of(&ended);
    println!("{}{state:?}", ended.errors);
    let operator = OPERATOR.to_string();
    let expected = [
        "--nic-with",
        "mac=M,mtu=1400,fd=#8",
        "--disk-with",
        "discard,fd=#9",
        "--disk-with",
        "read-only,fd=#10",
        "--saved-with",
        "ram-fd=#5,state-fd=#7",
        "--variables-with",
        "renew-fd=#6,fd=#4",
        "--api-fd",
        "#3",
        "--api-user",
        &operator,
    ];
    assert_eq!(state.arguments, expected);
    let ids = format!("{VMM} {VMM} {VMM} {VMM}");
    assert_eq!(state.status("Uid"), ids);
    assert_eq!(state.status("Gid"), ids);
    assert_eq!(state.status("Groups"), KVM.to_string());
    for name in ["CapInh", "CapPrm", "CapEff", "CapAmb"] {
        assert_eq!(state.status(name), "0000000000000000");
    }
    assert_eq!(state.status("NoNewPrivs"), "1");
    assert_eq!(state.status("Umask"), "0077");
    assert_eq!(state.core, "0 0 bytes");
    let saved = |name: &str| {
        let path = setup.files.0.join("saved").join(name);
        path.into_os_string().into_string().unwrap()
    };
    let files = [
        "0 /dev/null",
        "1 pipe",
        "2 pipe",
        "#3 socket",
        "#4 socket",
        &format!("#5 {}", saved("ram")),
        "#6 socket",
        &format!("#7 {}", saved("state")),
        "#8 /dev/net/tun",
        &format!("#9 {}", setup.blocks[0].1),
        &format!("#10 {}", setup.blocks[1].1),
    ];
    assert_eq!(state.files, files);
    // Without O_CLOEXEC (02000000), which would not have let them stay open.
    let access: Vec<_> = [5, 7, 8, 9, 10]
        .map(|number: usize| &state.flags[number])
        .iter()
        .map(|flags| &flags[flags.len() - 1..])
        .collect();
    assert_eq!(access, ["0", "0", "2", "2", "0"]);
    assert_eq!(state.variables, ["MALLOC_ARENA_MAX=2"]);
    assert!(!state.has_network);
    assert!(ended.output.contains("\nkey "), "{}", ended.output);
    assert!(!ended.output.contains(KEY), "{}", ended.output);
    assert_eq!(state.memory, "-500");
    assert_eq!(state.memory_limit, "unlimited unlimited bytes");
    let expected = "warning: /proc/self/oom_score_adj is -500, also for the VMM";
    assert!(ended.errors.contains(expected));
    let socket = fs::symlink_metadata(setup.api()).unwrap();
    let found = (socket.uid(), socket.gid(), socket.mode());
    assert_eq!(found, (0, OPERATOR, libc::S_IFSOCK | 0o660));
    fs::remove_file(setup.api()).unwrap();

    let output = fs::read_to_string(setup.state_of_service()).unwrap();
    assert!(output.contains("\nkey ") && !output.contains(KEY));
    let service = State::of_output(&output);
    println!("{service:?}");
    let store = setup.files.0.join("store");
    let expected = [
        store.to_str().unwrap(),
        "--for-restore",
        "--new-store",
        "--fd",
        "#3",
        "--control-fd",
        "#4",
    ];
    assert_eq!(service.arguments, expected);
    assert_eq!(
        service.files,
        ["0 /dev/null", "1 pipe", "2 pipe", "#3 socket", "#4 socket"]
    );
    let ids = format!("{VARIABLES} {VARIABLES} {VARIABLES} {VARIABLES}");
    assert_eq!(service.status("Uid"), ids);
    assert_eq!(service.status("Gid"), ids);
    assert_eq!(service.status("Groups"), "");
    super::variables::has_what_every_user_gets(&service);
    assert!(!service.has_network);

    // Each of the capabilities is needed, and nothing is left without one.
    for (capabilities, expected) in [
        (",+setgid,+sys_admin", "cannot become the user of the VMM"),
        (",+setuid,+sys_admin", "cannot become the user of the VMM"),
        (",+setuid,+setgid", "It needs CAP_SYS_ADMIN"),
    ] {
        start(capabilities, &[]).is_refused(1, expected);
        assert!(!setup.api().exists());
    }
    // This one is only for the network namespace.
    let ended = start(",+setuid,+setgid", &["--share-network"]);
    assert!(State::of(&ended).has_network);
    let output = fs::read_to_string(setup.state_of_service()).unwrap();
    assert!(State::of_output(&output).has_network);
    assert!(
        ended
            .errors
            .contains("warning: the VMM can use the network of the host")
    );
}

#[test]
fn a_failure_at_any_time_leaves_nothing_unknown() {
    if !is_possible() {
        return;
    }
    let setup = Setup::new();
    trace::every_failure(&setup.api(), &setup.state_of_service(), &|| {
        let mut command = launch();
        setup.add_arguments(&mut command);
        setup.add_shell(&mut command);
        // The kernel does not remove these when the user changes, so they show whether the program does.
        // SAFETY: the closure only makes system calls. The kernel only reads the structures.
        unsafe {
            command.pre_exec(|| {
                const HEADER: [u32; 2] = [0x2008_0522, 0];
                check(libc::setgroups(1, &50_099));
                let setuid = 1 << 7;
                let sets = [
                    setuid | 1 << 6 | 1 << 21,
                    setuid | 1 << 6 | 1 << 21,
                    setuid,
                    0,
                    0,
                    0,
                ];
                check(libc::syscall(libc::SYS_capset, &HEADER, &sets) as i32);
                Ok(())
            });
        }
        command
    });
}

/// Nothing is left after that either.
#[test]
fn wrong_devices_are_refused() {
    if !is_possible() {
        return;
    }
    let setup = Setup::new();
    let start = |argument: &str, value: &str| {
        let mut command = launch();
        command.arg(format!("--vmm-user={VMM}:{VMM}"));
        command.arg(format!("--operator-user={OPERATOR}:{OPERATOR}"));
        command.arg("--api").arg(setup.api());
        command.args(NO_LIMITS).arg(format!("{argument}=x={value}"));
        let used = match argument {
            "--tap" => ["--nic-with", "mac=M,mtu=@x,fd=@x"],
            "--block" => ["--disk-with", "fd=@x"],
            _ => ["--disk-with", "read-only,fd=@x"],
        };
        super::add_shell(&mut command, &used);
        run(&mut command)
    };
    let is_refused = |argument, value: &str, expected| {
        let ended = start(argument, value);
        println!("{argument} {value}: {}", ended.errors);
        ended.is_refused(1, expected);
        assert!(!setup.api().exists());
    };
    let is_accepted = |argument, value: &str| {
        let ended = start(argument, value);
        State::of(&ended);
        fs::remove_file(setup.api()).unwrap();
        ended.errors
    };

    // With these, root would keep its privileges as another user.
    let mut command = launch();
    setup.add_arguments(&mut command);
    setup.add_shell(&mut command);
    let ended = run(before(&mut command, || {
        const NO_SETUID_FIXUP: libc::c_ulong = 1 << 2;
        // SAFETY: the call has no memory operand.
        check(unsafe { libc::prctl(libc::PR_SET_SECUREBITS, NO_SETUID_FIXUP, 0, 0, 0) });
    }));
    ended.is_refused(1, "the securebits of this process must not be set");
    assert!(!setup.api().exists());

    // Whoever starts this one chooses its arguments.
    let program = setup.files.0.join("setuid");
    fs::copy(env!("CARGO_BIN_EXE_tivisor-launch"), &program).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o4755)).unwrap();
    let mut command = Command::new(&program);
    command.uid(STRANGER).gid(STRANGER);
    setup.add_arguments(&mut command);
    setup.add_shell(&mut command);
    run(&mut command).is_refused(2, "must not have the setuid bit");

    // The socket would get the group of the directory, or let the VMM connect.
    for has_list in [false, true] {
        let directory = setup.files.0.join(format!("directory-{has_list}"));
        fs::create_dir(&directory).unwrap();
        let mode = if has_list { 0o755 } else { 0o2755 };
        std::os::unix::fs::chown(&directory, Some(0), Some(50_099)).unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(mode)).unwrap();
        if has_list && !set_default_list(&directory, VMM) {
            println!("NOT TESTED with access control lists, /tmp has none");
            continue;
        }
        let mut command = launch();
        command.arg(format!("--vmm-user={VMM}:{VMM}"));
        command.arg(format!("--operator-user={OPERATOR}:{OPERATOR}"));
        command.arg("--api").arg(directory.join("api"));
        super::add_shell(command.args(NO_LIMITS), &[]);
        let expected = match has_list {
            false => "it got the wrong owner, group or permissions",
            true => "it got an access control list",
        };
        run(&mut command).is_refused(1, expected);
        assert!(!directory.join("api").exists());
    }

    // Root could run this program, but the VMM cannot.
    let program = setup.files.0.join("program");
    fs::copy("/bin/true", &program).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    let mut command = launch();
    command.arg(format!("--vmm-user={VMM}:{VMM}"));
    command.arg(format!("--operator-user={OPERATOR}:{OPERATOR}"));
    command.arg("--api").arg(setup.api());
    let ended = run(command.args(NO_LIMITS).arg("--").arg(&program));
    ended.is_refused(1, "the user of the VMM cannot run");
    assert!(!setup.api().exists());

    // The VMM could run this one, but it is no program. By then, the socket cannot be removed, and here
    // the VMM cannot even look for it.
    fs::write(&program, "\0").unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let closed = setup.files.0.join("closed");
    fs::create_dir(&closed).unwrap();
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o700)).unwrap();
    let mut command = launch();
    command.arg(format!("--vmm-user={VMM}:{VMM}"));
    command.arg(format!("--operator-user={OPERATOR}:{OPERATOR}"));
    command.arg("--api").arg(closed.join("api"));
    let ended = run(command.args(NO_LIMITS).arg("--").arg(&program));
    ended.is_refused(1, "Exec format error");
    ended.is_refused(1, "is still there (Permission denied");
    ended.is_refused(1, "only when no process of this VM is left");
    assert!(closed.join("api").exists());

    let belongs = "It must belong to the user of the VMM";
    for owner in [0, OPERATOR] {
        is_refused("--tap", &create_tap(owner, libc::IFF_TAP), belongs);
    }
    is_refused(
        "--tap",
        &create_tap(VMM, libc::IFF_TUN),
        "It has to be a tap",
    );
    is_refused("--tap", "lo", "It has to be a tap");
    is_refused("--tap", "missing", "No such device");
    let holder = open_tap(&setup.tap, libc::IFF_TAP);
    is_refused(
        "--tap",
        &setup.tap,
        "Another program uses it, probably a VM",
    );
    drop(holder);
    is_accepted("--tap", &setup.tap);

    let (link, device) = &setup.blocks[0];
    for argument in ["--block", "--read-only-block"] {
        // What the first VM has, whether it can write or not.
        for write in [false, true] {
            let mut options = File::options();
            let options = options.read(true).write(write);
            use std::os::unix::fs::OpenOptionsExt;
            let holder = options.custom_flags(libc::O_EXCL).open(device).unwrap();
            is_refused(
                argument,
                link,
                "The host uses it, or another VM, or it is given twice",
            );
            drop(holder);
        }
        assert!(!is_accepted(argument, link).contains("another disk"));
    }
    // It works, but the user learns that this name can change.
    let expected = "this name can mean another disk after a restart";
    assert!(is_accepted("--block", device).contains(expected));

    for directory in ["by-uuid", "by-label"] {
        let directory = format!("/dev/disk/{directory}");
        fs::create_dir_all(&directory).unwrap();
        let link = format!("{directory}/x");
        symlink(device, &link).unwrap();
        is_refused("--block", &link, "the content of a disk decides");
    }
    is_refused("--block", "/dev/null", "is not a block device");
    is_refused("--block", "/dev/missing", "No such file");
    let file = setup.files.0.join("one");
    is_refused("--block", file.to_str().unwrap(), "this is not in /dev");
    // The user of the VMM must not decide what root opens.
    fs::create_dir("/dev/of-vmm").unwrap();
    symlink(device, "/dev/of-vmm/disk").unwrap();
    is_accepted("--block", "/dev/of-vmm/disk");
    give(Path::new("/dev/of-vmm"), VMM);
    is_refused("--block", "/dev/of-vmm/disk", "belongs to the user 50001");
    symlink(device, "/dev/disk/by-id/of-vmm").unwrap();
    std::os::unix::fs::lchown("/dev/disk/by-id/of-vmm", Some(VMM), None).unwrap();
    is_refused("--block", "/dev/disk/by-id/of-vmm", "is not only from root");
    // A name that is safe must not lead to one that is not.
    symlink("../by-uuid/x", "/dev/disk/by-id/through-content").unwrap();
    is_refused(
        "--block",
        "/dev/disk/by-id/through-content",
        "it leads to \"/dev/disk/by-uuid/x\": the content of a disk decides",
    );
    symlink("/dev/md_x", "/dev/disk/by-id/array").unwrap();
    symlink(device, "/dev/md_x").unwrap();
    let errors = is_accepted("--block", "/dev/disk/by-id/array");
    assert!(
        errors.contains("leads to \"/dev/md_x\": the content of disks can decide"),
        "{errors}"
    );
    symlink("/dev/of-vmm/disk", "/dev/disk/by-id/through-vmm").unwrap();
    is_refused(
        "--block",
        "/dev/disk/by-id/through-vmm",
        "belongs to the user 50001",
    );
}

/// The files have the memory of a guest. Nobody but the operator and root decides which ones the VMM gets,
/// and nothing is left after an error.
#[test]
fn only_saved_data_of_the_operator_are_used() {
    if !is_possible() {
        return;
    }
    const GROUP: u32 = 50_099;
    let files = Directory::for_sockets();
    fs::set_permissions(&files.0, fs::Permissions::from_mode(0o755)).unwrap();
    let api = files.0.join("api");
    let parent = files.0.join("parent");
    fs::create_dir(&parent).unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
    give(&parent, OPERATOR);
    let saved = parent.join("saved");
    create_saved(&saved);
    // The shell reads both, so what the VMM gets is usable without access to the names.
    const READ: &str = r#"for argument; do case $argument in ram-fd=*)
        ram=${argument%%,*}; ram=${ram#ram-fd=}; state=${argument#*,state-fd=}
        cat "$DIRECTORY/ram" 2>/dev/null
        cat <&"$ram"; echo; cat <&"$state"; echo; esac; done"#;
    let read = READ.replace("$DIRECTORY", saved.to_str().unwrap());
    let start = || {
        let mut command = launch();
        command.arg(format!("--vmm-user={VMM}:{VMM}"));
        command.arg(format!("--operator-user={OPERATOR}:{OPERATOR}"));
        command.arg("--api").arg(&api).arg("--saved").arg(&saved);
        command.args(NO_LIMITS);
        add_restore(&files, &read, &mut command);
        // The groups of root must not help the operator.
        // SAFETY: the list has this length.
        run(before(&mut command, || {
            check(unsafe { libc::setgroups(1, &GROUP) });
        }))
    };
    let is_accepted = |what: &str| {
        let ended = start();
        let expected = (Some(0), "ram\nstate\n");
        let found = (ended.code, &*ended.output);
        assert_eq!(found, expected, "{what}: {}", ended.errors);
        fs::remove_file(&api).unwrap();
    };
    let is_refused = |expected: &str| {
        let ended = start();
        println!("{}", ended.errors);
        ended.is_refused(1, expected);
        ended.is_refused(1, "docs/launcher.md");
        assert!(!api.exists());
    };
    is_accepted("all of the operator");

    let names = [saved.join("ram"), saved.join("state"), saved.clone()];
    for path in &names {
        // Also not those of root, which the operator could not have saved.
        for owner in [0, VMM, STRANGER] {
            give(path, owner);
            is_refused(&match (path == &saved, owner) {
                (true, 0) => format!(
                    "the directory belongs to the user 0, and not to the operator ({OPERATOR})"
                ),
                (true, _) => format!("belongs to the user {owner}, who could replace"),
                // The operator could not open it either.
                (false, _) => "Permission denied".into(),
            });
        }
        give(path, OPERATOR);
    }
    // With access, the owner is the reason.
    for path in &names[..2] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
        for owner in [0, VMM] {
            give(path, owner);
            is_refused(&format!(
                "belongs to the user {owner}, and not to the operator ({OPERATOR})"
            ));
        }
        give(path, OPERATOR);
        is_accepted("everybody can read them");
    }
    // A directory on the way can belong to root, but not to the VMM.
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
    for (owner, is_possible) in [(0, true), (OPERATOR, true), (VMM, false)] {
        give(&parent, owner);
        match is_possible {
            true => is_accepted("a directory of root or the operator"),
            false => is_refused("belongs to the user 50001, who could replace"),
        }
    }
    // The operator is not in this group, but root is.
    std::os::unix::fs::chown(&parent, Some(0), Some(GROUP)).unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o750)).unwrap();
    is_refused("Permission denied");
    give(&parent, OPERATOR);
    is_accepted("a directory of the operator again");
    // The operator cannot give the VMM what only root can read.
    let secret = files.0.join("secret");
    fs::write(&secret, "secret").unwrap();
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).unwrap();
    for name in ["ram", "state"] {
        let (file, kept) = (saved.join(name), files.0.join("kept"));
        fs::rename(&file, &kept).unwrap();
        symlink(&secret, &file).unwrap();
        is_refused("is a symbolic link");
        fs::remove_file(&file).unwrap();
        fs::hard_link(&secret, &file).unwrap();
        is_refused("Permission denied");
        fs::remove_file(&file).unwrap();
        fs::rename(&kept, &file).unwrap();
    }
    is_accepted("everything is as before");
}

/// A process of the user could take over the new VMM.
#[test]
fn the_user_must_not_have_another_process() {
    if !is_possible() {
        return;
    }
    let start = |hide: Option<&'static std::ffi::CStr>| {
        let mut command = launch();
        command.arg(format!("--vmm-user={VMM}:{VMM}"));
        super::add_shell(command.args(NO_LIMITS), &[]);
        if let Some(options) = hide {
            // SAFETY: the closure only makes system calls. The strings are constants.
            unsafe {
                command.pre_exec(move || {
                    let none = std::ptr::null();
                    check(libc::unshare(libc::CLONE_NEWNS));
                    let flags = libc::MS_REC | libc::MS_PRIVATE;
                    check(libc::mount(none, c"/".as_ptr(), none, flags, none.cast()));
                    let (kind, place) = (c"proc".as_ptr(), c"/proc".as_ptr());
                    let options = options.as_ptr().cast();
                    check(libc::mount(kind, place, kind, 0, options));
                    Ok(())
                });
            }
        }
        run(&mut command)
    };
    State::of(&start(None));
    // Nor is one of its own left, which this process would get instead of the first one of the host.
    let mut command = launch();
    command
        .arg(format!("--vmm-user={VMM}:{VMM}"))
        .args(NO_LIMITS);
    let show = "read children < /proc/$$/task/$$/children; echo \"children: $children\"";
    command.arg("--").arg(system("/bin/sh")).args(["-c", show]);
    let ended = run(before(&mut command, || {
        // SAFETY: the call has no memory operand.
        check(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) });
    }));
    assert_eq!(ended.output, "children: \n", "{}", ended.errors);
    // Another user of the same host does not matter.
    let sleep = |user: u32| {
        let mut command = Command::new("/bin/sleep");
        Vmm(command.arg("1000").uid(user).gid(user).spawn().unwrap())
    };
    let other = sleep(STRANGER);
    State::of(&start(None));

    let mut left = [sleep(VMM), sleep(VMM)];
    let begin = Instant::now();
    let ended = start(None);
    println!("{}", ended.errors);
    assert!(begin.elapsed() >= Duration::from_secs(1));
    ended.is_refused(1, "there are processes of the user of the VMM (50001): ");
    ended.is_refused(
        1,
        "A process in a container can have the same number as user too",
    );
    for left in &left {
        ended.is_refused(1, &left.0.id().to_string());
    }
    assert!(!ended.errors.contains(&other.0.id().to_string()));
    assert!(!ended.errors.contains("sleep"));
    // They have ended, but nobody has waited for them. The kernel still counts them.
    for left in &mut left {
        left.0.kill().unwrap();
    }
    let hidden = "there are processes of the user of the VMM (50001), but /proc does not show them";
    let is_hidden = |ended: Ended| {
        println!("{}", ended.errors);
        ended.is_refused(1, hidden);
    };
    let begin = Instant::now();
    is_hidden(start(None));
    assert!(begin.elapsed() >= Duration::from_secs(1));
    // Those that go away in time are not a problem, whether `/proc` shows them or not.
    for left in [Some(Vec::from(left)), None] {
        let left = left.unwrap_or_else(|| vec![sleep(VMM)]);
        let waiting = thread::spawn(|| {
            thread::sleep(Duration::from_millis(300));
            drop(left);
        });
        State::of(&start(None));
        waiting.join().unwrap();
    }

    // One thread of this process, and `/proc` shows the user of the first one.
    let (send, stop) = std::sync::mpsc::channel::<()>();
    let (ready, is_ready) = std::sync::mpsc::channel();
    let other_thread = thread::spawn(move || {
        // The function of the C library would change all threads.
        // SAFETY: the call has no memory operand.
        check(unsafe { libc::syscall(libc::SYS_setresuid, VMM, VMM, VMM) } as i32);
        ready.send(()).unwrap();
        let _ = stop.recv();
    });
    is_ready.recv().unwrap();
    is_hidden(start(None));
    drop(send);
    other_thread.join().unwrap();
    State::of(&start(None));

    // This process always starts another one and ends, so `/proc` mostly shows none of them.
    let files = Directory::for_sockets();
    let goes_on = files.0.join("goes-on");
    fs::write(&goes_on, "").unwrap();
    fs::set_permissions(&files.0, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::ffi::CString::new(goes_on.to_str().unwrap()).unwrap();
    // SAFETY: the new processes only make system calls, and the path ends with a zero.
    unsafe {
        let first = check(libc::fork());
        if first == 0 {
            libc::setsid();
            if libc::setresgid(VMM, VMM, VMM) == 0 && libc::setresuid(VMM, VMM, VMM) == 0 {
                while libc::access(path.as_ptr(), libc::F_OK) == 0 && libc::fork() == 0 {}
            }
            libc::_exit(0);
        }
        check(libc::waitpid(first, std::ptr::null_mut(), 0));
    }
    let mut without_number = 0;
    for _ in 0..100 {
        let ended = start(None);
        ended.is_refused(1, "there are processes of the user of the VMM (50001)");
        without_number += u32::from(ended.errors.contains("does not show them"));
    }
    println!("{without_number} of 100 without a number");
    fs::remove_file(&goes_on).unwrap();
    wait_for_the_end();
    State::of(&start(None));

    // A process that could trace a child of the program could also change what it says.
    fs::write("/proc/sys/fs/suid_dumpable", "1").unwrap();
    start(None).is_refused(1, "/proc/sys/fs/suid_dumpable is 1");
    for safe in ["2", "0"] {
        fs::write("/proc/sys/fs/suid_dumpable", safe).unwrap();
        State::of(&start(None));
    }

    // The processes of the host, in a new namespace. The number 1 exists in both.
    let mut command = Command::new("/bin/busybox");
    command.args(["unshare", "-p", "-f"]);
    command.arg(env!("CARGO_BIN_EXE_tivisor-launch"));
    command.arg(format!("--vmm-user={VMM}:{VMM}"));
    super::add_shell(command.args(NO_LIMITS), &[]);
    let ended = run(&mut command);
    println!("{}", ended.errors);
    ended.is_refused(1, "/proc shows the processes of another PID namespace");

    State::of(&start(Some(c"")));
    for options in [c"hidepid=1", c"hidepid=2", c"hidepid=4"] {
        let ended = start(Some(options));
        println!("{}", ended.errors);
        ended.is_refused(
            1,
            "it is not known whether a process of the user of the VMM",
        );
        ended.is_refused(1, "which can hide processes");
    }
}

/// A process of the user could stop the child, and without CAP_KILL root cannot simply end it.
#[test]
fn a_child_that_does_not_end_is_killed() {
    if !is_possible() {
        return;
    }
    let files = Directory::for_sockets();
    let api = files.0.join("api");
    fs::set_permissions(&files.0, fs::Permissions::from_mode(0o755)).unwrap();
    let mut command = launch();
    command.arg(format!("--vmm-user={VMM}:{VMM}"));
    command.arg(format!("--operator-user={OPERATOR}:{OPERATOR}"));
    command.arg("--api").arg(&api);
    super::add_shell(command.args(NO_LIMITS), &[]);
    before(&mut command, || {
        const CAP_KILL: libc::c_ulong = 5;
        // SAFETY: the call has no memory operand.
        check(unsafe { libc::prctl(libc::PR_CAPBSET_DROP, CAP_KILL, 0, 0, 0) });
    });
    let begin = Instant::now();
    let (status, errors, was_killed) = trace::with_stopped_child(command);
    println!("{:?}: {errors}", begin.elapsed());
    assert_eq!(status.code(), Some(1), "{errors}");
    assert!(errors.contains("it did not end within 10 seconds"));
    assert!(!errors.contains("may still exist"));
    assert!(was_killed && !api.exists());
}

/// Starts the shell with a filter for these system calls, if the second argument has this value. The VMM
/// keeps the filter.
fn start_with_filter(calls: &[(i64, Option<u32>, u32)]) -> Ended {
    let new = |code, jt, jf, k| {
        let code = code as u16;
        libc::sock_filter { code, jt, jf, k }
    };
    let load = |place| new(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0, place);
    let is = |value, no| new(libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K, 0, no, value);
    let end = |result| new(libc::BPF_RET | libc::BPF_K, 0, 0, result);
    let mut filter = Vec::new();
    for (number, argument, result) in calls {
        let number = *number as u32;
        match argument {
            None => filter.extend([load(0), is(number, 1), end(*result)]),
            Some(value) => {
                let second = std::mem::offset_of!(libc::seccomp_data, args) as u32 + 8;
                filter.extend([load(0), is(number, 3), load(second)]);
                filter.extend([is(*value, 1), end(*result)]);
            }
        }
    }
    filter.push(end(libc::SECCOMP_RET_ALLOW));
    let mut command = launch();
    command.arg(format!("--vmm-user={VMM}:{VMM}"));
    super::add_shell(command.args(NO_LIMITS), &[]);
    run(before(&mut command, move || {
        let program = libc::sock_fprog {
            len: filter.len() as u16,
            filter: filter.as_mut_ptr(),
        };
        let mode = libc::SECCOMP_MODE_FILTER;
        // SAFETY: the kernel only reads the filter.
        check(unsafe { libc::prctl(libc::PR_SET_SECCOMP, mode, &raw const program) });
    }))
}

/// Otherwise a process that `/proc` does not show would not be found.
#[test]
fn a_limit_without_an_effect_is_noticed() {
    if !is_possible() {
        return;
    }
    let limit = Some(libc::RLIMIT_NPROC);
    // The call says that it has worked, but does nothing.
    let ended = start_with_filter(&[(libc::SYS_prlimit64, limit, libc::SECCOMP_RET_ERRNO)]);
    ended.is_refused(
        1,
        "the kernel does not limit the processes of the user of the VMM",
    );
    // The child ends, as if somebody had sent a signal.
    let ended = start_with_filter(&[(libc::SYS_prlimit64, limit, libc::SECCOMP_RET_KILL_PROCESS)]);
    ended.is_refused(
        1,
        "was ended by the signal 31. A process of the same user may be left",
    );
    State::of(&start_with_filter(&[]));
}

/// A filter as in a container, which the VMM keeps.
#[test]
fn a_session_keyring_that_stays_is_told() {
    if !is_possible() {
        return;
    }
    let start = |numbers: &[i64]| {
        let refuse = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;
        let calls: Vec<_> = numbers.iter().map(|n| (*n, None, refuse)).collect();
        start_with_filter(&calls)
    };
    const WARNING: &str = "warning: the VMM keeps the session keyring";
    let ended = start(&[libc::SYS_keyctl, libc::SYS_request_key]);
    State::of(&ended);
    assert_eq!(ended.errors.matches(WARNING).count(), 1, "{}", ended.errors);
    // The VMM could still get a key.
    start(&[libc::SYS_keyctl]).is_refused(1, "cannot use a new session keyring");
    let ended = start(&[]);
    State::of(&ended);
    assert!(!ended.errors.contains(WARNING));
}

/// The table of chapter 4 with the real files, and with a namespace that hides some of them.
#[test]
fn limits_of_real_control_groups_are_found() {
    if !is_possible() {
        return;
    }
    const MOUNT: &str = "/sys/fs/cgroup";
    busybox(&["mount", "-t", "cgroup2", "cgroup2", MOUNT]);
    let write = |name: &str, text: &str| {
        let path = Path::new(MOUNT).join(name);
        fs::write(&path, text).unwrap_or_else(|e| panic!("{path:?}: {e}"));
    };
    write("cgroup.subtree_control", "+memory +pids +cpu");
    fs::create_dir_all(format!("{MOUNT}/outer/vm")).unwrap();
    write("outer/cgroup.subtree_control", "+memory +pids +cpu");

    #[derive(Clone, Copy, PartialEq)]
    enum View {
        Everything,
        /// A new namespace, but the old mount.
        OldMount,
        /// As in a container.
        Namespace,
    }
    let start = |view: View, arguments: &[&str]| {
        let mut command = launch();
        command
            .arg(format!("--vmm-user={VMM}:{VMM}"))
            .args(arguments);
        super::add_shell(&mut command, &[]);
        let members = format!("{MOUNT}/outer/vm/cgroup.procs");
        let mut members = File::options().write(true).open(members).unwrap();
        // SAFETY: the closure only makes system calls. The strings are constants.
        unsafe {
            command.pre_exec(move || {
                members.write_all(b"0")?;
                if view != View::Everything {
                    check(libc::unshare(libc::CLONE_NEWCGROUP | libc::CLONE_NEWNS));
                }
                if view == View::Namespace {
                    let none = std::ptr::null();
                    let flags = libc::MS_REC | libc::MS_PRIVATE;
                    check(libc::mount(none, c"/".as_ptr(), none, flags, none.cast()));
                    let (kind, mount) = (c"cgroup2".as_ptr(), c"/sys/fs/cgroup".as_ptr());
                    check(libc::umount2(mount, libc::MNT_DETACH));
                    check(libc::mount(kind, mount, kind, 0, none.cast()));
                }
                Ok(())
            });
        }
        let ended = run(&mut command);
        println!("{arguments:?}: {}", ended.errors);
        ended
    };
    const NAMES: [&str; 3] = ["memory", "tasks", "cpu"];
    let outside = NAMES.map(|name| ["--limit-set-outside", name]).concat();

    let ended = start(View::Everything, &[]);
    for name in NAMES {
        ended.is_refused(
            1,
            &format!("error: there is no limit for {name}, so this VM"),
        );
    }
    start(View::Everything, &outside).is_refused(1, "also not outside");
    State::of(&start(View::Everything, &NO_LIMITS));

    write("outer/memory.max", "268435456");
    write("outer/vm/pids.max", "50");
    write("outer/cpu.max", "50000 100000");
    let ended = start(View::Everything, &[]);
    State::of(&ended);
    for limit in [
        "memory is \"268435456\" in \"/sys/fs/cgroup/outer/memory.max\"",
        "tasks is \"50\" in \"/sys/fs/cgroup/outer/vm/pids.max\"",
        "cpu is \"50000 100000\" in \"/sys/fs/cgroup/outer/cpu.max\"",
    ] {
        assert!(ended.errors.contains(limit), "{limit}");
    }
    let swap = "warning: memory.swap.max is not 0";
    assert!(ended.errors.contains(swap));
    if Path::new(MOUNT).join("outer/memory.swap.max").exists() {
        write("outer/memory.swap.max", "0");
        assert!(!start(View::Everything, &[]).errors.contains(swap));
    } else {
        println!("NOT TESTED without a warning about swap space, this kernel has no such limit");
    }

    let ended = start(View::Namespace, &[]);
    for name in ["memory", "cpu"] {
        let expected = format!("it is not known whether there is a limit for {name}: \"/sys/fs/");
        ended.is_refused(1, &expected);
        ended.is_refused(1, &format!("use --limit-set-outside {name}"));
    }
    assert!(
        ended
            .errors
            .contains("tasks is \"50\" in \"/sys/fs/cgroup/pids.max\"")
    );
    let ended = start(View::Namespace, &outside);
    State::of(&ended);
    assert!(
        ended
            .errors
            .contains("warning: the limit for memory is not visible here")
    );
    start(View::OldMount, &[])
        .is_refused(1, "this process is not in \"/sys/fs/cgroup/cgroup.procs\"");
}

/// The process ends with the test.
struct Vmm(Child);

impl Drop for Vmm {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn accept(listener: &TcpListener, vmm: &mut Vmm, text: &dyn Fn() -> String) -> TcpStream {
    let start = Instant::now();
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(TIMEOUT)).unwrap();
                stream.set_write_timeout(Some(TIMEOUT)).unwrap();
                return stream;
            }
            Err(e) => assert_eq!(e.kind(), io::ErrorKind::WouldBlock, "{e}"),
        }
        assert_eq!(vmm.0.try_wait().unwrap(), None, "{}", text());
        assert!(start.elapsed() < TIMEOUT, "{}", text());
        thread::sleep(Duration::from_millis(5));
    }
}

/// Runs `tivisor console` in a terminal until it says that it is connected, and leaves it.
fn use_console(mut command: Command) -> (Option<i32>, String) {
    let (mut terminal, mut other) = (0, 0);
    let none = std::ptr::null_mut();
    // SAFETY: the kernel fills both numbers, and the other pointers can be null.
    check(unsafe {
        libc::openpty(
            &raw mut terminal,
            &raw mut other,
            none,
            none.cast(),
            none.cast(),
        )
    });
    // SAFETY: both were just created and have no other owner.
    let (terminal, other) = unsafe { (File::from_raw_fd(terminal), OwnedFd::from_raw_fd(other)) };
    let copy = || Stdio::from(other.try_clone().unwrap());
    command.stdin(copy()).stdout(copy()).stderr(copy());
    // It becomes the terminal of the process.
    // SAFETY: the closure only makes system calls.
    unsafe {
        command.pre_exec(|| {
            check(libc::setsid());
            check(libc::ioctl(0, libc::TIOCSCTTY, 0));
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    drop((command, other));
    let (mut input, mut terminal) = (terminal.try_clone().unwrap(), terminal);
    let mut text = Vec::new();
    let mut has_left = false;
    // The end is an error, when nobody has the other side any more.
    let mut buffer = [0; 4096];
    while let Ok(len @ 1..) = terminal.read(&mut buffer) {
        text.extend(&buffer[..len]);
        if !has_left && String::from_utf8_lossy(&text).contains("connected to the serial port") {
            input.write_all(b"\x1dq").unwrap();
            has_left = true;
        }
    }
    let code = child.wait().unwrap().code();
    (code, String::from_utf8_lossy(&text).into_owned())
}

/// UEFI starts Linux from the block device, and Linux exchanges data with the host. The VMM is a user of
/// its own, another user operates it, and nobody else can.
#[test]
fn linux_runs_with_a_disk_and_a_network() {
    if !is_possible() {
        return;
    }
    let files = Directory::for_sockets();
    let path = |name: &str| files.0.join(name);
    fs::set_permissions(&files.0, fs::Permissions::from_mode(0o755)).unwrap();
    // The names are in the usual files.
    let users = format!("root:x:0:0::/:\nvm:x:{VMM}:{VMM}::/:\nop:x:{OPERATOR}:{OPERATOR}::/:\n");
    fs::write("/etc/passwd", users).unwrap();
    fs::write("/etc/group", format!("kvm:x:{KVM}:op\n")).unwrap();
    std::os::unix::fs::chown("/dev/kvm", Some(0), Some(KVM)).unwrap();
    fs::set_permissions("/dev/kvm", fs::Permissions::from_mode(0o660)).unwrap();

    let tivisor = install("tivisor", &files.0);
    let firmware = concat!(env!("CARGO_MANIFEST_DIR"), "/../../.tmp/firmware/OVMF.fd");
    fs::copy(firmware, path("firmware")).expect("use scripts/build-firmware.sh");
    fs::set_permissions(path("firmware"), fs::Permissions::from_mode(0o644)).unwrap();
    efi::create_linux_disk(
        &path("linux"),
        &boot::kernel(),
        &net_guest::initramfs(),
        // After the device for random numbers and the disk.
        &net_guest::command_line("-- c2"),
    );
    let device = create_block(&path("linux"));
    fs::create_dir_all("/dev/disk/by-id").unwrap();
    symlink(&device, "/dev/disk/by-id/linux").unwrap();
    let tap = create_tap(VMM, libc::IFF_TAP);
    busybox(&["ip", "address", "add", "10.0.0.1/24", "dev", &tap]);
    busybox(&["ip", "link", "set", &tap, "up"]);
    let listener = TcpListener::bind("10.0.0.1:5000").unwrap();
    listener.set_nonblocking(true).unwrap();
    fs::create_dir(path("saved")).unwrap();
    fs::set_permissions(path("saved"), fs::Permissions::from_mode(0o700)).unwrap();
    give(&path("saved"), OPERATOR);

    let api = path("api");
    let launch_with = |arguments: &[&str], program: &[&str]| {
        let mut command = super::launch();
        command.args(["--vmm-user=vm", "--vmm-group=kvm", "--operator-user=op"]);
        command.arg("--api").arg(&api).args(NO_LIMITS);
        command
            .arg(format!("--tap=lan={tap}"))
            .arg("--block=data=/dev/disk/by-id/linux");
        command.args(arguments).arg("--").arg(&tivisor);
        command.args(program).arg("--disk-with=fd=@data");
        command.args(["--nic-with", "mac=52:54:00:12:34:56,mtu=@lan,fd=@lan"]);
        command
    };
    let launch = || {
        let mut command = launch_with(&[], &["run", "--cpus=2", "--memory-mib=512"]);
        command.arg("--firmware").arg(path("firmware"));
        command
    };
    let start = |mut command: Command| {
        command.stdout(File::create(path("output")).unwrap());
        command.stderr(File::create(path("errors")).unwrap());
        Vmm(command.spawn().unwrap())
    };
    let text = || {
        let read = |name| fs::read(path(name)).unwrap();
        String::from_utf8_lossy(&[read("errors"), read("output")].concat()).into_owned()
    };
    let mut vmm = start(launch());
    // Two for each start of Linux, so this includes a restart.
    for _ in 0..3 {
        let stream = accept(&listener, &mut vmm, &text);
        let result = net_guest::exchange(&stream);
        assert!(result.is_ok(), "{result:?}: {}", text());
    }
    // It is the same process, and all of its threads have the user.
    for thread in fs::read_dir(format!("/proc/{}/task", vmm.0.id())).unwrap() {
        let status = fs::read_to_string(thread.unwrap().path().join("status")).unwrap();
        assert!(
            status.contains(&format!("Uid:\t{VMM}\t{VMM}\t{VMM}\t{VMM}\n")),
            "{status}"
        );
    }

    let as_user = |user: u32, group: u32, arguments: &[&str]| {
        let mut command = Command::new(&tivisor);
        command
            .arg(arguments[0])
            .arg("--api")
            .arg(&api)
            .args(&arguments[1..]);
        command.uid(user).gid(group).env("TERM", "xterm");
        command
    };
    let as_operator = |arguments: &[&str]| as_user(OPERATOR, OPERATOR, arguments);
    let status = run(&mut as_operator(&["status"]));
    println!("{}", status.output);
    assert_eq!(status.code, Some(0), "{}", status.errors);
    // The first two cannot connect, and the last one gets no answer.
    for (user, group) in [(STRANGER, STRANGER), (VMM, VMM), (STRANGER, OPERATOR)] {
        for arguments in [&["status"][..], &["pause"], &["terminate"]] {
            let ended = run(&mut as_user(user, group, arguments));
            println!(
                "{user}:{group} {arguments:?}: {:?} {}",
                ended.code, ended.errors
            );
            assert_ne!(ended.code, Some(0));
            assert_eq!(ended.output, "");
        }
        let (code, text) = use_console(as_user(user, group, &["console"]));
        println!("{user}:{group} console: {code:?} {text}");
        assert_ne!(code, Some(0), "{text}");
    }
    let (code, console) = use_console(as_operator(&["console"]));
    assert_eq!(code, Some(0), "{console}");

    let saved = path("saved");
    let save = run(&mut as_operator(&["save", saved.to_str().unwrap()]));
    assert_eq!(save.code, Some(0), "{}", save.errors);
    for name in ["ram", "state"] {
        assert_eq!(fs::metadata(saved.join(name)).unwrap().uid(), OPERATOR);
    }
    let resume = run(&mut as_operator(&["resume"]));
    assert_eq!(resume.code, Some(0), "{}", resume.errors);
    // Whatever was on its way when the VM stopped may have to be sent again.
    let stream = accept(&listener, &mut vmm, &text);
    net_guest::exchange(&stream).unwrap();

    // Another start changes nothing for the VM that runs.
    run(&mut launch()).is_refused(1, "there are processes of the user of the VMM");
    let end = run(&mut as_operator(&["terminate"]));
    assert_eq!(end.code, Some(0), "{}", end.errors);
    assert_eq!(vmm.0.wait().unwrap().code(), Some(0), "{}", text());
    let output = fs::read(path("output")).unwrap();
    let output = String::from_utf8_lossy(&output);
    boot::has_no_problems_with_firmware(&output);
    assert!(
        boot::program_output(&output)
            .matches(net_guest::WORKS)
            .count()
            >= 3,
        "{output}"
    );

    // The VMM could not remove its socket, so the next start needs somebody who does it.
    run(&mut launch()).is_refused(1, "exists already");
    fs::remove_file(&api).unwrap();
    let mut vmm = start(launch());
    let stream = accept(&listener, &mut vmm, &text);
    net_guest::exchange(&stream).unwrap();

    // The operator saves the VM, and the next VMM continues it without access to the files.
    let last = path("last");
    fs::create_dir(&last).unwrap();
    give(&last, OPERATOR);
    let save = run(&mut as_operator(&[
        "save",
        "--terminate",
        last.to_str().unwrap(),
    ]));
    assert_eq!(save.code, Some(0), "{}", save.errors);
    assert_eq!(vmm.0.wait().unwrap().code(), Some(0), "{}", text());
    fs::remove_file(&api).unwrap();
    for name in ["ram", "state"] {
        let mut command = Command::new("/bin/cat");
        let read = run(command.arg(last.join(name)).uid(VMM).gid(VMM));
        assert!(read.errors.contains("Permission denied"), "{}", read.errors);
    }
    let saved = ["--saved", last.to_str().unwrap()];
    let mut vmm = start(launch_with(&saved, &["restore"]));
    let stream = accept(&listener, &mut vmm, &text);
    net_guest::exchange(&stream).unwrap();
    let errors = text();
    assert!(errors.contains("restored the saved VM "), "{errors}");
    let status = run(&mut as_operator(&["status"]));
    assert_eq!(status.code, Some(0), "{}", status.errors);
    let end = run(&mut as_operator(&["terminate"]));
    assert_eq!(end.code, Some(0), "{}", end.errors);
    assert_eq!(vmm.0.wait().unwrap().code(), Some(0), "{}", text());
}
