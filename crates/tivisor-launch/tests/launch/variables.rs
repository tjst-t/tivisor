//! `tivisor-variables` as a child of `tivisor-launch`, without root. The programs are scripts.
//!
//! `root::nothing_of_root_is_left` and `root_variables.rs` have what needs root.

use super::*;

/// What the scripts need.
pub struct Files(pub Directory);

impl Files {
    /// Both programs show their state.
    pub fn new() -> Self {
        let files = Self(Directory::for_sockets());
        let store = files.path("store");
        fs::create_dir(&store).unwrap();
        fs::set_permissions(&store, fs::Permissions::from_mode(0o700)).unwrap();
        files.set_vmm(SHOW);
        files.set_service(&show_service(&files.state()));
        files
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.0.join(name)
    }

    pub fn api(&self) -> PathBuf {
        self.path("api")
    }

    /// Of `tivisor-variables`.
    pub fn state(&self) -> PathBuf {
        self.path("state")
    }

    fn set_vmm(&self, script: &str) {
        write_script(&self.path("tivisor"), script);
    }

    fn set_service(&self, script: &str) {
        write_script(&self.path("tivisor-variables"), script);
    }

    pub fn launch(&self) -> Command {
        self.launch_with(&self.path("store"), &self.path("tivisor"))
    }

    fn launch_with(&self, store: &Path, program: &Path) -> Command {
        let mut command = launch_as_same_user();
        command.arg("--api").arg(self.api());
        command.arg("--variables").arg(store);
        command.arg("--").arg(program).arg("run");
        command
    }
}

/// The lines of the tables in 3.3 for `tivisor-variables` that are the same for every user.
pub fn has_what_every_user_gets(state: &State) {
    for name in ["CapInh", "CapPrm", "CapEff", "CapAmb"] {
        assert_eq!(state.status(name), "0000000000000000");
    }
    assert_eq!(state.status("NoNewPrivs"), "1");
    assert_eq!(state.status("Umask"), "0077");
    assert_eq!(state.core, "0 0 bytes");
    assert_eq!(state.memory_limit, "67108864 67108864 bytes");
    assert_eq!(state.directory, "/");
    assert!(state.variables.is_empty(), "{:?}", state.variables);
}

#[test]
fn nothing_else_gets_to_the_uefi_variables() {
    if is_root() {
        println!("NOT TESTED, root cannot use --same-user");
        return;
    }
    let files = Files::new();
    let secret = fs::File::open("/dev/zero").unwrap();
    let mut command = files.launch();
    command.current_dir(&files.0.0);
    command.env("SECRET", "1").env("MALLOC_ARENA_MAX", "2");
    for number in [3, 4, 77] {
        pass::pass(&mut command, &secret, number);
    }
    let ended = run(&mut command);
    let vmm = State::of(&ended);
    println!("{}", ended.errors);
    let expected = ["--variables-with", "renew-fd=#5,fd=#4", "--api-fd", "#3"];
    assert_eq!(vmm.arguments, expected);
    assert_eq!(vmm.files[3..], ["#3 socket", "#4 socket", "#5 socket"]);
    assert_eq!(vmm.memory_limit, "unlimited unlimited bytes");
    assert_eq!(Path::new(&vmm.directory), files.0.0);

    let service = State::of_output(&fs::read_to_string(files.state()).unwrap());
    let store = files.path("store");
    assert_eq!(
        service.arguments,
        [store.to_str().unwrap(), "--fd", "#3", "--control-fd", "#4"]
    );
    assert_eq!(
        service.files,
        ["0 /dev/null", "1 pipe", "2 pipe", "#3 socket", "#4 socket"]
    );
    has_what_every_user_gets(&service);
    assert!(service.has_network);
}

/// All of them, also what the other scripts do not see. `keep` has to get what is for its first child.
#[test]
fn the_process_gets_these_arguments() {
    if is_root() {
        println!("NOT TESTED, root cannot use --same-user");
        return;
    }
    let files = Files::new();
    let store = files.path("store");
    let list = files.path("arguments");
    write_program(
        &files.path("tivisor-variables"),
        &format!("#!/bin/sh\necho \"$*\" >{}\n", list.display()),
    );
    // It ends before the VMM is asked, so the files are complete.
    write_program(&files.path("broken"), "no program");
    for (what, flags) in [
        ("run", [].as_slice()),
        ("restore", ["--for-restore"].as_slice()),
        ("restore", ["--for-restore", "--new-store"].as_slice()),
    ] {
        let mut command = launch_as_same_user();
        command.arg("--variables").arg(&store).args(flags);
        command.arg("--").arg(files.path("broken")).arg(what);
        run(&mut command).is_refused(1, "Exec format error");
        let expected = [&["keep", store.to_str().unwrap()], flags]
            .concat()
            .join(" ");
        let arguments = fs::read_to_string(&list).unwrap();
        let (given, connections) = arguments.split_once(" --fd ").unwrap();
        assert_eq!(given, expected);
        assert!(connections.contains(" --control-fd "), "{connections}");
    }
}

/// As for the VMM in `the_signals_stay_as_they_were`.
#[test]
fn the_signals_of_the_process_stay_as_they_were() {
    if is_root() {
        println!("NOT TESTED, root cannot use --same-user");
        return;
    }
    let files = Files::new();
    // A shell would change them itself. The other arguments are files that do not exist.
    let script = "#!/usr/bin/env -S /bin/grep --no-messages Sig /proc/self/status --\n";
    for name in ["tivisor", "tivisor-variables"] {
        write_program(&files.path(name), script);
    }
    let mut command = files.launch();
    let ignore = || {
        // SAFETY: the calls have no memory operand.
        unsafe {
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
            libc::signal(libc::SIGCHLD, libc::SIG_IGN);
        }
        Ok(())
    };
    // SAFETY: the closure only makes system calls.
    unsafe { command.pre_exec(ignore) };
    let ended = run(&mut command);
    let lines = ended.output.lines();
    let ignored: Vec<_> = lines
        .filter_map(|line| line.strip_prefix("/proc/self/status:SigIgn:"))
        .map(|bits| u64::from_str_radix(bits.trim(), 16).unwrap())
        .collect();
    assert_eq!(ignored.len(), 2, "{}{}", ended.output, ended.errors);
    let expected = [libc::SIGHUP, libc::SIGPIPE, libc::SIGCHLD];
    let expected: u64 = expected.iter().map(|signal| 1 << (signal - 1)).sum();
    assert!(ignored.iter().all(|found| found & expected == expected));
}

/// The table of 9.3. The process says itself when it ends, and the exit code comes only after that.
#[test]
fn a_failed_start_waits_until_nothing_is_left() {
    if is_root() {
        println!("NOT TESTED, root cannot use --same-user");
        return;
    }
    let files = Files::new();
    let ended_file = files.path("ended");
    let service = |before_the_end: &str| {
        files.set_service(&format!(
            "{UNTIL_THE_END}\n{before_the_end}\necho 1 >{}",
            ended_file.display()
        ));
    };
    let has_ended = || fs::remove_file(&ended_file).is_ok();

    for before_the_end in ["", "sleep 2"] {
        service(before_the_end);
        let mut command = launch_as_same_user();
        command.arg("--api").arg(files.api());
        command.arg("--variables").arg(files.path("store"));
        command.arg("--block=x=/dev/null").arg("--");
        command.arg(files.path("tivisor"));
        run(command.args(["run", "--disk-with", "fd=@x"])).is_refused(1, "is not a block device");
        assert!(has_ended() && !files.api().exists());

        // The last step. Without root, the socket can still be removed.
        write_program(&files.path("broken"), "no program");
        let ended = run(&mut files.launch_with(&files.path("store"), &files.path("broken")));
        ended.is_refused(1, "Exec format error");
        assert!(has_ended() && !files.api().exists());
    }

    // Whoever starts this can ignore the ends of children, but this one has to see them. The last service
    // still takes two seconds, so that this does not depend on who is faster.
    let mut command = files.launch_with(&files.path("store"), &files.path("broken"));
    let ignore = || {
        // SAFETY: the call has no memory operand.
        unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) };
        Ok(())
    };
    // SAFETY: the closure only makes a system call.
    unsafe { command.pre_exec(ignore) };
    run(&mut command).is_refused(1, "Exec format error");
    assert!(has_ended() && !files.api().exists());

    // The other program cannot start.
    write_program(&files.path("tivisor-variables"), "no program");
    let ended = run(&mut files.launch());
    ended.is_refused(1, "/tivisor-variables\": Exec format error");
    ended.is_refused(1, "error: tivisor-variables was not started");
    assert!(!files.api().exists());

    // One that has ended before is no problem either. The VMM then finds nobody.
    files.set_service("");
    State::of(&run(&mut files.launch()));
}

/// `keep` is the only one who knows whether its child has ended, and says it with the exit code (9.3).
#[test]
fn the_exit_code_tells_whether_a_process_is_left() {
    if is_root() {
        println!("NOT TESTED, root cannot use --same-user");
        return;
    }
    let files = Files::new();
    write_program(&files.path("broken"), "no program");
    let launch = || {
        let _ = fs::remove_file(files.api());
        run(&mut files.launch_with(&files.path("store"), &files.path("broken")))
    };
    for (end, why) in [
        ("exit 0", None),
        ("exit 1", None),
        ("exit 2", None),
        ("exit 3", Some("has ended with the exit code 3")),
        ("exit 101", Some("has ended with the exit code 101")),
        ("kill -9 $$", Some("was ended by the signal 9")),
        ("kill -6 $$", Some("was ended by the signal 6")),
    ] {
        files.set_service(&format!("{UNTIL_THE_END}; {end}"));
        let ended = launch();
        let mut expected = format!(
            "tivisor-launch: error: cannot start {:?}: Exec format error (os error 8)",
            files.path("broken")
        );
        if let Some(why) = why {
            expected += &format!(
                ". A process with the UEFI variables may still exist: tivisor-variables {why}\n\
                 tivisor-launch: the VM has not started. Before anybody starts it again, read \
                 \"If the exit code is 3\" in docs/launcher.md"
            );
        }
        expected += "\n";
        assert!(ended.errors.ends_with(&expected), "{end}: {}", ended.errors);
        let code = if why.is_some() { 3 } else { 1 };
        assert_eq!(ended.code, Some(code), "{end}");
        assert!(!files.api().exists());
    }

    // The same after the program could not start: this child never had another one.
    write_program(&files.path("tivisor-variables"), "no program");
    launch().is_refused(1, "tivisor-variables was not started");
}

/// The last line of the same table: exit code 3, and what to do is only in the documentation.
#[test]
fn a_process_that_does_not_end_is_told() {
    if is_root() {
        println!("NOT TESTED, root cannot use --same-user");
        return;
    }
    let files = Files::new();
    let number = files.path("number");
    // Without the output of the test, which waits for its end. This one never ends by itself.
    files.set_service(&format!(
        "exec >/dev/null 2>&1; echo $$ >{}; exec sleep 100000",
        number.display()
    ));
    write_program(&files.path("broken"), "no program");
    let ended = run(&mut files.launch_with(&files.path("store"), &files.path("broken")));
    let number = fs::read_to_string(number).unwrap();
    let number = number.trim();
    println!("{}", ended.errors);
    let was_there = Path::new("/proc").join(number).exists();
    // SAFETY: the call has no memory operand. The number is still that of the process, which had no
    // reason to end.
    let result = unsafe { libc::kill(number.parse().unwrap(), libc::SIGKILL) };
    assert!(was_there && result == 0);
    for expected in [
        "Exec format error",
        &format!(
            "The process {number} may still exist: tivisor-variables did not end within 45 seconds"
        ),
        "the VM has not started",
        "read \"If the exit code is 3\" in docs/launcher.md",
    ] {
        ended.is_refused(3, expected);
    }
}

/// Whoever could replace the program could become its user at the next start.
#[test]
fn the_program_and_the_store_need_a_safe_place() {
    if is_root() {
        println!("NOT TESTED, see root::variables");
        return;
    }
    let files = Files::new();
    let service = files.path("tivisor-variables");
    let mode = |path: &Path, mode| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    };
    let is_refused = |command: &mut Command, expected: &str| {
        let ended = run(command);
        println!("{}", ended.errors);
        ended.is_refused(1, expected);
        assert!(!files.api().exists() && !files.state().exists());
        assert!(ended.errors.contains("docs/launcher.md"));
    };
    mode(&service, 0o775);
    is_refused(&mut files.launch(), "can be changed by other users");
    mode(&service, 0o755);
    mode(&files.0.0, 0o770);
    is_refused(
        &mut files.launch(),
        "other users can write to the directory",
    );
    mode(&files.0.0, 0o700);

    let store = files.path("store");
    mode(&store, 0o770);
    is_refused(
        &mut files.launch(),
        "other users can write to the directory",
    );
    // `tivisor-variables` refuses these as well, but the socket would stay then.
    for wrong in [0o750, 0o705, 0o701, 0o710] {
        mode(&store, wrong);
        let expected = format!("but it has the permissions {wrong:03o}. See ");
        is_refused(&mut files.launch(), &expected);
        is_refused(
            &mut files.launch(),
            "\"If the owner or the permissions of the store are wrong\" in docs/uefi-variables.md",
        );
    }
    mode(&store, 0o700);
    std::os::unix::fs::symlink("store", files.path("link")).unwrap();
    for (wrong, expected) in [
        ("link", "is a link"),
        ("missing", "No such file"),
        ("state/x", "No such file"),
    ] {
        let mut command = files.launch_with(&files.path(wrong), &files.path("tivisor"));
        is_refused(&mut command, expected);
    }
    is_refused(
        &mut files.launch_with(Path::new("store"), &files.path("tivisor")),
        "absolute path",
    );

    // The directory of the path as it is written counts, whatever is there.
    let other = files.path("other");
    fs::create_dir(&other).unwrap();
    mode(&other, 0o755);
    let link = other.join("tivisor");
    std::os::unix::fs::symlink("../tivisor", &link).unwrap();
    is_refused(&mut files.launch_with(&store, &link), "No such file");
    std::os::unix::fs::symlink("../tivisor-variables", other.join("tivisor-variables")).unwrap();
    State::of(&run(&mut files.launch_with(&store, &link)));
    fs::remove_file(files.api()).unwrap();
    fs::remove_file(files.state()).unwrap();

    mode(&service, 0o600);
    let ended = run(&mut files.launch());
    ended.is_refused(1, "the user of tivisor-variables cannot run");
    fs::remove_file(&service).unwrap();
    fs::create_dir(&service).unwrap();
    is_refused(&mut files.launch(), "is not a regular file");
    fs::remove_dir(&service).unwrap();
    is_refused(&mut files.launch(), "No such file");
}
