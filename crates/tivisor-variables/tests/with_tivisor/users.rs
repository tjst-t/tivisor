//! Both programs with a user of their own, as `docs/spec/05-isolation/03-launcher.md` (3.4) wants it.

use std::os::unix::fs::chown;
use std::os::unix::process::CommandExt;

use super::*;

const VMM: u32 = 50_001;
const VARIABLES: u32 = 50_002;

/// The four user IDs of the process: real, effective, saved, and that for files.
fn user_ids(process: &Process) -> Vec<u32> {
    let status = fs::read_to_string(format!("/proc/{}/status", process.child.id())).unwrap();
    let ids = status.lines().find_map(|line| line.strip_prefix("Uid:"));
    let ids = ids.unwrap().split_whitespace();
    ids.map(|id| id.parse().unwrap()).collect()
}

fn give(path: &Path, user: u32) {
    if path.is_dir() {
        for file in fs::read_dir(path).unwrap() {
            give(&file.unwrap().path(), user);
        }
    }
    chown(path, Some(user), Some(user)).unwrap();
}

fn can_list(user: u32, directory: &Path) -> bool {
    let mut list = Command::new("ls");
    run_to_end(list.arg(directory).uid(user).gid(user)).0 == Some(0)
}

/// Starts, a reset, a save, a restore, and the end of one of the two.
///
/// ```text
/// TEST_AS_ROOT=1 TEST_NAME=users::each_program_has_its_own_user scripts/test-on-kernel.sh 6.12
/// ```
#[test]
fn each_program_has_its_own_user() {
    // SAFETY: the call has no memory operand.
    if unsafe { libc::geteuid() } != 0 {
        println!("NOT TESTED, only root can become other users");
        return;
    }
    let mut vm = Vm::new();
    // As in 8.4: the VMM can replace nothing of what is next to its own directories.
    fs::set_permissions(&vm.files.0, fs::Permissions::from_mode(0o711)).unwrap();
    for name in ["run", "saved"] {
        fs::create_dir(vm.path(name)).unwrap();
    }
    for name in ["run", "saved", "record", "empty", "linux"] {
        give(&vm.path(name), VMM);
    }
    for name in ["image", "image.info"] {
        fs::set_permissions(vm.path(name), fs::Permissions::from_mode(0o644)).unwrap();
    }
    for name in ["record", "saved"] {
        fs::set_permissions(vm.path(name), fs::Permissions::from_mode(0o700)).unwrap();
    }
    give(&vm.store, VARIABLES);
    assert!(!can_list(VMM, &vm.store) && can_list(VARIABLES, &vm.store));
    assert!(!can_list(VARIABLES, &vm.path("record")) && can_list(VMM, &vm.path("record")));
    vm.users = Some([VMM, VARIABLES]);

    let mut order = Order::default();
    let mut check = |mut processes: Processes, steps: &[usize]| {
        for &step in steps {
            processes.wait_for(VARIABLE_STEPS[step]);
        }
        assert_eq!(user_ids(&processes.vmm), [VMM; 4]);
        assert_eq!(user_ids(&processes.service), [VARIABLES; 4]);
        // Root has made the connection, so none of them can think that both have the same user.
        for errors in [processes.vmm.errors(), processes.service.errors()] {
            println!("messages: {errors:?}");
            assert!(!errors.contains("user"), "{errors}");
        }
        order.add(&processes.vmm.output());
        processes
    };
    let start = Instant::now();
    let processes = check(vm.start("continues", false), &[0, 1]);
    println!("two starts of the guest after {:?}", start.elapsed());
    let mut save = tivisor();
    save.args(["save", "--terminate", "--api"]);
    save.arg(&processes.api).arg(vm.path("saved"));
    let (code, _, errors) = run_to_end(save.uid(VMM).gid(VMM));
    assert_eq!(code, Some(0), "{errors}");
    assert_eq!(processes.vmm.wait().0, Some(0));
    assert_eq!(processes.service.wait().0, Some(0));
    assert_eq!(vm.record().contents().usage, Usage::Stopped);

    let mut restore = tivisor();
    restore.arg("restore").arg(vm.path("saved"));
    let processes = vm.start_with(restore, "continues", &["--for-restore"], false);
    let mut processes = check(processes, &[2]);
    // The VM ends with its variables, and the record says that it did not stop.
    processes.service.child.kill().unwrap();
    let (code, _, errors) = processes.vmm.wait();
    assert_eq!(code, Some(3), "{errors}");
    assert_eq!(vm.record().contents().usage, Usage::InUse);

    let processes = vm.start("continues", false);
    let processes = check(processes, &[0]);
    processes.terminate();
    assert_eq!(vm.record().contents().usage, Usage::Stopped);
}
