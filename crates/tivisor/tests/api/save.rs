//! `Save` and its jobs, with the real program and all of its restrictions.

use std::os::fd::FromRawFd;
use std::os::unix::fs::FileExt;

use tivisor::saved::SavedState;

use super::*;

#[path = "save_command.rs"]
mod command;

const MIB: u64 = 1 << 20;

// Sends back each character of the serial port, plus one.
machine_code!(
    echo,
    "mov edx, 0x3fd",
    "2: in al, dx",
    "test al, 1",
    "jz 2b",
    "mov edx, 0x3f8",
    "in al, dx",
    "inc al",
    "out dx, al",
    "mov edx, 0x3fd",
    "jmp 2b",
);

// Writes the number of the round to all of its memory between 32 and 48 MiB, again and again, and
// prints a character each time.
machine_code!(
    write_memory,
    "xor ebx, ebx",
    "2: inc ebx",
    "mov eax, ebx",
    "mov edi, 0x2000000",
    "mov ecx, 0x400000",
    "cld",
    "rep stosd",
    "mov edx, 0x3f8",
    "mov al, 0x2e",
    "out dx, al",
    "jmp 2b",
);

/// Two new files, which are only in memory.
struct Files {
    state: File,
    ram: File,
}

impl Files {
    fn new() -> Self {
        let create = || {
            // SAFETY: the name is a valid string, and the result is a new descriptor.
            unsafe {
                let fd = libc::memfd_create(c"saved".as_ptr(), libc::MFD_CLOEXEC);
                assert!(fd >= 0, "{}", io::Error::last_os_error());
                File::from_raw_fd(fd)
            }
        };
        Self {
            state: create(),
            ram: create(),
        }
    }

    /// Both are complete and belong together.
    #[track_caller]
    fn check(&self) {
        let state = SavedState::read_from_file(&self.state).unwrap();
        assert_eq!(state.contents.configuration.ram(), 64 * MIB);
        let mut header = [0; 4096];
        self.ram.read_exact_at(&mut header, 0).unwrap();
        assert_ne!(header, [0; 4096]);
    }
}

/// Sends a request to save the VM. Returns the reply.
#[track_caller]
fn try_save(socket: &Path, id: &str, state: &File, ram: &File) -> String {
    let mut client = connect(socket).unwrap();
    send_save(&client, id, state, ram);
    receive(&mut client).unwrap()
}

#[track_caller]
fn send_save(client: &UnixStream, id: &str, state: &File, ram: &File) {
    let request = format!(
        "{{\"method\":\"{VM}.Save\",\"parameters\":{{\"request_id\":\"{id}\",\"timeout_ms\":600000,\
         \"state_descriptor\":0,\"ram_descriptor\":1}}}}\0"
    );
    let files = [state.as_raw_fd(), ram.as_raw_fd()];
    let sent = send_descriptors(client, request.as_bytes(), &files).unwrap();
    assert_eq!(sent, request.len());
}

/// The value of a text in a reply.
#[track_caller]
fn member<'a>(reply: &'a str, name: &str) -> &'a str {
    let (_, rest) = reply
        .split_once(&format!("\"{name}\":\""))
        .unwrap_or_else(|| panic!("{name} is not in {reply}"));
    rest.split_once('"').unwrap().0
}

/// Saves the VM. Returns the job when it has ended.
#[track_caller]
fn save(vmm: &mut Vmm, id: &str, files: &Files) -> String {
    let reply = try_save(&vmm.socket, id, &files.state, &files.ram);
    wait_for_job(vmm, member(&reply, "id"))
}

#[track_caller]
fn wait_for_job(vmm: &mut Vmm, id: &str) -> String {
    let get = format!("{{\"method\":\"{VM}.GetJob\",\"parameters\":{{\"id\":\"{id}\"}}}}\0");
    let mut job = String::new();
    vmm.wait_until("the job ends", |vmm| {
        job = call(&mut connect(&vmm.socket).unwrap(), get.as_bytes()).unwrap();
        member(&job, "state") != "running"
    });
    job
}

#[track_caller]
fn state_of(vmm: &Vmm) -> String {
    let status = call(
        &mut connect(&vmm.socket).unwrap(),
        &request(&format!("{VM}.GetStatus")),
    );
    member(&status.unwrap(), "state").into()
}

#[track_caller]
fn resume(vmm: &mut Vmm) {
    let request =
        format!("{{\"method\":\"{VM}.Resume\",\"parameters\":{{\"timeout_ms\":600000}}}}\0");
    let reply = call(&mut connect(&vmm.socket).unwrap(), request.as_bytes()).unwrap();
    assert!(reply.starts_with(r#"{"parameters""#), "{reply}");
}

/// A VM with a disk, which has to be flushed.
fn start(files: &Directory, code: &[u8]) -> (Vmm, u64) {
    let disk = files.0.join("disk");
    File::create(&disk).unwrap().set_len(MIB).unwrap();
    let socket = files.socket();
    let arguments = ["--api".as_ref(), &*socket, "--disk".as_ref(), &disk];
    let mut vmm = Vmm::start_with(&arguments, &socket, &files.kernel(code));
    vmm.first_connection();
    let before = vmm.descriptors_without_clients();
    (vmm, before)
}

/// The directory of the disks allows direct I/O.
fn directory() -> Directory {
    Directory::for_sockets()
}

#[test]
fn a_saved_vm_waits_until_it_is_resumed_and_can_be_saved_again() {
    let directory = directory();
    let (mut vmm, before) = start(&directory, write_memory());
    for i in 0..5 {
        let files = Files::new();
        let job = save(&mut vmm, &format!("s-{i}"), &files);
        assert_eq!(member(&job, "state"), "succeeded", "{job}");
        assert_contains(&job, &[r#""done_bytes":67108864,"total_bytes":67108864,"#]);
        assert_eq!(state_of(&vmm), "paused");
        files.check();
        // All is written, and nothing changes any more.
        let printed = vmm.printed.load(Ordering::Relaxed);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(vmm.printed.load(Ordering::Relaxed), printed);
        // The same request again changes nothing, not even with other files.
        let others = Files::new();
        let reply = try_save(&vmm.socket, &format!("s-{i}"), &others.state, &others.ram);
        assert_eq!(member(&reply, "id"), format!("job-{}", i + 1), "{reply}");
        assert_eq!(others.ram.metadata().unwrap().len(), 0);
        resume(&mut vmm);
        vmm.wait_for_guest();
        wait_for_descriptors(&mut vmm, before);
    }
    terminate(&vmm.socket, &[]);
    assert_eq!(vmm.wait().code(), Some(0), "{}", vmm.errors());
}

/// A second user can continue the VM and pause it again. Its state looks the same then, but to end it
/// would lose what the guest has done.
#[test]
fn the_end_of_a_saved_vm_can_depend_on_its_job() {
    let directory = directory();
    let (mut vmm, _) = start(&directory, write_memory());
    let end = |vmm: &Vmm, id: &str| {
        let request = format!(
            "{{\"method\":\"{VM}.Terminate\",\"parameters\":{{\"unchanged_since\":\"{id}\"}}}}\0"
        );
        call(&mut connect(&vmm.socket).unwrap(), request.as_bytes())
    };
    let refused = |reply: io::Result<String>, name: &str| {
        let reply = reply.unwrap();
        let expected = format!(r#"{{"error":"{VM}.{name}","#);
        assert!(reply.starts_with(&expected), "{reply}");
    };
    refused(end(&vmm, "job-1"), "JobNotFound");
    let job = save(&mut vmm, "a", &Files::new());
    assert_contains(&job, &[r#""boot":0,"vm_unchanged":true,"#]);
    resume(&mut vmm);
    vmm.wait_for_guest();
    let (code, _, errors) = in_time("pause", &vmm.socket, &[]);
    assert!(code == Some(0) || errors.contains("NotAllowed"), "{errors}");
    refused(end(&vmm, "job-1"), "ChangedSinceSave");
    assert_eq!(state_of(&vmm), "paused");
    let job = wait_for_job(&mut vmm, "job-1");
    assert_contains(&job, &[r#""boot":0,"vm_unchanged":false,"#]);

    let job = save(&mut vmm, "b", &Files::new());
    assert_contains(&job, &[r#""vm_unchanged":true,"#]);
    refused(end(&vmm, "job-1"), "ChangedSinceSave");
    // The reply can be late, but then the process ends too.
    if let Ok(reply) = end(&vmm, "job-2") {
        assert!(reply.starts_with(r#"{"parameters""#), "{reply}");
    }
    assert_eq!(vmm.wait().code(), Some(0), "{}", vmm.errors());
}

/// The guest only stands still for a file that a save could write to.
#[test]
fn no_file_is_changed_that_is_not_new() {
    let directory = directory();
    let (mut vmm, before) = start(&directory, tick());
    let path = directory.0.join("disk");
    let disk = File::options().write(true).open(&path).unwrap();
    let read_only = File::open(&path).unwrap();
    let files = Files::new();
    let (_reader, pipe) = io::pipe().unwrap();
    let pipe = File::from(std::os::fd::OwnedFd::from(pipe));
    for (i, (state, ram, reason)) in [
        // The disk of the VM, for example.
        (&disk, &files.ram, "not_empty"),
        (&files.state, &disk, "not_empty"),
        (&files.state, &read_only, "wrong_access"),
        (&files.state, &files.state, "same_file"),
        (&pipe, &files.ram, "not_a_regular_file"),
    ]
    .into_iter()
    .enumerate()
    {
        let reply = try_save(&vmm.socket, &format!("s-{i}"), state, ram);
        let start = format!(r#"{{"error":"{VM}.DescriptorRejected""#);
        assert!(reply.starts_with(&start), "{reply}");
        assert_eq!(member(&reply, "reason"), reason, "{reply}");
        wait_for_descriptors(&mut vmm, before);
    }
    assert_eq!(fs::read(&path).unwrap(), vec![0; MIB as usize]);
    let jobs = call(
        &mut connect(&vmm.socket).unwrap(),
        &request(&format!("{VM}.ListJobs")),
    );
    assert_eq!(jobs.unwrap(), r#"{"parameters":{"jobs":[]}}"#);
    vmm.wait_for_guest();
}

/// Lets no file of the process be longer than this.
fn limit_file_size(vmm: &Vmm, limit: u64) {
    let limit = libc::rlimit {
        rlim_cur: limit,
        rlim_max: libc::RLIM_INFINITY,
    };
    // SAFETY: the call reads one structure.
    let result = unsafe {
        libc::prlimit(
            vmm.process.id() as i32,
            libc::RLIMIT_FSIZE,
            &limit,
            std::ptr::null_mut(),
        )
    };
    assert_eq!(result, 0, "{}", io::Error::last_os_error());
}

/// As if the file system was full: the size of the files is limited.
#[test]
fn the_guest_and_the_console_go_on_after_a_save_that_fails() {
    let directory = directory();
    let socket = directory.socket();
    let mut vmm = Vmm::start(&socket, &directory.kernel(echo()));
    vmm.first_connection();
    vmm.wait_until("the guest runs", |vmm| state_of(vmm) == "running");
    let mut console = connect(&socket).unwrap();
    let open = format!("{{\"method\":\"{VM}.OpenConsole\",\"upgrade\":true}}\0");
    let reply = call(&mut console, open.as_bytes()).unwrap();
    assert!(reply.starts_with(r#"{"parameters""#), "{reply}");
    let mut use_console = |character: u8| {
        console.write_all(&[character]).unwrap();
        let mut echo = [0];
        console.read_exact(&mut echo).unwrap();
        assert_eq!(echo, [character + 1]);
    };
    use_console(b'a');
    // Another test can start a process at any time. It has a copy of our connections for a moment,
    // so the VMM can see the end of an earlier one late.
    vmm.wait_until("only the console is connected", |vmm| vmm.sockets() == 2);
    let open = vmm.descriptors();
    for limit in [0, 4096, 64 * MIB] {
        limit_file_size(&vmm, limit);
        let job = save(&mut vmm, &format!("s-{limit}"), &Files::new());
        assert_eq!(member(&job, "state"), "failed", "{job}");
        assert_eq!(member(&job, "code"), "FileNotWritten", "{job}");
        assert_eq!(state_of(&vmm), "running");
        use_console(b'b');
        wait_for_descriptors(&mut vmm, open);
    }
    limit_file_size(&vmm, libc::RLIM_INFINITY);
    let files = Files::new();
    let job = save(&mut vmm, "good", &files);
    assert_eq!(member(&job, "state"), "succeeded", "{job}");
    files.check();
    resume(&mut vmm);
    use_console(b'c');
    // The last save has succeeded, but its data are not the newest state any more.
    terminate(&socket, &[]);
    assert_eq!(vmm.wait().code(), Some(0), "{}", vmm.errors());
    let errors = vmm.errors();
    assert_eq!(
        errors.matches("the VM was not saved").count(),
        3,
        "{errors}"
    );
}

/// A client that leaves changes nothing, and finds the job with its own ID.
#[test]
fn a_save_goes_on_without_its_client() {
    let directory = directory();
    let (mut vmm, before) = start(&directory, write_memory());
    let files = Files::new();
    let client = connect(&vmm.socket).unwrap();
    send_save(&client, "a", &files.state, &files.ram);
    drop(client);
    // The API can only have read a part of that when this comes. It refuses the second one then, or
    // has never seen the first one.
    let mut job = String::new();
    let start = Instant::now();
    while !job.starts_with(r#"{"parameters""#) {
        assert!(start.elapsed() < TIMEOUT, "{job}");
        job = try_save(&vmm.socket, "a", &files.state, &files.ram);
    }
    let job = wait_for_job(&mut vmm, member(&job, "id"));
    assert_eq!(member(&job, "id"), "job-1", "{job}");
    assert_eq!(member(&job, "state"), "succeeded", "{job}");
    files.check();
    wait_for_descriptors(&mut vmm, before);
}

/// Everything that can end a save comes at some moment of it. The process always answers, and
/// nothing is left.
#[test]
fn a_save_can_be_ended_at_any_moment() {
    let directory = directory();
    let (mut vmm, before) = start(&directory, write_memory());
    // One that nobody disturbs, to know how long it takes here and now.
    let files = Files::new();
    let begin = Instant::now();
    let job = save(&mut vmm, "first", &files);
    let duration = begin.elapsed();
    assert_eq!(member(&job, "state"), "succeeded", "{job}");
    resume(&mut vmm);
    vmm.wait_for_guest();
    let mut states = Vec::new();
    for i in 0..60 {
        let files = Files::new();
        let reply = try_save(&vmm.socket, &format!("s-{i}"), &files.state, &files.ram);
        if reply.contains("TooManyRequests") {
            break;
        }
        let id = member(&reply, "id").to_owned();
        // Some at once, because a save can be faster than the first one. Then until after the usual
        // end.
        thread::sleep(duration * (i / 2_u32).saturating_sub(3) / 3);
        let request = match i % 2 {
            0 => format!("{{\"method\":\"{VM}.CancelJob\",\"parameters\":{{\"id\":\"{id}\"}}}}\0"),
            _ => format!("{{\"method\":\"{VM}.Reset\"}}\0"),
        };
        let reply = call(&mut connect(&vmm.socket).unwrap(), request.as_bytes()).unwrap();
        assert!(reply.starts_with(r#"{"parameters""#), "{reply}");
        let job = wait_for_job(&mut vmm, &id);
        states.push((i % 2, member(&job, "state").to_owned()));
        match member(&job, "state") {
            "succeeded" => {
                files.check();
                resume(&mut vmm);
            }
            "canceled" => {
                let code = ["Canceled", "Reset"][(i % 2) as usize];
                assert_eq!(member(&job, "code"), code, "{job}");
            }
            _ => panic!("{job}"),
        }
        vmm.wait_for_guest();
        wait_for_descriptors(&mut vmm, before);
    }
    // 16 jobs are kept for a while, also the first one.
    assert_eq!(states.len(), 15);
    for i in 0..2 {
        assert!(states.contains(&(i, "canceled".into())), "{states:?}");
    }
}

/// The firmware has variables that cannot be saved yet.
#[test]
fn a_vm_with_a_firmware_refuses_a_save_and_tells_why() {
    let directory = directory();
    let firmware = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.tmp/firmware/OVMF.fd");
    let socket = directory.socket();
    let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
    command.args(["run", "--cpus=1", "--memory-mib=256", "--firmware"]);
    let disk = directory.0.join("disk");
    File::create(&disk).unwrap().set_len(MIB).unwrap();
    command.arg(firmware).arg("--disk").arg(disk);
    command.arg("--api").arg(&socket);
    let mut vmm = Vmm::start_command(command, &socket);
    vmm.first_connection();
    vmm.wait_until("the guest runs", |vmm| state_of(vmm) == "running");
    let before = vmm.descriptors_without_clients();
    let files = Files::new();
    let reply = try_save(&vmm.socket, "a", &files.state, &files.ram);
    let start = format!(r#"{{"error":"{VM}.OperationBlocked""#);
    assert!(reply.starts_with(&start), "{reply}");
    let expected = [
        r#""code":"machine_not_saveable""#,
        r#""retry":"never""#,
        "a VM that starts with a firmware (--firmware) cannot be saved yet",
    ];
    assert_contains(&reply, &expected);
    assert_eq!(files.ram.metadata().unwrap().len(), 0);
    wait_for_descriptors(&mut vmm, before);
    assert_eq!(state_of(&vmm), "running");
}
