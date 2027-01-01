//! Starts `tivisor-launch`, mostly with a shell instead of `tivisor` that shows what it has got.
//!
//! The tests in `launch/root.rs` need root, and make changes to the host. They run only in the VM of
//! `scripts/test-on-kernel.sh`, one at a time:
//!
//! ```text
//! TEST_AS_ROOT=1 TEST_NAME=root::NAME scripts/test-on-kernel.sh 6.12
//! ```

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[macro_use]
#[path = "../../tivisor/tests/common/mod.rs"]
mod common;
#[path = "../../tivisor/tests/common/boot.rs"]
mod boot;
#[path = "../../tivisor/tests/common/directory.rs"]
mod directory;
#[path = "../../tivisor/tests/common/efi.rs"]
mod efi;
#[path = "../../tivisor/tests/common/linux_events.rs"]
mod linux_events;
#[path = "../../tivisor/tests/common/net_guest.rs"]
mod net_guest;
#[path = "../../tivisor/tests/common/pass.rs"]
mod pass;
#[path = "../../tivisor/tests/common/remote.rs"]
mod remote;
#[path = "launch/root.rs"]
mod root;
#[path = "../../tivisor/tests/common/stuck.rs"]
mod stuck;
#[path = "launch/trace.rs"]
mod trace;
#[path = "launch/variables.rs"]
mod variables;
#[path = "../../tivisor/tests/common/wait.rs"]
mod wait;

use directory::Directory;

/// Shows the state of the process that replaces `tivisor-launch`, and its arguments.
const SHOW: &str = r#"
for argument; do echo "argument $argument"; done
cat /proc/$$/status /proc/$$/limits
# The shell had this directory open for a moment, and it is in the list too.
for file in /proc/$$/fd/*; do [ -L "$file" ] || continue; printf 'file %s ' "${file##*/}"; readlink "$file"
sed -n "s/^flags:/flags/p" "/proc/$$/fdinfo/${file##*/}"; done
echo "directory $(readlink /proc/$$/cwd)"
echo "network $(readlink /proc/$$/ns/net)"
echo "memory $(cat /proc/$$/oom_score_adj)"
sed 's/^/key /' /proc/keys
sed 's/^/variable /; s/\x00$//; s/\x00/\nvariable /g' /proc/$$/environ
"#;

/// The end of `tivisor-variables`: as for the real one, when nobody has the other sides of its two
/// connections any more. Their numbers are the last of the arguments, with the name of an option between them.
const UNTIL_THE_END: &str =
    "while [ $# -gt 3 ]; do shift; done; cat <&$1; connection=$3; cat <&$connection";

/// Instead of `tivisor-variables`: shows its state in this file, and ends like the real one.
fn show_service(state: &Path) -> String {
    format!("({SHOW}) >{}\n{UNTIL_THE_END}", state.display())
}

/// Creates a program that is a script for the shell, which gets the arguments after the first one, such as
/// `restore`.
///
/// Another process writes it. A file that is open for writing cannot run, and the children of other tests
/// can have the files of this process open for a moment.
fn write_script(path: &Path, script: &str) {
    let code = path.with_extension("code");
    // The first shell has this file open and sets a variable, and the second one has neither.
    let start = format!(
        "#!/bin/sh\nshift; unset PWD; exec /bin/sh -c \"$(/bin/cat {})\" show \"$@\"\n",
        code.display()
    );
    for (path, text) in [(&*code, script), (path, &start)] {
        write_program(path, text);
    }
}

/// The same for any text.
fn write_program(path: &Path, text: &str) {
    let write = "rm -f \"$1\" && printf %s \"$2\" >\"$1\" && chmod 755 \"$1\"";
    let path = path.to_str().unwrap();
    must_run("/bin/sh", &["-c", write, "write", path, text]);
}

/// Nothing to do with limits.
const NO_LIMITS: [&str; 6] = [
    "--no-limit",
    "memory",
    "--no-limit",
    "tasks",
    "--no-limit",
    "cpu",
];

fn is_root() -> bool {
    // SAFETY: the call has no operands.
    unsafe { libc::geteuid() == 0 }
}

/// Without the variables of the test.
fn launch() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor-launch"));
    command.env_clear();
    command
}

/// Without root, and without limits.
fn launch_as_same_user() -> Command {
    let mut command = launch();
    command.args(["--same-user", "--share-network"]);
    command.args(NO_LIMITS);
    command
}

/// A program of the system by its path without links, because `/bin` is often one, which is refused.
fn system(program: &str) -> PathBuf {
    fs::canonicalize(program).unwrap()
}

/// The shell gets `arguments` after those of its own.
fn add_shell(command: &mut Command, arguments: &[&str]) {
    command.arg("--").arg(system("/bin/sh"));
    command.args(["-c", SHOW, "show"]);
    command.args(arguments);
}

struct Ended {
    code: Option<i32>,
    output: String,
    errors: String,
}

/// Also waits for all processes that have the output, so none is left.
fn run(command: &mut Command) -> Ended {
    let output = command.stdin(Stdio::null()).output().unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    Ended {
        code: output.status.code(),
        output: text(output.stdout),
        errors: text(output.stderr),
    }
}

impl Ended {
    /// The start was refused, and the other program did not run.
    #[track_caller]
    fn is_refused(&self, code: i32, expected: &str) {
        let Self { output, errors, .. } = self;
        assert_eq!((self.code, &**output), (Some(code), ""), "{errors}");
        assert!(errors.contains(expected), "{expected:?} is not in {errors}");
        assert!(
            errors.lines().all(|l| l.starts_with("tivisor-launch: ")),
            "{errors}"
        );
    }
}

/// What the shell has shown.
#[derive(Debug, Clone, PartialEq, Eq)]
struct State {
    arguments: Vec<String>,
    /// Some lines of `/proc/PID/status`, with single spaces.
    status: Vec<String>,
    core: String,
    /// `RLIMIT_AS`.
    memory_limit: String,
    /// The numbers of the open files and what they are, without the numbers of objects in the kernel.
    /// Those after the standard streams are `#3`, `#4` and so on, here and in the arguments, where they
    /// are alone or follow `fd=`.
    files: Vec<String>,
    /// How they were opened, in octal.
    flags: Vec<String>,
    directory: String,
    /// Whether it is in the network namespace of the test.
    has_network: bool,
    /// `oom_score_adj`.
    memory: String,
    variables: Vec<String>,
}

const STATUS: [&str; 10] = [
    "Umask",
    "Uid",
    "Gid",
    "Groups",
    "SigIgn",
    "CapInh",
    "CapPrm",
    "CapEff",
    "CapAmb",
    "NoNewPrivs",
];

impl State {
    #[track_caller]
    fn of(ended: &Ended) -> Self {
        assert_eq!(ended.code, Some(0), "{}", ended.errors);
        let all = |start: &str| -> Vec<String> {
            let lines = ended.output.lines();
            let lines = lines.filter_map(|line| line.strip_prefix(start));
            lines.map(str::to_owned).collect()
        };
        let spaces = |line: &str| line.split_whitespace().collect::<Vec<_>>().join(" ");
        let status = STATUS.map(|name| {
            let line = all(&format!("{name}:"));
            assert_eq!(line.len(), 1, "{name}: {}", ended.output);
            format!("{name} {}", spaces(&line[0])).trim_end().to_owned()
        });
        let mut arguments = all("argument ");
        // The shell sorts the numbers as text.
        let mut opened: Vec<_> = all("file ").into_iter().zip(all("flags")).collect();
        assert_eq!(opened.len(), all("file ").len());
        opened.sort_by_key(|(file, _)| {
            let number = file.split(' ').next();
            number.unwrap().parse::<u32>().unwrap()
        });
        let (mut files, flags): (Vec<_>, Vec<_>) = opened.into_iter().unzip();
        for (at, file) in files.iter_mut().enumerate().skip(3) {
            let (number, kind) = file.split_once(' ').unwrap();
            for argument in &mut arguments {
                if argument == number {
                    *argument = format!("#{at}");
                    continue;
                }
                let options = argument
                    .split(',')
                    .map(|option| match option.split_once("fd=") {
                        Some((name, value)) if value == number => format!("{name}fd=#{at}"),
                        _ => option.to_owned(),
                    });
                *argument = options.collect::<Vec<_>>().join(",");
            }
            *file = format!("#{at} {kind}");
        }
        let files = files.into_iter();
        Self {
            arguments,
            status: status.into(),
            core: spaces(&all("Max core file size")[0]),
            memory_limit: spaces(&all("Max address space")[0]),
            files: files
                .map(|file| file.split(":[").next().unwrap().to_owned())
                .collect(),
            flags: flags.iter().map(|flags| spaces(flags)).collect(),
            directory: all("directory ")[0].clone(),
            has_network: all("network ")[0]
                == fs::read_link("/proc/self/ns/net")
                    .unwrap()
                    .to_str()
                    .unwrap(),
            memory: all("memory ")[0].clone(),
            // The shell itself cannot change these.
            variables: all("variable "),
        }
    }

    /// From a program that is no VMM.
    #[track_caller]
    fn of_output(output: &str) -> Self {
        Self::of(&Ended {
            code: Some(0),
            output: output.into(),
            errors: String::new(),
        })
    }

    /// With the files in the order of the arguments. A number that stayed in use in the launcher, which ends
    /// with it, changes their own order, but not what the program gets.
    fn in_order_of_arguments(mut self) -> Self {
        let (files, flags) = (self.files.split_off(3), self.flags.split_off(3));
        let mut files: Vec<_> = files.into_iter().zip(flags).collect();
        let mut next = 3;
        for argument in &mut self.arguments {
            let parts = argument.split(',').map(|part| {
                let Some((name, _)) = part.split_once('#') else {
                    return part.to_owned();
                };
                let number = format!("{} ", &part[name.len()..]);
                let at = files.iter().position(|(file, _)| file.starts_with(&number));
                let (file, flags) = files.remove(at.expect("every file has one argument"));
                self.files
                    .push(format!("#{next} {}", &file[number.len()..]));
                self.flags.push(flags);
                next += 1;
                format!("{name}#{}", next - 1)
            });
            *argument = parts.collect::<Vec<_>>().join(",");
        }
        assert!(files.is_empty(), "{files:?}");
        self
    }

    fn status(&self, name: &str) -> &str {
        let line = self.status.iter().find(|line| line.starts_with(name));
        line.unwrap()[name.len()..].trim_start()
    }
}

/// The groups, the ambient privileges and so on: every line of the table in 3.3 that does not need
/// root. `root::nothing_of_root_is_left` has the others.
#[test]
fn nothing_else_gets_to_the_vmm() {
    if is_root() {
        println!("NOT TESTED, root cannot use --same-user");
        return;
    }
    let files = Directory::for_sockets();
    let api = files.0.join("api");
    let secret = fs::File::open("/dev/zero").unwrap();
    let mut command = launch_as_same_user();
    command.arg("--api").arg(&api);
    add_shell(&mut command, &["a b", "--disk=x"]);
    command.current_dir(&files.0);
    command.env("SECRET", "1").env("LD_LIBRARY_PATH", "/x");
    command.env("MALLOC_ARENA_MAX", "2");
    command.env("GLIBC_TUNABLES", "glibc.malloc.arena_max=3");
    for number in [3, 4, 77] {
        pass::pass(&mut command, &secret, number);
    }
    // SAFETY: the closure only makes system calls.
    unsafe {
        command.pre_exec(|| {
            libc::umask(0);
            Ok(())
        });
    }
    let ended = run(&mut command);
    let state = State::of(&ended);
    println!("{}", ended.errors);
    assert_eq!(state.arguments, ["a b", "--disk=x", "--api-fd", "#3"]);
    for name in ["CapInh", "CapPrm", "CapEff", "CapAmb"] {
        assert_eq!(state.status(name), "0000000000000000");
    }
    assert_eq!(state.status("NoNewPrivs"), "1");
    assert_eq!(state.status("Umask"), "0077");
    assert_eq!(state.core, "0 0 bytes");
    assert_eq!(
        state.files,
        ["0 /dev/null", "1 pipe", "2 pipe", "#3 socket"]
    );
    assert_eq!(Path::new(&state.directory), files.0);
    let variables = [
        "GLIBC_TUNABLES=glibc.malloc.arena_max=3",
        "MALLOC_ARENA_MAX=2",
    ];
    assert_eq!(state.variables, variables);
    assert!(state.has_network);
    let socket = fs::metadata(&api).unwrap();
    assert!(socket.file_type().is_socket());
    assert_eq!(socket.permissions().mode() & 0o777, 0o600);

    for warning in [
        "warning: the VMM has the same user as whoever has started it",
        "warning: the VMM can use the network of the host",
    ] {
        assert_eq!(ended.errors.matches(warning).count(), 1, "{warning}");
    }
}

/// Which signals are blocked or ignored is up to whoever starts the VM, except for `SIGPIPE`, which every
/// Rust program ignores.
#[test]
fn the_signals_stay_as_they_were() {
    if is_root() {
        println!("NOT TESTED, root cannot use --same-user");
        return;
    }
    let mut command = launch_as_same_user();
    // The shell would change them itself.
    command.arg("--").arg(system("/bin/cat"));
    command.arg("/proc/self/status");
    // SAFETY: the closure only makes system calls, and the set is initialized by the first one.
    unsafe {
        command.pre_exec(|| {
            let mut set = std::mem::zeroed();
            libc::sigemptyset(&raw mut set);
            libc::sigaddset(&raw mut set, libc::SIGUSR2);
            libc::sigprocmask(libc::SIG_SETMASK, &raw const set, std::ptr::null_mut());
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
            // The program has to wait for a child nevertheless.
            libc::signal(libc::SIGCHLD, libc::SIG_IGN);
            Ok(())
        });
    }
    let ended = run(&mut command);
    let bits = |name| {
        let mut lines = ended.output.lines();
        let line = lines
            .find_map(|line| line.strip_prefix(name))
            .expect(&ended.errors);
        u64::from_str_radix(line.trim_start(), 16).unwrap()
    };
    let bit = |signal: i32| 1 << (signal - 1);
    assert_eq!(bits("SigBlk:"), bit(libc::SIGUSR2));
    let own = bit(libc::SIGHUP) | bit(libc::SIGPIPE) | bit(libc::SIGCHLD);
    assert_eq!(bits("SigIgn:") & own, own);
}

#[test]
fn without_root_less_has_to_be_wanted() {
    if is_root() {
        for separate in [&["--same-user"][..], &["--same-user", "--share-network"]] {
            let mut command = launch();
            add_shell(command.args(separate), &[]);
            run(&mut command).is_refused(2, "--same-user cannot be used as root");
        }
        return;
    }
    for arguments in [
        &["--vmm-user=1:1"][..],
        &["--vmm-user=1:1", "--share-network"],
        &["--same-user"],
    ] {
        let mut command = launch();
        add_shell(command.args(NO_LIMITS).args(arguments), &[]);
        run(&mut command).is_refused(2, "--same-user and --share-network are necessary");
    }
}

#[test]
fn wrong_arguments_have_their_own_exit_code() {
    let ended = run(launch().arg("--what"));
    ended.is_refused(2, "error: there is no argument \"--what\"");
    assert!(ended.errors.contains("see tivisor-launch --help"));
    for (argument, expected) in [("--help", "Usage:"), ("--version", "tivisor-launch 0.")] {
        let ended = run(launch().arg(argument));
        assert_eq!((ended.code, &*ended.errors), (Some(0), ""));
        assert!(ended.output.contains(expected));
    }
    // Nobody has to read the messages.
    let mut command = launch();
    let status = command
        .arg("--what")
        .stderr(fs::File::open("/dev/null").unwrap())
        .status();
    assert_eq!(status.unwrap().code(), Some(2));
}

/// The limits of whoever runs the test are not known. But it is certain that nothing starts without one.
#[test]
fn a_start_needs_limits_or_an_exception() {
    if is_root() {
        println!("NOT TESTED, root cannot use --same-user");
        return;
    }
    let mut command = launch();
    command.args(["--same-user", "--share-network"]);
    add_shell(&mut command, &[]);
    let ended = run(&mut command);
    println!("{}", ended.errors);
    let found = |resource: &str| {
        let limit = format!("tivisor-launch: the limit for {resource} is \"");
        ended.errors.contains(&limit)
    };
    match ["memory", "tasks", "cpu"]
        .iter()
        .all(|resource| found(resource))
    {
        true => assert_eq!(ended.code, Some(0)),
        false => ended.is_refused(1, "limit for "),
    }
}

/// After an end, the socket stays there. The next start changes nothing, and tells what to do.
#[test]
fn a_socket_that_exists_is_never_removed() {
    if is_root() {
        println!("NOT TESTED, root cannot use --same-user");
        return;
    }
    let files = Directory::for_sockets();
    let api = files.0.join("api");
    let start = || {
        let mut command = launch_as_same_user();
        command.arg("--api").arg(&api);
        add_shell(&mut command, &[]);
        run(&mut command)
    };
    State::of(&start());
    let check = || {
        let before = fs::symlink_metadata(&api).unwrap();
        let ended = start();
        ended.is_refused(1, "exists already. Remove it (rm ");
        for part in [
            "only when no process of this VM is left",
            "\\\"populated 0\\\"",
            "A connection that fails, a free lock, or a service that has failed does not show that",
        ] {
            assert!(
                ended.errors.contains(&part.replace('\\', "")),
                "{}",
                ended.errors
            );
        }
        use std::os::unix::fs::MetadataExt;
        assert_eq!(fs::symlink_metadata(&api).unwrap().ino(), before.ino());
    };
    check();
    fs::remove_file(&api).unwrap();
    State::of(&start());

    // The same for everything else with this name.
    fs::remove_file(&api).unwrap();
    std::os::unix::fs::symlink("nowhere", &api).unwrap();
    check();
    fs::remove_file(&api).unwrap();
    let listener = UnixListener::bind(&api).unwrap();
    check();
    drop(listener);
    check();
    fs::remove_file(&api).unwrap();
    fs::write(&api, "").unwrap();
    check();
}

#[test]
fn a_socket_needs_a_safe_place() {
    if is_root() {
        println!("NOT TESTED, root cannot use --same-user");
        return;
    }
    let files = Directory::for_sockets();
    let start = |path: &Path| {
        let mut command = launch_as_same_user();
        command.arg("--api").arg(path);
        add_shell(&mut command, &[]);
        run(&mut command)
    };
    let long = files.0.join("a".repeat(108));
    for (path, expected) in [
        (
            Path::new("/tmp/tivisor-launch-test"),
            "other users can create files",
        ),
        (Path::new("api"), "write an absolute path"),
        (&*long, "can only have 107 bytes"),
        (&files.0.join("missing/api"), "No such file"),
    ] {
        start(path).is_refused(1, expected);
    }
    // The longest one that clients can use.
    let len = 107 - files.0.as_os_str().len() - 1;
    let longest = files.0.join("a".repeat(len));
    State::of(&start(&longest));
    assert!(longest.exists());

    // This one would give its own group to the socket.
    let directory = files.0.join("group");
    fs::create_dir(&directory).unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o777)).unwrap();
    start(&directory.join("api")).is_refused(1, "other users can write to");
}

/// The permissions of the socket would look right.
#[test]
fn a_directory_must_not_give_an_access_control_list() {
    if is_root() {
        println!("NOT TESTED, root cannot use --same-user");
        return;
    }
    let files = Directory::for_sockets();
    if !set_default_list(&files.0, 50_001) {
        println!("NOT TESTED, /tmp has no access control lists");
        return;
    }
    let api = files.0.join("api");
    let mut command = launch_as_same_user();
    command.arg("--api").arg(&api);
    add_shell(&mut command, &[]);
    run(&mut command).is_refused(1, "it got an access control list");
    assert!(!api.exists());
}

/// Every new file in the directory gives this user all permissions. Returns false if the file system
/// cannot do that.
fn set_default_list(directory: &Path, user: u32) -> bool {
    // `linux/posix_acl_xattr.h`: the version, and then a tag, the permissions and an ID for each entry.
    let mut list = 2_u32.to_le_bytes().to_vec();
    let none = u32::MAX;
    for (tag, permissions, id) in [
        (0x01_u16, 7_u16, none),
        (0x02, 7, user),
        (0x04, 7, none),
        (0x10, 7, none),
        (0x20, 0, none),
    ] {
        list.extend(tag.to_le_bytes());
        list.extend(permissions.to_le_bytes());
        list.extend(id.to_le_bytes());
    }
    let path = std::ffi::CString::new(directory.to_str().unwrap()).unwrap();
    let name = c"system.posix_acl_default";
    // SAFETY: the strings end with a zero, and the kernel reads only the list.
    let result = unsafe {
        libc::setxattr(
            path.as_ptr(),
            name.as_ptr(),
            list.as_ptr().cast(),
            list.len(),
            0,
        )
    };
    let error = io::Error::last_os_error();
    let is_possible = result == 0 || error.raw_os_error() != Some(libc::EOPNOTSUPP);
    assert!(result == 0 || !is_possible, "{error}");
    is_possible
}

/// The program is tried before anything is created.
#[test]
fn a_program_that_cannot_run_leaves_nothing() {
    if is_root() {
        println!("NOT TESTED, root cannot use --same-user");
        return;
    }
    let files = Directory::for_sockets();
    let api = files.0.join("api");
    let program = files.0.join("program");
    let start = |program: &Path| {
        let mut command = launch_as_same_user();
        command.arg("--api").arg(&api).arg("--").arg(program);
        run(&mut command)
    };
    start(&program).is_refused(1, "No such file");
    fs::write(&program, "no program").unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o644)).unwrap();
    start(&program).is_refused(1, "the user of the VMM cannot run");
    // Only `execve` itself notices this.
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    start(&program).is_refused(1, "cannot start \"/tmp/");
    assert!(!api.exists());
}

/// Whoever could replace the program would get all that the VMM gets. This is refused before anything else
/// happens. `root::variables::only_its_own_user_can_change_the_process_and_the_store` has other owners.
#[test]
fn a_program_that_others_can_change_is_refused() {
    if is_root() {
        println!("NOT TESTED, root cannot use --same-user");
        return;
    }
    let files = Directory::for_sockets();
    let path = |name: &str| files.0.join(name);
    let set_mode = |name: &str, mode| {
        fs::set_permissions(path(name), fs::Permissions::from_mode(mode)).unwrap();
    };
    for name in ["parent", "parent/bin", "open"] {
        fs::create_dir(path(name)).unwrap();
        set_mode(name, 0o755);
    }
    for name in ["parent/bin/tivisor", "open/tivisor"] {
        write_program(&path(name), "#!/bin/sh\necho runs\n");
    }
    set_mode("open", 0o775);
    let link = std::os::unix::fs::symlink::<PathBuf, PathBuf>;
    link(path("parent/bin"), path("link")).unwrap();
    link("tivisor".into(), path("parent/bin/good")).unwrap();
    link(path("open/tivisor"), path("parent/bin/bad")).unwrap();

    let start = |program: &str, api: &str| {
        let mut command = launch_as_same_user();
        command.arg("--api").arg(path(api));
        run(command.arg("--").arg(path(program)))
    };
    // Nothing would be created here. So a later check would have another message.
    fs::write(path("used"), "").unwrap();
    let is_refused = |program: &str, expected: &str| {
        let ended = start(program, "used");
        ended.is_refused(1, expected);
        for part in [
            "as the program of the VMM: ",
            "See \"Install the programs\" in docs/launcher.md",
        ] {
            ended.is_refused(1, part);
        }
        // Whether that is right depends on what the user wants, and root could follow a link with it.
        assert!(!ended.errors.contains("chmod") && !ended.errors.contains("chown"));
    };
    let is_accepted = |program: &str| {
        let ended = start(program, "api");
        assert_eq!(
            (ended.code, &*ended.output),
            (Some(0), "runs\n"),
            "{}",
            ended.errors
        );
        fs::remove_file(path("api")).unwrap();
    };

    let program = "parent/bin/tivisor";
    is_accepted(program);
    is_accepted("parent/bin/good");
    // Also if the VMM could not run it.
    for mode in [0o775, 0o757, 0o664] {
        set_mode(program, mode);
        is_refused(program, "can be changed by other users");
        is_refused("parent/bin/good", "can be changed by other users");
    }
    set_mode(program, 0o755);
    for name in ["parent", "parent/bin"] {
        for mode in [0o775, 0o757] {
            set_mode(name, mode);
            is_refused(program, "other users can write to the directory");
        }
        set_mode(name, 0o755);
    }
    // As in /tmp: others can create files, but not replace those of this user.
    set_mode("parent", 0o1777);
    is_accepted(program);
    set_mode("parent", 0o755);
    set_mode("parent/bin", 0o1777);
    is_refused(program, "other users can create files in the directory");
    set_mode("parent/bin", 0o755);

    is_refused("link/tivisor", "Write the path without links");
    is_refused("parent/bin/bad", "other users can write to the directory");
    is_refused("parent/bin", "is not a regular file");
    is_refused("parent/bin/missing", "No such file");
    is_accepted(program);
}

/// The same with every failure of every system call, and with a kill at each of them (9.3 and 9.4).
#[test]
fn a_failure_at_any_time_leaves_nothing_unknown() {
    if is_root() {
        println!("NOT TESTED, see root::a_failure_at_any_time_leaves_nothing_unknown");
        return;
    }
    let files = variables::Files::new();
    trace::every_failure(&files.api(), &files.state(), &|| files.launch());
}

/// Copies a real program into this directory, as after an installation.
fn install(name: &str, directory: &Path) -> PathBuf {
    let from = Path::new(env!("CARGO_BIN_EXE_tivisor-launch")).with_file_name(name);
    let program = directory.join(name);
    fs::copy(&from, &program).unwrap_or_else(|e| panic!("{from:?}: {e}; use cargo build"));
    // The umask of the build can let the group write to it, which is refused.
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    program
}

fn give(path: &Path, user: u32) {
    std::os::unix::fs::chown(path, Some(user), Some(user)).unwrap();
}

/// Only for something that must work.
#[track_caller]
fn must_run(program: impl AsRef<OsStr>, arguments: &[&str]) {
    let output = Command::new(program).args(arguments).output().unwrap();
    assert!(output.status.success(), "{arguments:?}: {output:?}");
}

/// Only for something that has gone wrong, also on a busy host.
const TIMEOUT: Duration = Duration::from_secs(300);

#[track_caller]
fn wait_until(what: &str, mut is_true: impl FnMut() -> bool) {
    let start = Instant::now();
    while !is_true() {
        assert!(start.elapsed() < TIMEOUT, "not true in time: {what}");
        thread::sleep(Duration::from_millis(2));
    }
}

#[track_caller]
fn check(result: libc::c_int) -> libc::c_int {
    assert!(result >= 0, "{}", io::Error::last_os_error());
    result
}
