use super::*;
use crate::filter::{Evaluate, X86_64};

/// `AUDIT_ARCH_I386` in `linux/audit.h`.
const I386: u32 = 0x4000_0003;

#[test]
fn only_the_calls_in_the_list_are_allowed() {
    let mut allowed = Allowed::common();
    allowed.add_for_file(libc::SYS_fdatasync, 7);
    allowed.add(
        libc::SYS_ioctl,
        [Argument::Is(0, 7), Argument::Is(1, 0x1277)],
    );
    assert!(allowed.permits(libc::SYS_futex, []));
    assert!(allowed.permits(libc::SYS_fdatasync, [7]));
    assert!(!allowed.permits(libc::SYS_fdatasync, [8]));
    assert!(allowed.permits(libc::SYS_ioctl, [7, 0x1277]));
    assert!(!allowed.permits(libc::SYS_ioctl, [7, 0x1278]));
    assert!(!allowed.permits(libc::SYS_ioctl, [6, 0x1277]));
    for call in [libc::SYS_mmap, libc::SYS_mprotect] {
        for (protection, expected) in [(0, true), (3, true), (4, false), (5, false), (7, false)] {
            let arguments = [0, 4096, protection, 0, u64::MAX];
            assert_eq!(allowed.permits(call, arguments), expected);
        }
    }
    // The kernel ignores the upper half of a descriptor, but not of the protection.
    let upper = 1 << 32;
    // Only memory without a file.
    for (file, expected) in [
        (upper - 1, true),
        (0, false),
        (7, false),
        (upper | 7, false),
        (upper - 2, false),
    ] {
        assert_eq!(
            allowed.permits(libc::SYS_mmap, [0, 4096, 3, 0, file]),
            expected
        );
    }
    for (file, expected) in [(2, true), (upper | 2, true), (1, false), (7, false)] {
        assert_eq!(allowed.permits(libc::SYS_writev, [file, 0, 1]), expected);
    }
    assert!(allowed.permits(libc::SYS_fdatasync, [upper | 7]));
    assert!(!allowed.permits(libc::SYS_mprotect, [0, 4096, upper | 1]));
    // An eventfd or the standard error.
    for (file, len, expected) in [
        (7, 8, true),
        (7, 0, false),
        (7, 7, false),
        (7, 512, false),
        (7, upper | 8, false),
        (1, 9, false),
        (2, 9, true),
        (upper | 2, 9, true),
    ] {
        assert_eq!(allowed.permits(libc::SYS_write, [file, 0, len]), expected);
    }
    assert!(!allowed.permits(libc::SYS_read, [7, 0, 8]));
    let name = [libc::PR_SET_VMA as u64, 0];
    assert!(allowed.permits(libc::SYS_prctl, name));
    assert!(!allowed.permits(libc::SYS_prctl, [name[0], 1]));
    assert!(!allowed.permits(libc::SYS_prctl, [name[0], upper]));
    for option in (0..100).chain([libc::PR_SET_VMA as u64 + 1]) {
        assert!(!allowed.permits(libc::SYS_prctl, [option, 0]), "{option}");
    }
    let process = u64::from(std::process::id());
    assert!(allowed.permits(libc::SYS_tgkill, [process, 1, 6]));
    assert!(!allowed.permits(libc::SYS_tgkill, [process, 1, 9]));
    assert!(!allowed.permits(libc::SYS_tgkill, [process + 1, 1, 6]));
    assert!(allowed.permits(libc::SYS_fcntl, [3, 1]));
    assert!(!allowed.permits(libc::SYS_fcntl, [3, 4, 0]));
    // No thread without the filter can be created, and no other program can run.
    for call in [
        libc::SYS_clone,
        libc::SYS_clone3,
        libc::SYS_fork,
        libc::SYS_vfork,
        libc::SYS_execve,
        libc::SYS_execveat,
    ] {
        assert!(!allowed.permits(call, []));
    }
    // Everything else.
    let rules = || allowed.rules.iter().chain(&allowed.refused);
    let listed = |call| rules().any(|rule| rule.call == call);
    for call in (0..1000).filter(|&call| !listed(call)) {
        assert!(!allowed.permits(call, []), "{call}");
    }
    for call in 0..1000 {
        // Programs with 32 bits, and the x32 ABI.
        for (arch, call) in [(I386, call), (X86_64, call | 0x4000_0000)] {
            let action = allowed.action(arch, call, [0; 6]);
            assert_eq!(
                action,
                libc::SECCOMP_RET_KILL_PROCESS,
                "{arch:#x} {call:#x}"
            );
        }
    }
}

#[test]
fn an_exception_is_stronger_than_a_refusal() {
    let mut allowed = Allowed::common();
    let refused = libc::SECCOMP_RET_ERRNO | libc::EACCES as u32;
    assert_eq!(allowed.action_of(libc::SYS_statx, [1]), refused);
    assert_eq!(
        allowed.action_of(libc::SYS_uname, [1]),
        libc::SECCOMP_RET_KILL_PROCESS
    );
    allowed.add(libc::SYS_statx, [Argument::HasOneOf(0, 6)]);
    allowed.add(libc::SYS_uname, [Argument::HasOneOf(0, 6)]);
    allowed.refuse(libc::SYS_uname, libc::ENOSYS);
    for (value, is_allowed) in [
        (0, false),
        (1, false),
        (2, true),
        (5, true),
        (6 << 32, false),
    ] {
        for (call, error) in [
            (libc::SYS_statx, libc::EACCES),
            (libc::SYS_uname, libc::ENOSYS),
        ] {
            let expected = match is_allowed {
                true => libc::SECCOMP_RET_ALLOW,
                false => libc::SECCOMP_RET_ERRNO | error as u32,
            };
            assert_eq!(allowed.action_of(call, [value]), expected, "{call} {value}");
        }
    }
}

/// This is how the list of the process is compared with those of its threads.
#[test]
fn what_a_list_lacks_is_known() {
    const CALL: libc::c_long = libc::SYS_ioctl;
    let list = |rules: &[&[Argument]]| {
        let rule = |conditions: &&[Argument]| Rule {
            call: CALL,
            conditions: conditions.to_vec(),
            action: libc::SECCOMP_RET_ALLOW,
        };
        Allowed {
            rules: rules.iter().map(rule).collect(),
            ..Allowed::common()
        }
    };
    let [first, second] = [Argument::Is(0, 7), Argument::Is(1, 8)];
    let long = Argument::LongIs(1, 8);
    let whole: &[&[Argument]] = &[&[]];
    for (own, other, is_missing) in [
        (whole, whole, false),
        (whole, &[&[first]], false),
        (&[&[first]], whole, true),
        (&[&[first]], &[&[first]], false),
        (&[&[first]], &[&[first, second]], false),
        (&[&[first, second]], &[&[first]], true),
        (&[&[first, second]], &[&[second, first]], false),
        (&[&[first], &[second]], &[&[second]], false),
        (&[&[first]], &[&[first], &[second]], true),
        // The longer comparison is the stricter one.
        (&[&[second]], &[&[long]], false),
        (&[&[long]], &[&[second]], true),
        (&[&[Argument::LongIs(1, 9)]], &[&[long]], true),
        (&[&[Argument::Is(2, 8)]], &[&[long]], true),
    ] {
        let missing = list(own).missing(&list(other));
        assert_eq!(!missing.is_empty(), is_missing, "{own:?} {other:?}");
    }
    let other = Allowed {
        rules: Vec::new(),
        ..Allowed::common()
    };
    assert_eq!(other.missing(&list(&[&[first]])).len(), 1);
}

#[test]
fn numbers_that_are_no_errors_are_not_accepted() {
    for error in [i32::MIN, -1, 0, 4096, 0x7fff_0000] {
        let refuse = || Allowed::common().refuse(libc::SYS_uname, error);
        assert!(std::panic::catch_unwind(refuse).is_err(), "{error}");
    }
    for error in [1, 4095] {
        let mut allowed = Allowed::common();
        allowed.refuse(libc::SYS_uname, error);
        let expected = libc::SECCOMP_RET_ERRNO | error as u32;
        assert_eq!(allowed.action_of(libc::SYS_uname, []), expected);
    }
}

/// Its length has 16 bits. Without the upper ones, the kernel would get only a part of it.
#[test]
fn a_program_that_is_too_long_is_not_applied() {
    let mut allowed = Allowed::common();
    while allowed.program().len() <= 1 << 16 {
        for _ in 0..1000 {
            allowed.add(libc::SYS_uname, []);
        }
    }
    let message = allowed.apply().unwrap_err().to_string();
    assert!(message.contains("too long"), "{message}");
}

/// The largest rule that is possible.
#[test]
fn all_conditions_of_a_rule_count() {
    let mut allowed = Allowed::common();
    allowed.add(
        libc::SYS_uname,
        [0, 1, 2, 3, 4, 5].map(|index| Argument::LongIs(index, 7)),
    );
    assert!(allowed.permits(libc::SYS_uname, [7; 6]));
    for index in 0..6 {
        for wrong in [8, 1 << 32 | 7] {
            let mut arguments = [7; 6];
            arguments[index] = wrong;
            assert!(!allowed.permits(libc::SYS_uname, arguments), "{index}");
        }
    }
}
