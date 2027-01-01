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
        for name in ["tivisor", "tivisor-variables"] {
            install(name, &files.path("bin"));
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

    /// The firmware that stores variables, and the access to KVM.
    fn add_image(&self) {
        std::os::unix::fs::chown("/dev/kvm", Some(0), Some(KVM)).unwrap();
        fs::set_permissions("/dev/kvm", fs::Permissions::from_mode(0o660)).unwrap();
        let image = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../.tmp/firmware/OVMF-variables.fd"
        );
        for (from, to) in [("", "image"), (".info", "image.info")] {
            fs::copy(format!("{image}{from}"), self.path(to))
                .expect("use scripts/build-firmware.sh");
            fs::set_permissions(self.path(to), fs::Permissions::from_mode(0o644)).unwrap();
        }
    }

    /// Returns the path of the record.
    fn create_store_and_record(&self) -> PathBuf {
        let generation = self.create_store();
        let record = self.path("record");
        // As in docs/launcher.md: root creates it, because the user of the VMM can create nothing here.
        let mut create = Command::new(self.path("bin/tivisor"));
        create.args(["ownership", "create"]).arg(&record);
        let ended = run(create.args(["--variables", &generation]));
        assert_eq!(ended.code, Some(0), "{}", ended.errors);
        for file in fs::read_dir(&record).unwrap() {
            give(&file.unwrap().path(), VMM);
        }
        give(&record, VMM);
        record
    }

    /// All files of the store and the record, if nothing is there now that changes them.
    fn content(&self) -> Vec<(PathBuf, Vec<u8>)> {
        let directories = ["parent/store", "record"].map(|name| self.path(name));
        let entries = directories
            .iter()
            .flat_map(|path| fs::read_dir(path).unwrap());
        let mut content: Vec<_> = entries
            .map(|entry| entry.unwrap().path())
            .map(|path| (path.clone(), fs::read(path).unwrap()))
            .collect();
        content.sort();
        content
    }
}

/// `tivisor-variables keep` and its child, which uses the variables.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Services {
    keep: libc::pid_t,
    serve: libc::pid_t,
}

impl Services {
    /// Those of this VMM, which must have no other children.
    fn of(vmm: &Vmm) -> Self {
        let keep = only_child(vmm.0.id() as libc::pid_t);
        let serve = only_child(keep);
        Self { keep, serve }
    }
}

fn only_child(process: libc::pid_t) -> libc::pid_t {
    let children = fs::read_to_string(format!("/proc/{process}/task/{process}/children")).unwrap();
    children.trim().parse().expect("one child")
}

/// The process must still be there, or wait for its parent.
fn send(process: libc::pid_t, signal: libc::c_int) {
    // SAFETY: the call has no memory operand.
    check(unsafe { libc::kill(process, signal) });
}

/// What the files of a process are, without numbers, except for those in `directory`.
fn files_of(process: libc::pid_t, directory: &Path) -> (Vec<PathBuf>, Vec<String>) {
    let links = fs::read_dir(format!("/proc/{process}/fd")).unwrap();
    let links = links.map(|file| fs::read_link(file.unwrap().path()).unwrap());
    let (own, others): (Vec<_>, Vec<_>) = links.partition(|link| link.starts_with(directory));
    let name = |link: &PathBuf| {
        let link = link.to_str().unwrap();
        link.split(":[").next().unwrap().to_owned()
    };
    let mut others: Vec<_> = others.iter().map(name).collect();
    others.sort();
    (own, others)
}

/// Whoever could trace the process, or replace its program, could change the UEFI variables. The user of
/// the VMM must not be able to do that.
#[test]
fn only_its_own_user_can_change_the_process_and_the_store() {
    if !is_possible() {
        return;
    }
    let files = Files::with_scripts(super::super::SHOW, super::super::UNTIL_THE_END);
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

    for name in ["bin", "bin/tivisor-variables", "bin/tivisor"] {
        for owner in [VMM, VARIABLES, OPERATOR, STRANGER] {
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
    files.add_image();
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
    let record = files.create_store_and_record();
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
        command.args(["--ownership-claim", "continues", "--failure-timeout=600"]);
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
    let look = |vmm: &Vmm| {
        let services = Services::of(vmm);
        let vmm = vmm.0.id() as libc::pid_t;
        for (process, user) in [
            (vmm, VMM),
            (services.keep, VARIABLES),
            (services.serve, VARIABLES),
        ] {
            let status = fs::read_to_string(format!("/proc/{process}/status")).unwrap();
            let expected = format!("Uid:\t{user}\t{user}\t{user}\t{user}\n");
            assert!(status.contains(&expected), "{status}");
        }
        for process in [services.keep, services.serve] {
            // Its messages, one connection and the store. The standard input is that of the test.
            let (own, mut others) = files_of(process, &path("parent/store"));
            println!("{process} has {others:?} and {own:?}");
            let expected = |name: &str| path(name).into_os_string().into_string().unwrap();
            let sockets = others.iter().filter(|link| *link == "socket").count();
            assert_eq!(sockets, 1, "{others:?}");
            for name in [&*expected("errors"), &expected("output"), "socket"] {
                let at = others.iter().position(|link| link == name).expect(name);
                others.remove(at);
            }
            // That for the end of the child.
            others.retain(|link| process != services.keep || link != "anon_inode");
            assert_eq!(others.len(), 1, "{others:?}");
        }
        services
    };
    let operate = |arguments: &[&str]| {
        let mut command = Command::new(path("bin/tivisor"));
        command.arg(arguments[0]).arg("--api").arg(&api);
        let ended = run(command.args(&arguments[1..]).uid(OPERATOR).gid(OPERATOR));
        assert_eq!(ended.code, Some(0), "{}", ended.errors);
        // The VMM cannot do that.
        if arguments[0] != "reset" {
            fs::remove_file(&api).unwrap();
        }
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
    let first = look(&vmm);
    let errors = || read("errors");
    let has_waited = |times| {
        send(Services::of(&vmm).serve, libc::SIGKILL);
        wait_until("the end of the guest", || {
            errors()
                .matches("waits up to 600 seconds for tivisor reset")
                .count()
                == times
        });
    };
    has_waited(1);
    let before = read("output").len();
    // The operator starts the guest again, with another process for the variables.
    operate(&["reset"]);
    wait_until("the next start of the guest", || {
        !steps(&read("output")[before..]).is_empty()
    });
    let second = look(&vmm);
    assert!(second.keep == first.keep && second.serve != first.serve);
    // This time, nobody does, and a signal ends the wait.
    has_waited(2);
    let output = read("output");
    send(vmm.0.id() as libc::pid_t, libc::SIGTERM);
    assert_eq!(vmm.0.wait().unwrap().code(), Some(3), "{}", errors());
    println!("{}", errors());
    all.push(steps(&output[..before]));
    all.push(steps(&output[before..]));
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

/// A VM with an empty disk. The firmware uses its variables, and then does nothing.
struct Empty {
    files: Files,
    record: PathBuf,
}

impl Empty {
    fn new() -> Self {
        let files = Files::with_real_programs();
        files.add_image();
        let record = files.create_store_and_record();
        files.create_directory("disks", VMM);
        let disk = files.path("disks/disk");
        File::create(&disk).unwrap().set_len(1 << 20).unwrap();
        give(&disk, VMM);
        Self { files, record }
    }

    fn command(&self, program: &Path) -> Command {
        let mut command = self.files.launch();
        command.arg(format!("--vmm-group={KVM}"));
        command.arg(format!("--operator-user={OPERATOR}:{OPERATOR}"));
        command.arg("--api").arg(self.files.path("api"));
        command.arg("--").arg(program);
        command.args(["run", "--cpus=1", "--memory-mib=256", "--firmware"]);
        command.arg(self.files.path("image"));
        command.arg("--disk").arg(self.files.path("disks/disk"));
        command.arg("--ownership").arg(&self.record);
        command.args(["--ownership-claim=continues", "--failure-timeout=600"]);
        // The firmware does not know the power button.
        command.arg("--shutdown-timeout=1");
        command
    }

    fn start(&self) -> Vmm {
        let mut command = self.command(&self.files.path("bin/tivisor"));
        command.stdout(Stdio::null());
        command.stderr(File::create(self.files.path("errors")).unwrap());
        let mut vmm = Vmm(command.spawn().unwrap());
        wait_until("the VM runs", || {
            let ended = vmm.0.try_wait().unwrap();
            assert!(ended.is_none(), "{ended:?}: {}", self.errors());
            self.operate("status").output.contains("running")
        });
        vmm
    }

    fn errors(&self) -> String {
        fs::read_to_string(self.files.path("errors")).unwrap()
    }

    fn operate(&self, what: &str) -> Ended {
        let mut command = Command::new(self.files.path("bin/tivisor"));
        command.arg(what).arg("--api").arg(self.files.path("api"));
        run(command.uid(OPERATOR).gid(OPERATOR))
    }
}

/// Who ends, or is told to end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// By force.
    Vmm,
    Keep,
    Serve,
    /// SIGTERM for all three, as from systemd.
    Stop,
    /// The operator does this.
    Reset,
    Terminate,
    /// The process does nothing any more, and does not end either.
    ServeHangs,
    KeepHangs,
    /// As [`Self::Reset`], but nobody waits for the result.
    ResetBegins,
}

/// The table of 9.2: whoever ends first, no process is left, and the next start works.
#[test]
fn whoever_ends_first_no_process_is_left() {
    if !is_possible() {
        return;
    }
    let vm = Empty::new();
    for (steps, code) in [
        (&[Step::Stop][..], Some(143)),
        (&[Step::Terminate], Some(0)),
        (&[Step::Vmm], None),
        // The VM goes on without `keep`.
        (&[Step::Keep, Step::Stop], Some(143)),
        (&[Step::Keep, Step::Terminate], Some(0)),
        (&[Step::Keep, Step::Vmm], None),
        // After a failure, it waits.
        (&[Step::Serve, Step::Stop], Some(3)),
        (&[Step::Serve, Step::Vmm], None),
        (&[Step::Serve, Step::Reset, Step::Stop], Some(143)),
        (&[Step::Serve, Step::Reset, Step::Vmm], None),
        // In the middle of the reset.
        (
            &[Step::Serve, Step::KeepHangs, Step::ResetBegins, Step::Stop],
            Some(3),
        ),
        // Without `keep`, nothing can help, so it ends by itself.
        (&[Step::Keep, Step::Serve], Some(3)),
        (&[Step::Serve, Step::Keep], Some(3)),
        // `keep` ends this one after 30 seconds.
        (&[Step::ServeHangs, Step::Vmm], None),
    ] {
        let mut vmm = vm.start();
        let services = Services::of(&vmm);
        let id = vmm.0.id() as libc::pid_t;
        let mut can_run = true;
        for step in steps {
            match step {
                Step::Vmm => send(id, libc::SIGKILL),
                Step::Keep => {
                    send(services.keep, libc::SIGKILL);
                    wait_until("the end of keep", || {
                        let status = fs::read_to_string(format!("/proc/{}/status", services.keep));
                        status.unwrap().contains("State:\tZ")
                    });
                }
                Step::Serve => {
                    send(services.serve, libc::SIGKILL);
                    let expected = match steps[0] == Step::Keep {
                        true => "the UEFI variables have failed",
                        false => "waits up to 600 seconds",
                    };
                    wait_until("the failure", || vm.errors().contains(expected));
                    can_run = false;
                }
                Step::Stop => {
                    // Those that have ended cannot get it.
                    for process in [services.serve, services.keep, id] {
                        // SAFETY: the call has no memory operand.
                        unsafe { libc::kill(process, libc::SIGTERM) };
                    }
                }
                Step::Reset => {
                    let ended = vm.operate("reset");
                    assert_eq!(ended.code, Some(0), "{}", ended.errors);
                    wait_until("the VM runs again", || {
                        let status = vm.operate("status").output;
                        status.contains("running") && !status.contains("failed")
                    });
                    assert_ne!(Services::of(&vmm), services);
                    can_run = true;
                }
                Step::Terminate => assert_eq!(vm.operate("terminate").code, Some(0)),
                Step::ServeHangs => send(services.serve, libc::SIGSTOP),
                Step::KeepHangs => send(services.keep, libc::SIGSTOP),
                Step::ResetBegins => {
                    assert_eq!(vm.operate("reset").code, Some(0));
                    wait_until("the reset", || vm.errors().contains("the VM restarts"));
                }
            }
            if matches!(step, Step::Keep) && can_run {
                assert!(vm.operate("status").output.contains("running"));
            }
        }
        let begin = Instant::now();
        let status = vmm.0.wait().unwrap();
        let of_vmm = begin.elapsed();
        assert_eq!(status.code(), code, "{steps:?}: {}", vm.errors());
        if steps.contains(&Step::KeepHangs) {
            send(services.keep, libc::SIGCONT);
        }
        if steps.contains(&Step::ServeHangs) {
            // Somebody starts the VM again, and nothing changes, because a process may still write.
            let before = vm.files.content();
            fs::remove_file(vm.files.path("api")).unwrap();
            let ended = run(&mut vm.command(&vm.files.path("bin/tivisor")));
            ended.is_refused(
                1,
                "there are processes of the user of tivisor-variables (50002): ",
            );
            assert!(vm.files.content() == before && !vm.files.path("api").exists());
        } else {
            fs::remove_file(vm.files.path("api")).unwrap();
        }
        wait_for_the_end();
        println!(
            "{steps:?}: {status} after {of_vmm:?}, and nothing left after {:?}",
            begin.elapsed()
        );
        // `TimeoutStopSec=` has to be longer.
        let limit = match steps.contains(&Step::ServeHangs) {
            true => 45,
            false => 20,
        };
        assert!(begin.elapsed() < Duration::from_secs(limit), "{steps:?}");
    }
    vm.start();
}

/// The table of 9.3 with the real program: it is ready, but there is no VMM for it.
#[test]
fn nothing_is_left_without_a_vmm() {
    if !is_possible() {
        return;
    }
    let vm = Empty::new();
    let before = vm.files.content();
    write_program(&vm.files.path("bin/broken"), "no program");
    let begin = Instant::now();
    let ended = run(&mut vm.command(&vm.files.path("bin/broken")));
    println!("{:?}: {}", begin.elapsed(), ended.errors);
    assert_eq!((ended.code, &*ended.output), (Some(1), ""));
    assert!(ended.errors.contains("Exec format error"));
    assert!(begin.elapsed() < Duration::from_secs(20));
    assert!(!is_left(VARIABLES) && !is_left(VMM));
    assert!(vm.files.content() == before);
    // Root does not own the directory of the socket here, so it can say that this is left.
    let api = vm.files.path("api");
    assert_eq!(api.exists(), ended.errors.contains("is still there ("));
    let _ = fs::remove_file(api);
    vm.start();
}
