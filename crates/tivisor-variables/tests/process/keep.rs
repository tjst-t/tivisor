//! `keep`, which starts `serve` again after a failure.

use tivisor_common::variables::restart::{Answer, Restart, RestartClient};

use super::*;

/// A running `keep`, and the side of the VMM that asks for restarts.
struct Keeper {
    process: Process,
    control: RestartClient,
}

fn keep(store: &Path, connection: &OwnedFd, control: &OwnedFd, arguments: &[&str]) -> Command {
    let mut command = program();
    command.arg("keep").arg(store).args(arguments);
    command
        .args(["--fd", &connection.as_raw_fd().to_string()])
        .args(["--control-fd", &control.as_raw_fd().to_string()]);
    give(&mut command, connection);
    give(&mut command, control);
    command
}

impl Keeper {
    fn new(store: &Path, arguments: &[&str]) -> (Self, Vmm) {
        Self::with(store, arguments, |_| {})
    }

    fn with(store: &Path, arguments: &[&str], change: impl FnOnce(&mut Command)) -> (Self, Vmm) {
        let (own, other) = pair();
        let (own_control, control) = pair();
        let mut command = keep(store, &other, &control, arguments);
        change(&mut command);
        let process = Process::start(&mut command);
        let control = RestartClient::new(own_control).unwrap();
        (Self { process, control }, Vmm::new(own))
    }

    fn id(&self) -> u32 {
        self.process.0.id()
    }

    fn ask(&mut self) -> Answer {
        self.control.ask().unwrap();
        self.control.wait(Instant::now() + LIMIT).unwrap()
    }

    /// Asks for a new `serve`, which has to work.
    fn restart(&mut self) -> Vmm {
        match self.ask().result {
            Restart::Started(socket) => Vmm::new(socket),
            other => panic!("{other:?}"),
        }
    }

    /// The process number of `serve`.
    fn child(&self) -> u32 {
        let mut children = Vec::new();
        wait_until("serve", || {
            children = children_of(self.id());
            !children.is_empty()
        });
        assert_eq!(children.len(), 1);
        children[0]
    }

    /// Lets the VMM end. Returns the exit code and the messages except for the first one.
    fn end(self) -> (i32, String) {
        let Self { process, control } = self;
        drop(control);
        process.end_connected()
    }
}

/// Those that have not ended.
fn children_of(parent: u32) -> Vec<u32> {
    let mut children = Vec::new();
    for entry in fs::read_dir("/proc").unwrap() {
        let name = entry.unwrap().file_name();
        let Some(id) = name.to_str().and_then(|name| name.parse::<u32>().ok()) else {
            continue;
        };
        // It may have ended since then.
        let Ok(stat) = fs::read_to_string(format!("/proc/{id}/stat")) else {
            continue;
        };
        let mut fields = stat.rsplit(')').next().unwrap().split_whitespace();
        let (state, of) = (fields.next().unwrap(), fields.next().unwrap());
        if of == parent.to_string() && !"ZX".contains(state) {
            children.push(id);
        }
    }
    children
}

fn is_running(process: u32) -> bool {
    match fs::read_to_string(format!("/proc/{process}/stat")) {
        Ok(stat) => {
            let state = stat.rsplit(')').next().unwrap().trim_start();
            !state.starts_with(['Z', 'X'])
        }
        Err(_) => false,
    }
}

fn kill(process: u32, signal: libc::c_int) {
    // SAFETY: the call has no memory operand, and the process belongs to this test.
    assert_eq!(unsafe { libc::kill(process as libc::pid_t, signal) }, 0);
}

/// Nobody has the lock of the store.
fn is_free(store: &Path) -> bool {
    File::open(store).unwrap().try_lock().is_ok()
}

#[test]
fn a_vm_works_as_without_a_parent() {
    let (place, first) = Place::with_store();
    let (keeper, mut vmm) = Keeper::new(&place.store(), &[]);
    vmm.open(&first);
    vmm.activate(false);
    assert_eq!(vmm.result(set("a", 7, b"1")), 0);
    vmm.finish();
    // The end does not need that the VMM closes the other connection.
    let Keeper { process, control } = keeper;
    assert_eq!(process.end_connected(), (0, String::new()));
    drop(control);
    wait_until("the end of the lock", || is_free(&place.store()));
}

#[test]
fn a_new_process_goes_on_after_a_failure() {
    let (place, first) = Place::with_store();
    let (mut keeper, mut vmm) = Keeper::new(&place.store(), &[]);
    vmm.open(&first);
    let mut last = vmm.activate(false);
    for round in 0..4_u8 {
        assert_eq!(vmm.result(set("a", 7, &[round])), 0);
        assert_eq!(vmm.result(set("volatile", 6, b"2")), 0);
        let child = keeper.child();
        // It has failed by itself, or the VMM has only lost its patience.
        if round % 2 == 0 {
            kill(child, libc::SIGKILL);
            wait_until("the end", || !is_running(child));
        }
        // There is never a time without the lock.
        assert!(!is_free(&place.store()));
        vmm = keeper.restart();
        assert!(!is_running(child));
        assert_ne!(keeper.child(), child);
        let opened = vmm.open(&last);
        assert!(opened.candidate.unwrap().generation.number > last.number);
        last = vmm.activate(true);
        assert!(vmm.guest(get("a", 1)).ends_with(&[round]));
        assert_eq!(vmm.result(get("volatile", 1)), error(14));
    }
    let answer = keeper.ask();
    assert_eq!(answer.left, 95);
    let Restart::Started(socket) = answer.result else {
        panic!("{answer:?}");
    };
    let mut vmm = Vmm::new(socket);
    vmm.open(&last);
    vmm.activate(true);
    vmm.finish();
    let (code, text) = keeper.end();
    assert_eq!(code, 0, "{text}");
    assert_eq!(text.matches("was started again").count(), 5, "{text}");
    wait_until("the end of the lock", || is_free(&place.store()));
}

/// Both have no more than they need, and so do the ones that come later.
#[test]
fn both_processes_have_restrictions() {
    let (place, first) = Place::with_store();
    let (mut keeper, vmm) = Keeper::new(&place.store(), &[]);
    let mut vmm = Some(vmm);
    let own: u32 = status_of("self", "Seccomp_filters").parse().unwrap();
    let mut last = first;
    for _ in 0..3 {
        let mut current = vmm.take().unwrap_or_else(|| keeper.restart());
        let opened = current.open(&last);
        assert!(opened.candidate.is_some());
        last = current.activate(true);
        let child = keeper.child();
        // The child keeps the filter of its parent, and has its own besides it.
        for (id, filters) in [(keeper.id(), own + 1), (child, own + 2)] {
            let id = id.to_string();
            let status = |name| status_of(&id, name);
            assert_eq!(status("Seccomp"), "2");
            assert_eq!(status("Seccomp_filters"), filters.to_string());
            assert_eq!(status("NoNewPrivs"), "1");
            assert_eq!(status("Threads"), "1");
            for name in ["CapInh", "CapPrm", "CapEff", "CapAmb"] {
                assert_eq!(status(name), "0000000000000000");
            }
            // The kernel gives these files to root if nobody else may read the memory.
            let owner = fs::metadata(format!("/proc/{id}/mem")).unwrap().uid();
            assert_eq!(owner, 0, "{id}");
            if user() == 0 {
                check_descriptors(&id, &place.store(), id == child.to_string());
            } else {
                let error = fs::read_dir(format!("/proc/{id}/fd")).unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            }
        }
    }
    assert_eq!(keeper.end().0, 3);
}

/// Only root can look at them. `tests/keep/attacks.rs` in src/ does it from the inside.
fn check_descriptors(process: &str, store: &Path, is_child: bool) {
    let mut found = Vec::new();
    for entry in fs::read_dir(format!("/proc/{process}/fd")).unwrap() {
        let entry = entry.unwrap();
        let number: u32 = entry.file_name().to_str().unwrap().parse().unwrap();
        if number > 2 {
            found.push(fs::read_link(entry.path()).unwrap());
        }
    }
    let count = |start: &str| {
        let is_one = |path: &&PathBuf| path.to_str().unwrap().starts_with(start);
        found.iter().filter(is_one).count()
    };
    assert_eq!(count("socket:"), 1, "{found:?}");
    assert!(found.iter().any(|path| path == store), "{found:?}");
    // The parent also sees when a child ends.
    assert_eq!(count("anon_inode:[signalfd]"), usize::from(!is_child));
    assert_eq!(found.len(), if is_child { 2 } else { 3 }, "{found:?}");
}

/// systemd sends them to all processes of a service, but the guest may still need its variables. Whoever
/// starts `keep` may also ignore the ends of its children.
#[test]
fn signals_change_nothing() {
    let (place, first) = Place::with_store();
    let (mut keeper, mut vmm) = Keeper::with(&place.store(), &[], |command| {
        // SAFETY: the closure only makes a system call.
        unsafe {
            command.pre_exec(|| {
                libc::signal(libc::SIGCHLD, libc::SIG_IGN);
                Ok(())
            })
        };
    });
    vmm.open(&first);
    let mut last = vmm.activate(false);
    for _ in 0..2 {
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGCHLD] {
            kill(keeper.id(), signal);
            kill(keeper.child(), signal);
        }
        assert_eq!(vmm.result(set("a", 7, b"1")), 0);
        vmm = keeper.restart();
        vmm.open(&last);
        last = vmm.activate(true);
    }
    vmm.finish();
    assert_eq!(keeper.end().0, 0);
}

/// Whoever ends first, nobody is left, and the next start can use the store at once.
#[test]
fn nothing_is_left_after_the_end() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Step {
        /// The VMM closes this one. Its end closes both.
        Connection,
        Control,
        KillKeep,
        KillServe,
    }
    use Step::*;
    let steps = [Connection, Control, KillKeep, KillServe];
    let mut orders = Vec::new();
    for one in steps {
        for two in steps {
            for three in steps {
                if one != two && one != three && two != three {
                    orders.push([one, two, three]);
                }
            }
        }
    }
    let run = |order: [Step; 3], was_restarted| {
        let (place, mut last) = Place::with_store();
        let (mut keeper, mut vmm) = Keeper::new(&place.store(), &[]);
        vmm.open(&last);
        last = vmm.activate(false);
        if was_restarted {
            vmm = keeper.restart();
            vmm.open(&last);
            last = vmm.activate(true);
        }
        assert_eq!(vmm.result(set("a", 7, b"last")), 0);
        let (id, child) = (keeper.id(), keeper.child());
        let Keeper { process, control } = keeper;
        let (mut vmm, mut control) = (Some(vmm), Some(control));
        for step in order {
            match step {
                Connection => drop(vmm.take()),
                Control => drop(control.take()),
                // One that has ended keeps its number until somebody asks for its exit code.
                KillKeep => kill(id, libc::SIGKILL),
                KillServe if is_running(child) => {
                    // SAFETY: the call has no memory operand. It may have ended just now.
                    unsafe { libc::kill(child as libc::pid_t, libc::SIGKILL) };
                }
                KillServe => {}
            }
            // Each one has its effect before the next one.
            thread::sleep(Duration::from_millis(20));
        }
        // The VMM ends, whatever has happened to the others.
        drop((vmm, control));
        let what = format!("{order:?}, {was_restarted}");
        wait_until(&what, || !is_running(id) && !is_running(child));
        drop(process);
        let (process, socket) = Process::connected(&place.store(), &[]);
        let mut vmm = Vmm::new(socket);
        vmm.open(&last);
        vmm.activate(true);
        assert!(vmm.guest(get("a", 4)).ends_with(b"last"), "{what}");
        vmm.finish();
        assert_eq!(process.end().0, 0);
    };
    for order in orders {
        run(order, false);
        run(order, true);
    }
}

/// Another start tries it all the time, but a store that has a VM never gets a second one.
#[test]
fn nobody_gets_the_store_between_two_processes() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (place, first) = Place::with_store();
    let (mut keeper, vmm) = Keeper::new(&place.store(), &[]);
    let mut vmm = Some(vmm);
    let of_vmm = vmm.as_mut().unwrap();
    of_vmm.open(&first);
    let mut last = of_vmm.activate(false);
    let is_over = AtomicBool::new(false);
    thread::scope(|scope| {
        let store = place.store();
        let is_over = &is_over;
        let other = scope.spawn(move || {
            let store = File::open(store).unwrap();
            let mut tries = 0_u64;
            while !is_over.load(Ordering::Relaxed) {
                assert!(store.try_lock().is_err(), "after {tries} tries");
                tries += 1;
            }
            tries
        });
        for round in 0..6 {
            match round % 3 {
                0 => kill(keeper.child(), libc::SIGKILL),
                1 => {
                    // It ends by itself, and could give the lock away.
                    vmm = None;
                    wait_until("the end", || children_of(keeper.id()).is_empty());
                }
                _ => {}
            }
            let new = vmm.insert(keeper.restart());
            new.open(&last);
            last = new.activate(true);
        }
        is_over.store(true, Ordering::Relaxed);
        println!("{} tries", other.join().unwrap());
    });
    vmm.unwrap().finish();
    assert_eq!(keeper.end().0, 0);
    wait_until("the end of the lock", || is_free(&place.store()));
}

/// The first 64 changes of a VM do not wait, but a new process does not give them again.
#[test]
fn a_restart_gives_no_more_changes() {
    let (place, first) = Place::with_store();
    let (mut keeper, mut vmm) = Keeper::new(&place.store(), &[]);
    vmm.open(&first);
    let last = vmm.activate(false);
    let mut value = 0_u8;
    let mut change = |vmm: &mut Vmm| {
        // The same one again would not be stored.
        value += 1;
        let request = GuestRequest::new(set("a", 7, &[value])).unwrap();
        vmm.0.start(Request::Guest(request), None).unwrap();
        let mut was_delayed = None;
        loop {
            match vmm.0.proceed().unwrap() {
                tivisor_common::variables::Progress::Waiting => {
                    thread::sleep(Duration::from_millis(1));
                }
                tivisor_common::variables::Progress::Saving { was_delayed: was } => {
                    was_delayed = Some(was);
                }
                tivisor_common::variables::Progress::Reply(_) => return was_delayed.unwrap(),
            }
        }
    };
    assert!((0..8).all(|_| !change(&mut vmm)));
    let begin = Instant::now();
    vmm = keeper.restart();
    vmm.open(&last);
    vmm.activate(true);
    // One in 250 milliseconds since the start. A slow one takes time from the waits, but not from the sum.
    for _ in 0..8 {
        change(&mut vmm);
    }
    let time = begin.elapsed();
    assert!(time >= Duration::from_millis(8 * 250), "{time:?}");
    vmm.finish();
    assert_eq!(keeper.end().0, 0);
}

#[test]
fn the_exit_code_tells_what_can_have_happened() {
    let (place, first) = Place::with_store();
    let before = place.names();
    // Without a VM.
    for steps in 0..3 {
        let (keeper, mut vmm) = Keeper::new(&place.store(), &[]);
        if steps >= 1 {
            vmm.open(&first);
        }
        if steps >= 2 {
            vmm.ask(Request::Prepare { creates: false });
        }
        drop(vmm);
        let (code, text) = keeper.end();
        assert_eq!(code, 1, "{text}");
        assert!(text.contains("the connection to the VMM has ended"));
        assert_eq!(text.lines().count(), 1, "{text}");
    }
    // The VMM hears of a refusal, and the reason is written once.
    let (keeper, mut vmm) = Keeper::new(&place.store(), &["--for-restore", "--new-store"]);
    assert!(matches!(vmm.try_open(1, Some(&first)), Reply::Refused(_)));
    drop(vmm);
    let (code, text) = keeper.end();
    assert_eq!((code, text.lines().count()), (1, 1), "{text}");
    assert!(text.contains(&format!("the store {:?}: ", place.store())));
    assert_eq!(place.names(), before);

    // With one, and whenever nobody knows any more.
    let (keeper, mut vmm) = Keeper::new(&place.store(), &[]);
    vmm.open(&first);
    vmm.activate(false);
    drop(vmm);
    assert_eq!(keeper.end().0, 3);
    let (mut keeper, vmm) = Keeper::new(&place.store(), &[]);
    drop(vmm);
    let new = keeper.restart();
    drop(new);
    let (code, text) = keeper.end();
    assert_eq!(code, 3, "{text}");

    // Something that no VMM sends. The variables still work, but not longer than
    // 30 seconds.
    let (own, other) = pair();
    let (own_control, control) = pair();
    let mut command = keep(&place.store(), &other, &control, &[]);
    let process = Process::start(&mut command);
    drop((other, control, command));
    let mut vmm = Vmm::new(own);
    vmm.open(&first);
    vmm.activate(false);
    let raw = Raw::new(own_control);
    raw.send(b"restart").unwrap();
    assert_eq!(raw.receive(), None);
    assert_eq!(vmm.result(set("a", 7, b"1")), 0);
    vmm.finish();
    let (code, text) = process.end_connected();
    assert_eq!(code, 0);
    assert!(text.contains("no message about a restart"), "{text}");
}

#[test]
fn only_correct_connections_are_used() {
    let (place, _) = Place::with_store();
    let null = || OwnedFd::from(File::open("/dev/null").unwrap());
    for (is_first, expected) in [(true, "to the VMM"), (false, "for restarts")] {
        let (_own, other) = pair();
        let (_own_control, control) = pair();
        let (other, control) = match is_first {
            true => (null(), control),
            false => (other, null()),
        };
        let mut command = keep(&place.store(), &other, &control, &[]);
        let process = Process::start(&mut command);
        drop((command, other, control, _own, _own_control));
        let (code, text) = process.end();
        assert_eq!(code, 1, "{text}");
        assert!(text.contains(expected), "{text}");
    }
    let store = place.store();
    let output = program()
        .arg("keep")
        .arg(&store)
        .args(["--fd", "77", "--control-fd", "78"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    // Nobody else is asked for a password or a store.
    let (own, other) = pair();
    let (own_control, control) = pair();
    let mut command = keep(&place.0.join("missing"), &other, &control, &[]);
    let (code, text) = Process::start(&mut command).end();
    assert!(code == 1 && text.contains("No such file"), "{text}");
    drop((own, own_control));
}

/// Both processes get the limit of `tivisor-launch`, and each has it for itself.
#[test]
fn the_parent_needs_little_memory() {
    let (place, first) = Place::with_store();
    let (mut keeper, mut vmm) = Keeper::with(&place.store(), &[], |command| {
        let limit = libc::rlimit {
            rlim_cur: ADDRESS_SPACE,
            rlim_max: ADDRESS_SPACE,
        };
        // SAFETY: the closure only makes a system call, and the kernel only reads the structure.
        unsafe {
            command.pre_exec(
                move || match libc::setrlimit(libc::RLIMIT_AS, &raw const limit) {
                    0 => Ok(()),
                    _ => Err(io::Error::last_os_error()),
                },
            )
        };
    });
    vmm.open(&first);
    let last = vmm.activate(false);
    let longest = vec![7; 65_000];
    for name in ["a", "b", "c", "d", "e"] {
        assert_eq!(vmm.result(set(name, 7, &longest)), 0);
    }
    for _ in 0..7 {
        vmm = keeper.restart();
        vmm.open(&last);
        vmm.activate(true);
        assert!(vmm.guest(get("e", longest.len())).ends_with(&longest));
    }
    for id in [keeper.id(), keeper.child()] {
        let size = |name| -> u64 {
            let size = status_of(&id.to_string(), name);
            size.strip_suffix(" kB").unwrap().parse().unwrap()
        };
        let (space, memory) = (size("VmPeak"), size("VmHWM"));
        println!("{space} KiB of address space, {memory} KiB of memory");
        assert!(space < 32 << 10 && memory < 16 << 10);
        if id == keeper.id() {
            // It has never had the variables, so its child cannot find older ones in its memory.
            assert!(size("VmData") < 1 << 10, "{}", size("VmData"));
        }
    }
    vmm.finish();
    assert_eq!(keeper.end().0, 0);
}

/// A VMM can wait for a long time until it asks for a new process, or never do it.
#[test]
fn the_parent_waits_without_using_the_cpu() {
    let (place, _) = Place::with_store();
    let (keeper, _vmm) = Keeper::new(&place.store(), &[]);
    let child = keeper.child();
    kill(child, libc::SIGKILL);
    wait_until("the end", || children_of(keeper.id()).is_empty());
    let ticks = || {
        let text = fs::read_to_string(format!("/proc/{}/stat", keeper.id())).unwrap();
        let fields = text.rsplit(')').next().unwrap().split_whitespace();
        let of_user_and_kernel = fields.skip(11).take(2);
        of_user_and_kernel
            .map(|t| t.parse::<u64>().unwrap())
            .sum::<u64>()
    };
    let before = ticks();
    thread::sleep(Duration::from_secs(1));
    let used = ticks() - before;
    assert!(used < 20, "{used}");
    let (code, text) = keeper.end();
    assert_eq!(code, 3);
    assert_eq!(text.matches("because of the signal 9").count(), 2, "{text}");
}
