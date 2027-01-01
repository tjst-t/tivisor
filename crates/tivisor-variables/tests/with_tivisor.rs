//! `tivisor run` and `tivisor-variables serve` together, with the real firmware and Linux.
//!
//! The guest changes one UEFI variable at each start, so its output tells which variables it has found:
//! it creates it, replaces it, deletes it, and begins again. If it ever got older variables, a step would
//! come twice.
//!
//! Most tests are ignored, because they need the image of `scripts/build-firmware.sh variables` and minutes.
//! `scripts/long-tests.sh variables` also builds the program `tivisor` that they use.

use std::fs;
use std::io::Read;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tivisor::ownership::{FileStore, Record, RecordStore, Usage};
use tivisor_common::generation::{Generation, GenerationNumber};
use tivisor_common::variables::{
    Client, GuestRequest, Hello, Image, Phase, Recorded, Reply, Request, Timeouts,
};

#[macro_use]
#[path = "../../tivisor/tests/common/mod.rs"]
mod common;
#[path = "../../tivisor/tests/common/boot.rs"]
mod boot;
#[path = "common/children.rs"]
mod children;
#[path = "../../tivisor/tests/common/directory.rs"]
mod directory;
#[path = "../../tivisor/tests/common/efi.rs"]
mod efi;
#[path = "with_tivisor/keep.rs"]
mod keep;
#[path = "../../tivisor/tests/common/pass.rs"]
mod pass;
#[path = "common/requests.rs"]
#[allow(dead_code, reason = "the tests in src/ use the rest")]
mod requests;
#[path = "with_tivisor/restore.rs"]
mod restore;
#[path = "with_tivisor/users.rs"]
mod users;
#[path = "../../tivisor-common/tests/common/variable_peer.rs"]
#[allow(dead_code, reason = "other crates use the rest")]
mod variable_peer;
use boot::VARIABLE_STEPS;
use directory::Directory;
use pass::pass;
use requests::{Random, long};
use variable_peer::pair;

/// Only for something that has gone wrong, also on a busy host.
const TIMEOUT: Duration = Duration::from_secs(300);
/// The number of the connection in the new processes.
const CONNECTION: i32 = 950;
const CONTROL: i32 = 951;
/// The GUID of the variables that UEFI itself defines.
const GLOBAL: [u8; 16] = [
    0x61, 0xdf, 0xe4, 0x8b, 0xca, 0x93, 0xd2, 0x11, 0xaa, 0x0d, 0x00, 0xe0, 0x98, 0x03, 0x2b, 0x8c,
];

fn tivisor() -> Command {
    let variables = Path::new(env!("CARGO_BIN_EXE_tivisor-variables"));
    let path = variables.with_file_name("tivisor");
    assert!(
        path.exists(),
        "{path:?} is missing; use scripts/long-tests.sh variables, which builds it"
    );
    Command::new(path)
}

#[track_caller]
fn wait_until(what: &str, mut is_true: impl FnMut() -> bool) {
    let start = Instant::now();
    while !is_true() {
        assert!(start.elapsed() < TIMEOUT, "not true in time: {what}");
        thread::sleep(Duration::from_millis(2));
    }
}

/// The exit code, the output and the messages.
#[track_caller]
fn run_to_end(command: &mut Command) -> (Option<i32>, String, String) {
    let output = command.stdin(Stdio::null()).output().unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    let code = output.status.code();
    (code, text(output.stdout), text(output.stderr))
}

/// The files of one VM.
struct Vm {
    files: Directory,
    /// The directory of the store, of which there can be several.
    store: PathBuf,
    /// How much longer each change of a variable takes than its file system.
    delay: Duration,
    /// The kind of the message that does not arrive any more. The test learns when it was sent.
    stops_at: Option<(u16, Sender<()>)>,
    /// Of `tivisor` and of `tivisor-variables`. By default, that of the test.
    users: Option<[u32; 2]>,
    /// The process with the variables is a child of `keep`, and can be replaced.
    has_keep: bool,
}

impl Vm {
    fn new() -> Self {
        let files = Directory::for_sockets();
        let image = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../.tmp/firmware/OVMF-variables.fd"
        );
        for (from, to) in [("", "image"), (".info", "image.info")] {
            let from = format!("{image}{from}");
            fs::copy(&from, files.0.join(to))
                .unwrap_or_else(|e| panic!("{from}: {e}; use scripts/build-firmware.sh variables"));
        }
        fs::write(files.0.join("empty"), vec![0; 1 << 20]).unwrap();
        efi::create_linux_disk(
            &files.0.join("linux"),
            &boot::kernel(),
            &boot::variable_initramfs(),
            "console=ttyS0 panic=-1",
        );
        let mut vm = Self {
            store: PathBuf::new(),
            delay: Duration::ZERO,
            stops_at: None,
            users: None,
            has_keep: false,
            files,
        };
        let generation = vm.create_store("store");
        let create = vm.ownership("create", &["--variables", &generation.to_string()]);
        assert_eq!(create, "");
        vm
    }

    fn path(&self, name: &str) -> PathBuf {
        self.files.0.join(name)
    }

    /// Uses a new store from now on.
    fn create_store(&mut self, name: &str) -> Generation {
        self.store = self.path(name);
        fs::create_dir(&self.store).unwrap();
        fs::set_permissions(&self.store, fs::Permissions::from_mode(0o700)).unwrap();
        let mut create = Command::new(env!("CARGO_BIN_EXE_tivisor-variables"));
        create.arg("create").arg(&self.store);
        let (code, output, errors) = run_to_end(create.args(["--template", "none"]));
        assert_eq!(code, Some(0), "{errors}");
        output.trim().parse().unwrap()
    }

    /// The output of a command for the record.
    #[track_caller]
    fn ownership(&self, name: &str, arguments: &[&str]) -> String {
        let mut command = tivisor();
        command.args(["ownership", name]).arg(self.path("record"));
        let (code, output, errors) = run_to_end(command.args(arguments));
        assert_eq!((code, &*errors), (Some(0), ""));
        output
    }

    fn record(&self) -> Record {
        let store = FileStore::open(&self.path("record")).unwrap();
        store.read().unwrap().unwrap()
    }

    fn generation(&self) -> Generation {
        let record = self.record();
        record.contents().generations.variables.clone().unwrap()
    }

    fn copy_store(&self, name: &str) -> PathBuf {
        let copy = self.path(name);
        fs::create_dir(&copy).unwrap();
        fs::set_permissions(&copy, fs::Permissions::from_mode(0o700)).unwrap();
        for file in fs::read_dir(&self.store).unwrap() {
            let file = file.unwrap();
            fs::copy(file.path(), copy.join(file.file_name())).unwrap();
        }
        copy
    }

    /// Both processes. With `has_name`, the socket has one.
    fn start(&self, claim: &str, has_name: bool) -> Processes {
        self.start_with(self.run(), claim, &[], has_name)
    }

    /// The command for a new start, without what a restore needs too.
    fn run(&self) -> Command {
        let mut vmm = tivisor();
        vmm.args(["run", "--cpus=2", "--memory-mib=1024"]);
        vmm.arg("--firmware").arg(self.path("image"));
        vmm
    }

    /// `arguments` are for the process with the variables.
    fn start_with(
        &self,
        mut vmm: Command,
        claim: &str,
        arguments: &[&str],
        has_name: bool,
    ) -> Processes {
        let mut service = Command::new(env!("CARGO_BIN_EXE_tivisor-variables"));
        service.arg(if self.has_keep { "keep" } else { "serve" });
        service.arg(&self.store).args(arguments);
        vmm.arg("--disk").arg(self.path("empty"));
        vmm.arg("--disk").arg(self.path("linux"));
        vmm.arg("--ownership").arg(self.path("record"));
        vmm.args(["--ownership-claim", claim]);
        let api = match self.users {
            None => self.path("api"),
            // The user of the VMM can only create files here.
            Some(_) => self.path("run/api"),
        };
        vmm.arg("--api").arg(&api);
        // A VMM that was killed leaves it.
        let _ = fs::remove_file(&api);
        if let Some([user, variables]) = self.users {
            vmm.uid(user).gid(user);
            service.uid(variables).gid(variables);
        }
        let ends = pair();
        let control = pair();
        if self.has_keep {
            assert!(!has_name);
            service.args(["--fd", &CONNECTION.to_string()]);
            service.args(["--control-fd", &CONTROL.to_string()]);
            vmm.arg("--failure-timeout=600");
            vmm.arg(format!(
                "--variables-with=renew-fd={CONTROL},fd={CONNECTION}"
            ));
            pass(&mut service, &ends.0, CONNECTION);
            pass(&mut service, &control.0, CONTROL);
            pass(&mut vmm, &ends.1, CONNECTION);
            pass(&mut vmm, &control.1, CONTROL);
        } else if has_name {
            let socket = self.path("variables");
            let _ = fs::remove_file(&socket);
            // SAFETY: the call has no operands.
            let user = unsafe { libc::geteuid() };
            service.arg("--socket").arg(&socket);
            service.arg("--peer-user").arg(user.to_string());
            vmm.arg(format!("--variables-with=socket={}", socket.display()));
        } else {
            service.arg("--fd").arg(CONNECTION.to_string());
            vmm.arg(format!("--variables-with=fd={CONNECTION}"));
            pass(&mut service, &ends.0, CONNECTION);
            pass(&mut vmm, &ends.1, CONNECTION);
        }
        let others = pair();
        if !self.delay.is_zero() || self.stops_at.is_some() {
            assert!(!has_name);
            pass(&mut vmm, &others.1, CONNECTION);
            let service = ends.1.try_clone().unwrap();
            let vmm = others.0.try_clone().unwrap();
            match &self.stops_at {
                Some((kind, stopped)) => relay_until(service, vmm, *kind, stopped),
                None => relay(service, vmm, self.delay),
            }
        }
        let processes = Processes {
            service: Process::start(&mut service),
            vmm: Process::start(&mut vmm),
            api,
        };
        // Each process notices when the other one has gone.
        drop((ends, others, control));
        processes
    }

    /// Asks the store of a stopped VM, and changes it if a request does.
    fn ask(&self, requests: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
        self.ask_in(Phase::Runtime, requests)
    }

    /// The same, when the VM has come to this phase.
    fn ask_in(&self, last: Phase, requests: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
        self.ask_with(last, |call| requests.into_iter().map(call).collect())
    }

    /// The same, with requests that depend on the replies.
    fn ask_with<T>(
        &self,
        last: Phase,
        ask: impl FnOnce(&mut dyn FnMut(Vec<u8>) -> Vec<u8>) -> T,
    ) -> T {
        let (own, other) = pair();
        let mut service = Command::new(env!("CARGO_BIN_EXE_tivisor-variables"));
        service.arg("serve").arg(&self.store);
        service.arg("--fd").arg(CONNECTION.to_string());
        pass(&mut service, &other, CONNECTION);
        let service = Process::start(&mut service);
        drop(other);
        let mut client = Client::new(own, Timeouts::USUAL).unwrap();
        let mut call = |request| client.call(request, None).unwrap();
        let record = self.record();
        let contents = record.contents();
        call(Request::Hello(Hello::new(Image::Variables)));
        call(Request::Open(Recorded {
            owner: contents.owner.number,
            generation: contents.generations.variables.clone(),
        }));
        let Reply::Prepared { generation, .. } = call(Request::Prepare { creates: false }) else {
            panic!("the reply is about another request");
        };
        call(Request::Activate(generation));
        for phase in [Phase::EndOfDxe, Phase::ReadyToBoot, Phase::Runtime] {
            call(Request::Phase(phase));
            if phase == last {
                break;
            }
        }
        let replies = ask(&mut |request| {
            let request = GuestRequest::new(request).unwrap();
            match call(Request::Guest(request)) {
                Reply::Guest(reply) => reply,
                other => panic!("{other:?}"),
            }
        });
        let Reply::Finished(Some(last)) = call(Request::Finish) else {
            panic!("there is no last generation");
        };
        assert_eq!(service.wait().0, Some(0));
        // As the VMM.
        let mut contents = contents.clone();
        contents.generations.variables = Some(last);
        let new = Record::new(contents).unwrap();
        let store = FileStore::open(&self.path("record")).unwrap();
        store.replace(Some(record.revision()), &new).unwrap();
        replies
    }

    /// The start is refused, and changes nothing.
    #[track_caller]
    fn is_refused(&self, claim: &str) {
        let before = self.record();
        let files = |vm: &Self| {
            let files = fs::read_dir(&vm.store).unwrap();
            let read = |path: PathBuf| (path.clone(), fs::read(path).unwrap());
            let mut files: Vec<_> = files.map(|file| read(file.unwrap().path())).collect();
            files.sort();
            files
        };
        let store = files(self);
        let processes = self.start(claim, false);
        let (code, output, errors) = processes.vmm.wait();
        println!("refused: {errors}");
        assert_eq!((code, &*output), (Some(1), ""), "{errors}");
        processes.service.wait();
        assert_eq!(self.record(), before);
        assert!(files(self) == store, "{errors}");
    }
}

/// Killed at the end of the test.
struct Process {
    child: Child,
    output: Arc<Mutex<Vec<u8>>>,
    errors: Arc<Mutex<Vec<u8>>>,
    readers: Vec<thread::JoinHandle<()>>,
}

impl Process {
    fn start(command: &mut Command) -> Self {
        command.stdin(Stdio::null());
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let mut readers = Vec::new();
        let mut collect = |mut from: Box<dyn Read + Send>| {
            let bytes = Arc::new(Mutex::new(Vec::new()));
            let to = Arc::clone(&bytes);
            readers.push(thread::spawn(move || {
                let mut data = [0; 4096];
                while let Ok(len @ 1..) = from.read(&mut data) {
                    to.lock().unwrap().extend(&data[..len]);
                }
            }));
            bytes
        };
        let output = collect(Box::new(child.stdout.take().unwrap()));
        let errors = collect(Box::new(child.stderr.take().unwrap()));
        Self {
            child,
            output,
            errors,
            readers,
        }
    }

    fn output(&self) -> String {
        String::from_utf8_lossy(&self.output.lock().unwrap()).into_owned()
    }

    fn errors(&self) -> String {
        String::from_utf8_lossy(&self.errors.lock().unwrap()).into_owned()
    }

    fn has_ended(&mut self) -> bool {
        self.child.try_wait().unwrap().is_some()
    }

    /// The exit code, the output and the messages.
    #[track_caller]
    fn wait(mut self) -> (Option<i32>, String, String) {
        wait_until("the end", || self.has_ended());
        for reader in self.readers.drain(..) {
            reader.join().unwrap();
        }
        let errors = String::from_utf8_lossy(&self.errors.lock().unwrap()).into_owned();
        (self.child.wait().unwrap().code(), self.output(), errors)
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Processes {
    service: Process,
    vmm: Process,
    api: PathBuf,
}

impl Processes {
    #[track_caller]
    fn wait_for(&mut self, text: &str) {
        wait_until(text, || {
            let has_ended = self.vmm.has_ended();
            let output = self.vmm.output();
            if output.contains(text) {
                return true;
            }
            let errors = self.vmm.errors.lock().unwrap();
            let errors = String::from_utf8_lossy(&errors);
            assert!(!has_ended, "{errors}\n{output}");
            false
        });
    }

    /// Ends the VM as a power cut does. Returns the output of the guest.
    #[track_caller]
    fn terminate(self) -> String {
        let mut terminate = tivisor();
        terminate.args(["terminate", "--api"]).arg(&self.api);
        assert_eq!(run_to_end(&mut terminate).0, Some(0));
        let (code, output, errors) = self.vmm.wait();
        assert_eq!(code, Some(0), "{errors}");
        let (code, _, errors) = self.service.wait();
        assert_eq!(code, Some(0), "{errors}");
        output
    }
}

/// Copies all packets between the processes, and is late with the reply after each change.
fn relay(service: OwnedFd, vmm: OwnedFd, delay: Duration) {
    /// `Saving`, which comes before the real reply.
    const SAVING: [u8; 2] = 0xc001_u16.to_le_bytes();
    let ends = Arc::new((service, vmm));
    let requests = Arc::clone(&ends);
    thread::spawn(move || while copy(&requests.1, &requests.0).is_some() {});
    thread::spawn(move || {
        let mut is_saving = false;
        loop {
            if is_saving {
                thread::sleep(delay);
            }
            match copy(&ends.0, &ends.1) {
                Some(kind) => is_saving = kind == SAVING,
                None => return,
            }
        }
    });
}

/// Copies all packets until one has this kind, whoever sends it. From then on, nothing arrives.
fn relay_until(service: OwnedFd, vmm: OwnedFd, kind: u16, stopped: &Sender<()>) {
    let ends = Arc::new((service, vmm));
    for is_reply in [false, true] {
        let (ends, stopped) = (Arc::clone(&ends), stopped.clone());
        thread::spawn(move || {
            let (from, to) = match is_reply {
                true => (&ends.0, &ends.1),
                false => (&ends.1, &ends.0),
            };
            let accepts = |start: [u8; 2]| u16::from_le_bytes(start) != kind;
            let mut has_stopped = false;
            while let Some(start) = copy_if(from, to, |start| !has_stopped && accepts(start)) {
                if !accepts(start) {
                    has_stopped = true;
                    let _ = stopped.send(());
                }
            }
        });
    }
}

/// Returns the start of the packet. If one side has ended, this ends the other one.
fn copy(from: &OwnedFd, to: &OwnedFd) -> Option<[u8; 2]> {
    copy_if(from, to, |_| true)
}

/// The same, but only sends what `accepts` allows.
fn copy_if(
    from: &OwnedFd,
    to: &OwnedFd,
    mut accepts: impl FnMut([u8; 2]) -> bool,
) -> Option<[u8; 2]> {
    let mut packet = vec![0_u8; 1 << 17];
    // SAFETY: the buffer is valid for the call and has this length.
    let len = unsafe {
        libc::recv(
            from.as_raw_fd(),
            packet.as_mut_ptr().cast(),
            packet.len(),
            0,
        )
    };
    if len > 0 && !accepts([packet[0], packet[1]]) {
        return Some([packet[0], packet[1]]);
    }
    // SAFETY: the buffer is valid for the call and has at least this length.
    let sent = unsafe {
        let len = usize::try_from(len).unwrap_or(0);
        libc::send(
            to.as_raw_fd(),
            packet.as_ptr().cast(),
            len,
            libc::MSG_NOSIGNAL,
        )
    };
    if len <= 0 || sent != len {
        for end in [from, to] {
            // SAFETY: the call has no memory operand.
            unsafe { libc::shutdown(end.as_raw_fd(), libc::SHUT_RDWR) };
        }
        return None;
    }
    Some([packet[0], packet[1]])
}

/// The steps that the guest has told, as positions in [`VARIABLE_STEPS`].
fn steps(output: &str) -> Vec<usize> {
    let step = |line: &str| VARIABLE_STEPS.iter().position(|step| line.contains(step));
    output.lines().filter_map(step).collect()
}

/// Whether each step follows the last one. After an end by force, the guest can have done one step
/// without telling it.
#[derive(Debug, Default)]
struct Order {
    last: Option<usize>,
    may_miss_one: bool,
}

impl Order {
    #[track_caller]
    fn add(&mut self, output: &str) {
        for step in steps(output) {
            let expected = self.last.map_or(0, |last| (last + 1) % 3);
            let is_right = step == expected || self.may_miss_one && step == (expected + 1) % 3;
            assert!(is_right, "{step} after {self:?}: {output}");
            self.last = Some(step);
            self.may_miss_one = false;
        }
        self.may_miss_one = true;
    }
}

/// The value of a variable of UEFI, if it exists.
fn global(vm: &Vm, name: &str) -> Option<Vec<u8>> {
    let mut request = requests::get(name, 1024);
    request[40..56].copy_from_slice(&GLOBAL);
    let reply = vm.ask(vec![request]).remove(0);
    let value = 76 + requests::text(name).len();
    let len = long(&reply, 56) as usize;
    (long(&reply, 32) == 0).then(|| reply[value..value + len].to_vec())
}

#[test]
#[ignore = "needs the firmware and minutes"]
fn linux_keeps_its_variables() {
    let vm = Vm::new();
    let mut order = Order::default();
    let mut boot_order = None;
    for (i, has_name) in [false, true, false].into_iter().enumerate() {
        let start = Instant::now();
        let mut processes = vm.start("continues", has_name);
        // Two starts of the guest, with a reset between them.
        for step in 0..2 {
            processes.wait_for(VARIABLE_STEPS[(2 * i + step) % 3]);
            println!("run {i}: step {step} after {:?}", start.elapsed());
        }
        let output = processes.terminate();
        boot::has_no_problems_with_firmware(&output);
        order.add(&output);
        assert_eq!(vm.record().contents().usage, Usage::Stopped);
        let now = global(&vm, "BootOrder").expect("the firmware has written it");
        assert!(now.len() >= 4, "{now:?}");
        assert_eq!(*boot_order.get_or_insert(now.clone()), now);
    }

    // The order of the guest, as `efibootmgr` sets it. The firmware puts the disks into the order of the
    // command line again.
    let mut turned: Vec<_> = boot_order.unwrap();
    turned.rotate_left(2);
    let mut request = requests::set("BootOrder", 7, &turned);
    request[40..56].copy_from_slice(&GLOBAL);
    assert_eq!(long(&vm.ask(vec![request])[0], 32), 0);
    assert_eq!(global(&vm, "BootOrder"), Some(turned.clone()));
    let mut processes = vm.start("continues", false);
    processes.wait_for("TiVisor: ");
    order.add(&processes.terminate());
    let last = global(&vm, "BootOrder");
    println!("BootOrder {turned:?} is {last:?} after another start");
}

/// Ends the processes at any moment. Every next start is possible without a new decision of the user, and
/// has the newest variables. Older copies of the store are refused.
#[test]
#[ignore = "needs the firmware and minutes"]
fn a_start_after_a_crash_never_has_older_variables() {
    let number = |name: &str, default| {
        std::env::var(name).map_or(default, |value| value.parse().expect("it is a number"))
    };
    let rounds = number("TIVISOR_VARIABLE_CRASHES", 25);
    let seed = number("TIVISOR_VARIABLE_CRASHES_SEED", 1);
    println!("TIVISOR_VARIABLE_CRASHES_SEED={seed}");
    let mut random = Random(seed);
    let mut vm = Vm::new();
    let mut order = Order::default();
    let mut crashes = [0; 3];
    let mut old: Option<(PathBuf, Generation)> = None;
    let mut refused = 0;
    for round in 0..rounds {
        let mut processes = vm.start("continues", random.below(2) == 0);
        // Most of the changes come from the firmware, in the first seconds.
        let time =
            Duration::from_millis(random.next() % if round % 2 == 0 { 1500 } else { 12_000 });
        thread::sleep(time);
        let kind = random.below(3);
        if kind != 1 {
            processes.vmm.child.kill().unwrap();
        }
        if kind != 0 {
            processes.service.child.kill().unwrap();
        }
        let (code, output, errors) = processes.vmm.wait();
        println!("{round}: {time:?}, {kind}: {code:?} {:?}", steps(&output));
        match kind {
            // Nothing of the VM runs without its variables. Before that, everything is as before.
            1 => assert!(matches!(code, Some(1 | 3)), "{errors}\n{output}"),
            _ => assert_eq!(code, None, "{errors}"),
        }
        processes.service.wait();
        order.add(&output);
        crashes[kind] += 1;

        let now = vm.generation();
        if let Some((copy, then)) = &old
            && then.number < now.number
        {
            let newest = std::mem::replace(&mut vm.store, copy.clone());
            vm.is_refused("continues");
            vm.store = newest;
            refused += 1;
            fs::remove_dir_all(copy).unwrap();
            old = None;
        }
        if old.is_none() {
            old = Some((vm.copy_store(&format!("copy {round}")), now));
        }
    }
    let mut processes = vm.start("continues", false);
    processes.wait_for("TiVisor: ");
    order.add(&processes.terminate());
    println!("{crashes:?} crashes, {refused} old copies were refused");
    assert!(crashes.iter().all(|&count| count > 0) || rounds < 25);
    assert!(refused > 0 || rounds < 25);
}

/// The number of the owner rises when the VM moves to another host. With the record from before, the
/// store is newer than that, and with the store from before, it is older. Neither starts.
#[test]
#[ignore = "needs the firmware and minutes"]
fn an_owner_from_before_cannot_start_the_vm() {
    let mut vm = Vm::new();
    let old_store = vm.copy_store("old store");
    let files = FileStore::open(&vm.path("record")).unwrap();
    let old = vm.record();
    let mut contents = old.contents().clone();
    contents.owner.number += 1;
    let raised = Record::new(contents).unwrap();
    files.replace(Some(old.revision()), &raised).unwrap();
    let mut processes = vm.start("continues", false);
    processes.wait_for(VARIABLE_STEPS[0]);
    let mut order = Order::default();
    order.add(&processes.terminate());
    let last = vm.record();
    let generation = vm.generation();
    assert_eq!(generation.number.owner, 2);

    let is_refused = |vm: &Vm| {
        vm.is_refused("continues");
        vm.is_refused("unknown");
        vm.is_refused("rolled-back");
    };
    files.replace(Some(last.revision()), &old).unwrap();
    is_refused(&vm);
    files.replace(Some(old.revision()), &last).unwrap();
    let store = std::mem::replace(&mut vm.store, old_store);
    is_refused(&vm);

    vm.store = store;
    let mut processes = vm.start("continues", false);
    processes.wait_for("TiVisor: ");
    order.add(&processes.terminate());
    let first = GenerationNumber {
        owner: 2,
        sequence: 0,
    };
    assert!(vm.generation().number > first);
}

/// The steps in `docs/uefi-variables.md` if the store is lost and nothing else helps.
#[test]
#[ignore = "needs the firmware and minutes"]
fn a_vm_can_get_a_new_store() {
    let mut vm = Vm::new();
    let mut processes = vm.start("continues", false);
    processes.wait_for(VARIABLE_STEPS[0]);
    processes.terminate();
    let lost = std::mem::take(&mut vm.store);

    let new = vm.create_store("new store");
    // The new store alone is not that of the VM.
    vm.is_refused("continues");
    vm.is_refused("rolled-back");
    let shown = vm.ownership("show", &[]);
    let revision = shown
        .lines()
        .find_map(|line| line.strip_prefix("Revision:"));
    let revision = revision.unwrap().trim();
    let new = new.to_string();
    let output = vm.ownership("set-variables", &["--revision", revision, "--to", &new]);
    assert!(output.starts_with("Revision:"), "{output}");
    assert!(vm.ownership("show", &[]).contains("Chosen:"), "{shown}");

    // From now on, the other one is refused, also if somebody finds it again.
    let store = std::mem::replace(&mut vm.store, lost.clone());
    vm.is_refused("continues");
    vm.is_refused("rolled-back");
    vm.store = store;
    let mut processes = vm.start("continues", false);
    // The variable is gone with the old store, and the VM works.
    processes.wait_for(VARIABLE_STEPS[0]);
    processes.wait_for(VARIABLE_STEPS[1]);
    processes.terminate();
    vm.store = lost;
    vm.is_refused("continues");
    vm.is_refused("rolled-back");
}

/// Fills the store with values of `size` bytes, until there is no room for one of 1 byte.
fn fill(vm: &Vm, phase: Phase, mut size: usize) {
    const OUT_OF_RESOURCES: u64 = requests::error(9);
    let mut count = 0;
    loop {
        // More at once would have to wait.
        let names = (0..60).map(|i| format!("Fill{}", count + i));
        let requests = names.map(|name| requests::set(&name, 7, &vec![0x5a; size]));
        let replies = vm.ask_in(phase, requests.collect());
        let is_stored = |reply: &Vec<u8>| match long(reply, 32) {
            0 => true,
            OUT_OF_RESOURCES => false,
            other => panic!("{other:x}"),
        };
        let stored = replies.iter().filter(|&reply| is_stored(reply)).count();
        // A name that was refused is free, but smaller values can have been stored after it.
        count += 60;
        if stored == 60 {
            continue;
        }
        if size == 1 {
            println!("{phase:?}: full");
            return;
        }
        size /= 2;
    }
}

/// The guest can use everything that it is allowed to, and the VM still starts, again and again.
#[test]
#[ignore = "needs the firmware and minutes"]
fn linux_starts_with_a_full_store() {
    for (phase, size) in [
        (Phase::Runtime, 60_000),
        (Phase::Runtime, 1),
        (Phase::ReadyToBoot, 60_000),
        (Phase::ReadyToBoot, 1),
    ] {
        let vm = Vm::new();
        fill(&vm, phase, size);
        for _ in 0..2 {
            let mut processes = vm.start("continues", false);
            // The guest has no room for its variable, but gets as far as this, twice.
            wait_until("two starts", || {
                assert!(!processes.vmm.has_ended());
                processes
                    .vmm
                    .output()
                    .matches("Run /init as init process")
                    .count()
                    >= 2
            });
            processes.terminate();
        }
    }
}

/// Each change takes a second longer. The guest waits, and has no other problem.
#[test]
#[ignore = "needs the firmware and minutes"]
fn linux_waits_for_a_slow_store() {
    let mut vm = Vm::new();
    vm.delay = Duration::from_secs(1);
    let start = Instant::now();
    let mut processes = vm.start("continues", false);
    processes.wait_for(VARIABLE_STEPS[0]);
    println!("the first start took {:?}", start.elapsed());
    processes.wait_for(VARIABLE_STEPS[1]);
    let output = processes.terminate();
    assert!(start.elapsed() > Duration::from_secs(20));
    boot::has_no_problems_with_firmware(&output);
    assert_eq!(steps(&output), [0, 1]);
}
