//! `tivisor-variables` with a user of its own.

use super::*;

const MOUNT: &str = "/sys/fs/cgroup";

/// With the real programs, or with scripts that have the same names.
struct Files {
    files: Directory,
}

impl Files {
    fn new() -> Self {
        let files = Self {
            files: Directory::for_sockets(),
        };
        let mode = fs::Permissions::from_mode(0o755);
        fs::set_permissions(&files.files.0, mode).unwrap();
        for name in ["bin", "parent"] {
            fs::create_dir(files.path(name)).unwrap();
        }
        files.create_directory("parent/store", VARIABLES);
        files
    }

    /// Copies of root, as after an installation.
    fn with_real_programs() -> Self {
        let files = Self::new();
        let programs = Path::new(env!("CARGO_BIN_EXE_tivisor-launch"));
        for name in ["tivisor", "tivisor-variables"] {
            let from = programs.with_file_name(name);
            let program = files.path("bin").join(name);
            fs::copy(&from, &program).unwrap_or_else(|e| panic!("{from:?}: {e}; use cargo build"));
            // The umask of the build can let the group write to it, which is refused.
            fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        }
        files
    }

    fn with_scripts(vmm: &str, service: &str) -> Self {
        let files = Self::new();
        write_script(&files.path("bin/tivisor"), vmm);
        write_script(&files.path("bin/tivisor-variables"), service);
        files
    }

    fn path(&self, name: &str) -> PathBuf {
        self.files.0.join(name)
    }

    /// Only its owner can use it.
    fn create_directory(&self, name: &str, owner: u32) {
        let path = self.path(name);
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        give(&path, owner);
    }

    /// Without the program.
    fn launch(&self) -> Command {
        let mut command = launch();
        command.arg(format!("--vmm-user={VMM}:{VMM}"));
        command.arg(format!("--variables-user={VARIABLES}:{VARIABLES}"));
        command.arg("--variables").arg(self.path("parent/store"));
        command.args(NO_LIMITS);
        command
    }

    fn launch_run(&self) -> Command {
        let mut command = self.launch();
        command.arg("--").arg(self.path("bin/tivisor")).arg("run");
        command
    }

    /// The output of a program with another user.
    #[track_caller]
    fn output(&self, user: u32, program: &str, arguments: &[&OsStr]) -> String {
        let mut command = Command::new(self.path("bin").join(program));
        let ended = run(command.args(arguments).uid(user).gid(user));
        assert_eq!(ended.code, Some(0), "{}", ended.errors);
        ended.output
    }

    fn create_store(&self) -> String {
        let store = self.path("parent/store");
        let arguments = [
            "create".as_ref(),
            store.as_os_str(),
            "--template".as_ref(),
            "none".as_ref(),
        ];
        let output = self.output(VARIABLES, "tivisor-variables", &arguments);
        output.trim().to_owned()
    }
}

/// Whoever could trace the process, or replace its program, could change the UEFI variables. The user of
/// the VMM must not be able to do that.
#[test]
fn only_its_own_user_can_change_the_process_and_the_store() {
    if !is_possible() {
        return;
    }
    let files = Files::with_scripts(super::super::SHOW, "for last; do :; done; cat <&$last");
    let start = || run(&mut files.launch_run());
    let is_refused = |expected: &str| {
        let ended = start();
        println!("{}", ended.errors);
        ended.is_refused(1, expected);
        ended
    };
    State::of(&start());

    let store = files.path("parent/store");
    for owner in [0, VMM, OPERATOR] {
        give(&store, owner);
        is_refused(match owner {
            0 => "belongs to the user 0, and not to the user of tivisor-variables (50002)",
            _ => "who could replace what is in it",
        });
    }
    give(&store, VARIABLES);
    let parent = files.path("parent");
    give(&parent, VMM);
    is_refused("belongs to the user 50001, who could replace what is in it");
    give(&parent, VARIABLES);
    State::of(&start());
    give(&parent, 0);
    // Nobody but the user can look there, not even root without its privileges for that.
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
    is_refused("Permission denied");
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o711)).unwrap();
    State::of(&start());

    for name in ["bin", "bin/tivisor-variables"] {
        for owner in [VMM, VARIABLES, OPERATOR] {
            give(&files.path(name), owner);
            let expected = match name {
                "bin" => "who could replace what is in it",
                _ => "can be changed by other users",
            };
            is_refused(expected);
        }
        give(&files.path(name), 0);
    }
    State::of(&start());

    // Those of the last VM may need a moment, because they first complete what they write.
    let left = || {
        let mut command = Command::new("/bin/sleep");
        command.arg("1000").uid(VARIABLES).gid(VARIABLES);
        Vmm(command.spawn().unwrap())
    };
    let process = left();
    let begin = Instant::now();
    let expected = "there are processes of the user of tivisor-variables (50002): ";
    let ended = is_refused(expected);
    ended.is_refused(1, &process.0.id().to_string());
    ended.is_refused(1, "take over the new process with the UEFI variables");
    assert!(begin.elapsed() >= Duration::from_secs(5));
    let waiting = thread::spawn(move || {
        thread::sleep(Duration::from_millis(1500));
        drop(process);
    });
    State::of(&start());
    waiting.join().unwrap();
}

/// The file system of the program can be slow. Then `tivisor-launch` does not wait for ever, and the
/// program finds out itself that nobody needs it.
#[test]
fn a_program_that_starts_too_late_ends() {
    if !is_possible() {
        return;
    }
    let files = Files::with_real_programs();
    files.create_store();
    let content = || {
        let entries = fs::read_dir(files.path("parent/store")).unwrap();
        let mut content: Vec<_> = entries
            .map(|entry| entry.unwrap().path())
            .map(|path| (path.clone(), fs::read(path).unwrap()))
            .collect();
        content.sort();
        content
    };
    let before = content();
    let mut command = files.launch();
    let api = files.path("api");
    command.arg(format!("--operator-user={OPERATOR}:{OPERATOR}"));
    command.arg("--api").arg(&api);
    command.arg("--").arg(files.path("bin/tivisor")).arg("run");
    let begin = Instant::now();
    let ended = trace::with_late_program(command);
    println!("{:?}: {}", begin.elapsed(), ended.errors);
    assert!(begin.elapsed() >= Duration::from_secs(10));
    assert_eq!((ended.code, &*ended.output), (Some(1), ""));
    let expected = "tivisor-launch: error: tivisor-variables did not start within 10 seconds\n";
    assert!(ended.errors.contains(expected));
    // From the program itself, so it was there.
    assert!(ended.errors.contains("tivisor-variables: "));
    assert!(!is_left(VARIABLES) && !api.exists());
    assert!(content() == before);
}

/// The VMM is the parent of `tivisor-variables`, and does not wait for it. So one that has ended first
/// stays in the list of the processes until the VMM has ended too.
#[test]
fn a_process_that_has_ended_stays_only_as_long_as_the_vmm() {
    if !is_possible() {
        return;
    }
    if !Path::new(MOUNT).join("cgroup.controllers").exists() {
        busybox(&["mount", "-t", "cgroup2", "cgroup2", MOUNT]);
    }
    fs::write(Path::new(MOUNT).join("cgroup.subtree_control"), "+pids").unwrap();
    let group = Path::new(MOUNT).join("variables");
    fs::create_dir(&group).unwrap();
    let read = |name: &str| fs::read_to_string(group.join(name)).unwrap();

    let files = Files::with_scripts("", "");
    // As the real one, this program does not wait for a child. A shell that starts any command would do
    // that, also for the other program if that has already ended, so this one only replaces itself. It
    // ends when the other side of this has been opened and closed.
    let end = files.path("end");
    busybox(&["mkfifo", "-m", "644", end.to_str().unwrap()]);
    let script = format!("#!/bin/sh\nexec /bin/cat {}\n", end.display());
    write_program(&files.path("bin/tivisor"), &script);
    let mut command = files.launch_run();
    let members = group.join("cgroup.procs");
    before(&mut command, move || fs::write(&members, "0").unwrap());
    let mut vmm = Vmm(command.spawn().unwrap());
    let vmm_id = vmm.0.id();
    let has_ended = || {
        let children = fs::read_to_string(format!("/proc/{vmm_id}/task/{vmm_id}/children"));
        children.unwrap().split_whitespace().any(|child| {
            let status = fs::read_to_string(format!("/proc/{child}/status"));
            let uid = format!("Uid:\t{VARIABLES}\t");
            status.is_ok_and(|status| status.contains(&uid) && status.contains("State:\tZ"))
        })
    };
    wait_until("the end of the other program", has_ended);
    println!(
        "tasks {}, {}",
        read("pids.current").trim(),
        read("cgroup.events")
    );
    assert!(read("cgroup.events").contains("populated 1"));
    // Another VM with the same user has to wait. That is right, because this one still runs.
    let ended = run(&mut files.launch_run());
    ended.is_refused(1, "there are processes of the user of the VMM (50001): ");

    // The end of the VMM is enough, also before whoever has started it has waited for it.
    drop(File::options().write(true).open(&end).unwrap());
    wait_until("an empty group", || {
        read("cgroup.events").contains("populated 0")
    });
    assert_eq!(read("cgroup.procs"), "");
    assert_eq!(vmm.0.wait().unwrap().code(), Some(0));
    write_script(&files.path("bin/tivisor"), "");
    let ended = run(&mut files.launch_run());
    assert_eq!(ended.code, Some(0), "{}", ended.errors);
    wait_until("no process", || !is_left(VARIABLES));
    fs::remove_dir(&group).unwrap();
}

/// How often each step of the guest was done, and in which order.
fn steps(output: &str) -> Vec<usize> {
    let lines = output.lines();
    lines
        .filter_map(|line| boot::VARIABLE_STEPS.iter().position(|s| line.contains(s)))
        .collect()
}

/// Linux with UEFI variables: a VMM, `tivisor-variables` and an operator, which are three users. The
/// variables stay after resets, the end of the VM, a restore, and the end of `tivisor-variables` by force.
#[test]
fn linux_keeps_its_variables_with_three_users() {
    if !is_possible() {
        return;
    }
    let files = Files::with_real_programs();
    let path = |name: &str| files.path(name);
    std::os::unix::fs::chown("/dev/kvm", Some(0), Some(KVM)).unwrap();
    fs::set_permissions("/dev/kvm", fs::Permissions::from_mode(0o660)).unwrap();
    let image = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../.tmp/firmware/OVMF-variables.fd"
    );
    for (from, to) in [("", "image"), (".info", "image.info")] {
        fs::copy(format!("{image}{from}"), path(to)).expect("use scripts/build-firmware.sh");
        fs::set_permissions(path(to), fs::Permissions::from_mode(0o644)).unwrap();
    }
    efi::create_linux_disk(
        &path("linux"),
        &boot::kernel(),
        &boot::variable_initramfs(),
        "console=ttyS0 panic=-1",
    );
    let device = create_block(&path("linux"));
    fs::create_dir_all("/dev/disk/by-id").unwrap();
    symlink(&device, "/dev/disk/by-id/with-variables").unwrap();
    files.create_directory("saved", OPERATOR);
    let generation = files.create_store();
    let record = path("record");
    let ownership = |arguments: &[&str]| {
        let mut all: Vec<&OsStr> = vec!["ownership".as_ref(), arguments[0].as_ref()];
        all.push(record.as_os_str());
        all.extend(
            arguments[1..]
                .iter()
                .map(|argument| -> &OsStr { argument.as_ref() }),
        );
        files.output(VMM, "tivisor", &all)
    };
    // As in docs/launcher.md: root creates it, because the user of the VMM can create nothing here.
    let mut create = Command::new(path("bin/tivisor"));
    create.args(["ownership", "create"]).arg(&record);
    let ended = run(create.args(["--variables", &generation]));
    assert_eq!(ended.code, Some(0), "{}", ended.errors);
    for file in fs::read_dir(&record).unwrap() {
        give(&file.unwrap().path(), VMM);
    }
    give(&record, VMM);

    let api = path("api");
    let start = |arguments: &[&OsStr], program: &[&str]| {
        wait_for_the_end();
        let mut command = files.launch();
        command.arg(format!("--vmm-group={KVM}"));
        command.arg(format!("--operator-user={OPERATOR}:{OPERATOR}"));
        command.arg("--api").arg(&api);
        command.arg("--block=data=/dev/disk/by-id/with-variables");
        command.args(arguments);
        command.arg("--").arg(path("bin/tivisor")).args(program);
        command.args(["--disk-with", "fd=@data"]);
        command.arg("--ownership").arg(&record);
        command.args(["--ownership-claim", "continues"]);
        command.stdout(File::create(path("output")).unwrap());
        command.stderr(File::create(path("errors")).unwrap());
        Vmm(command.spawn().unwrap())
    };
    let image = path("image");
    let new = || {
        let image = image.to_str().unwrap();
        start(
            &[],
            &["run", "--cpus=2", "--memory-mib=1024", "--firmware", image],
        )
    };
    let read = |name| String::from_utf8_lossy(&fs::read(path(name)).unwrap()).into_owned();
    let wait_for = |vmm: &mut Vmm, step: usize| {
        wait_until(boot::VARIABLE_STEPS[step], || {
            let has_ended = vmm.0.try_wait().unwrap().is_some();
            let is_there = steps(&read("output")).contains(&step);
            assert!(
                is_there || !has_ended,
                "{}{}",
                read("errors"),
                read("output")
            );
            is_there
        });
    };
    // Returns the number of `tivisor-variables`, which is the only child.
    let look = |vmm: &Vmm| {
        let vmm = vmm.0.id();
        let children = fs::read_to_string(format!("/proc/{vmm}/task/{vmm}/children")).unwrap();
        let service: u32 = children.trim().parse().unwrap();
        for (process, user) in [(vmm, VMM), (service, VARIABLES)] {
            let status = fs::read_to_string(format!("/proc/{process}/status")).unwrap();
            let expected = format!("Uid:\t{user}\t{user}\t{user}\t{user}\n");
            assert!(status.contains(&expected), "{status}");
        }
        // Its messages, the connection and the store.
        let links = fs::read_dir(format!("/proc/{service}/fd")).unwrap();
        let links = links.map(|file| fs::read_link(file.unwrap().path()).unwrap());
        let store = path("parent/store");
        let (own, others): (Vec<_>, Vec<_>) = links.partition(|link| link.starts_with(&store));
        let mut others: Vec<_> = others
            .iter()
            .map(|link| {
                link.to_str()
                    .unwrap()
                    .split(":[")
                    .next()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        others.sort();
        println!("tivisor-variables has {others:?} and {own:?}");
        let expected = |name: &str| path(name).into_os_string().into_string().unwrap();
        let expected = [expected("errors"), expected("output"), "socket".into()];
        // The standard input is that of the test.
        assert_eq!(others.len(), 4);
        assert!(expected.iter().all(|link| others.contains(link)));
        service
    };
    let operate = |arguments: &[&str]| {
        let mut command = Command::new(path("bin/tivisor"));
        command.arg(arguments[0]).arg("--api").arg(&api);
        let ended = run(command.args(&arguments[1..]).uid(OPERATOR).gid(OPERATOR));
        assert_eq!(ended.code, Some(0), "{}", ended.errors);
        // The VMM cannot do that.
        fs::remove_file(&api).unwrap();
    };
    let mut all = Vec::new();

    // Two starts of the guest, with a reset between them.
    let mut vmm = new();
    wait_for(&mut vmm, 0);
    wait_for(&mut vmm, 1);
    look(&vmm);
    let saved = path("saved");
    operate(&["save", "--terminate", saved.to_str().unwrap()]);
    assert_eq!(vmm.0.wait().unwrap().code(), Some(0), "{}", read("errors"));
    all.push(steps(&read("output")));
    assert!(ownership(&["show"]).contains("stopped"));

    let arguments = [
        "--saved".as_ref(),
        saved.as_os_str(),
        "--for-restore".as_ref(),
    ];
    let mut vmm = start(&arguments, &["restore"]);
    wait_for(&mut vmm, 2);
    let service = look(&vmm);
    // SAFETY: the call has no memory operand, and the VMM still has this child.
    check(unsafe { libc::kill(service as libc::pid_t, libc::SIGKILL) });
    let errors = || read("errors");
    assert_eq!(vmm.0.wait().unwrap().code(), Some(3), "{}", errors());
    println!("{}", errors());
    all.push(steps(&read("output")));
    assert!(ownership(&["show"]).contains("in_use"));
    fs::remove_file(&api).unwrap();

    let mut vmm = new();
    wait_for(&mut vmm, 0);
    operate(&["terminate"]);
    assert_eq!(vmm.0.wait().unwrap().code(), Some(0), "{}", errors());
    all.push(steps(&read("output")));
    assert!(ownership(&["show"]).contains("stopped"));

    // Each step follows the last one. After an end, the guest can have done one that it did not show.
    println!("{all:?}");
    let mut last = 2;
    for steps in all {
        for (i, step) in steps.into_iter().enumerate() {
            let is_next = step == (last + 1) % 3 || i == 0 && step == (last + 2) % 3;
            assert!(is_next, "{step} after {last}");
            last = step;
        }
    }
}
