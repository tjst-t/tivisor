//! Tests of the parts that need no other process. `tests/launch.rs` starts the program.

use std::ffi::{CString, OsStr, OsString};
use std::fs;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

#[path = "../../tivisor/tests/common/directory.rs"]
mod directory;
use directory::Directory as TestDirectory;

use crate::arguments::{Arguments, Command, Source, UserNames, Value, parse};
use crate::devices::{check_name, is_same_block};
use crate::limits::{Exception, Found, Group, Resource, is_version_2, judge};
use crate::paths::{Directory, Node};
use crate::processes::{can_act, check_mount, is_own_namespace};
use crate::saved::Saved;
use crate::socket::Socket;
use crate::users::{Identity, Names, User};
use crate::{Failure, failure_of};

/// Exit code 1 means that no process is left. After a panic, nobody knows that.
#[test]
fn the_exit_code_of_a_panic_is_that_of_an_unknown_end() {
    let (code, message) = failure_of(|| panic!("a test of a panic")).unwrap();
    assert_eq!(code, 3);
    assert!(
        message.contains("a process of tivisor-variables may be left"),
        "{message}"
    );
    for (failure, expected) in [
        (Failure::Other("why".into()), 1),
        (Failure::Arguments("why".into()), 2),
        (Failure::Left("why".into()), 3),
    ] {
        assert_eq!(failure_of(|| Err(failure)), Some((expected, "why".into())));
    }
    assert_eq!(failure_of(|| Ok(())), None);
}

fn parse_text(text: &str) -> Result<Command, String> {
    parse(text.split_whitespace().map(OsString::from))
}

#[track_caller]
fn start(text: &str) -> Arguments {
    match parse_text(text) {
        Ok(Command::Start(arguments)) => arguments,
        other => panic!("{text}: {other:?}"),
    }
}

#[track_caller]
fn is_refused(text: &str, expected: &str) {
    match parse_text(text) {
        Err(message) => assert!(message.contains(expected), "{text}: {message}"),
        Ok(command) => panic!("{text}: {command:?}"),
    }
}

const SEPARATE: &str = "--vmm-user vmm --operator-user op --api /run/vm/api";

#[test]
fn all_arguments_are_read() {
    let arguments = start(
        "--vmm-user vmm --vmm-group=kvm --operator-user op --api=/run/vm/api --tap lan=tap0 \
         --block data=/dev/vg/a=b --read-only-block=cd=/dev/vg/c --no-limit cpu \
         --limit-set-outside memory -- /bin/tivisor run --nic-with mac=M,mtu=@lan,fd=@lan \
         --disk-with=discard,fd=@data --disk-with read-only,fd=@cd --disk /x",
    );
    assert_eq!(
        arguments.users,
        UserNames::Separate {
            vmm: "vmm".into(),
            vmm_group: Some("kvm".into()),
            variables: None,
            operator: Some("op".into()),
        }
    );
    assert_eq!(arguments.api, Some("/run/vm/api".into()));
    assert!(!arguments.share_network);
    let sources: Vec<_> = arguments.devices.iter().map(|d| &d.source).collect();
    let block = |path: &str, read_only| Source::Block {
        path: path.into(),
        read_only,
    };
    assert_eq!(
        sources,
        [
            &Source::Tap("tap0".into()),
            &block("/dev/vg/a=b", false),
            &block("/dev/vg/c", true)
        ]
    );
    let value = |descriptor, mtu| Value { descriptor, mtu };
    let program = arguments.fill(&[value(7, 1400), value(8, 0), value(9, 0)]);
    let expected = "/bin/tivisor run --nic-with mac=M,mtu=1400,fd=7 --disk-with discard,fd=8 \
                    --disk-with read-only,fd=9 --disk /x";
    let expected: Vec<OsString> = expected.split_whitespace().map(OsString::from).collect();
    assert_eq!(program.unwrap(), expected);

    assert_eq!(arguments.saved, None);

    let arguments = start(&format!("{SEPARATE} --saved /home/op/a=b -- /x restore"));
    assert_eq!(arguments.saved, Some("/home/op/a=b".into()));
    // The values of arguments are no directories.
    let restore =
        "restore --kernel /k --paused --cmdline=x --time saved --disk /d --failure-timeout 9";
    start(&format!("{SEPARATE} --saved /s -- /x {restore}"));

    for (text, flags) in [
        ("--variables /s -- /x run", &[][..]),
        (
            "--variables=/s --for-restore -- /x restore",
            &["--for-restore"],
        ),
        (
            "--new-store --variables /s --for-restore -- /x restore",
            &["--for-restore", "--new-store"],
        ),
    ] {
        for users in ["--same-user", "--vmm-user a --variables-user b"] {
            let variables = start(&format!("{users} {text}")).variables.unwrap();
            assert_eq!(variables.store, PathBuf::from("/s"));
            assert_eq!(variables.flags, flags);
        }
    }

    let arguments = start("--same-user --share-network --api /a -- /x --nic tap0,M");
    assert_eq!(arguments.users, UserNames::Same);
    assert!(arguments.share_network);
}

/// Names of files can have anything, also bytes that are no text.
#[test]
fn the_name_of_a_file_never_changes() {
    for value in [
        &b"file=/a,fd=@lan,mtu=@lan"[..],
        b"discard,file=/a b,fd=3",
        b"file=\xff,fd=@data",
        b"file=",
    ] {
        let value = OsString::from_vec(value.to_vec());
        let arguments = ["--same-user", "--share-network", "--", "/x", "--disk-with"];
        let arguments = arguments.map(OsString::from).into_iter();
        let arguments = parse(arguments.chain([value.clone()]));
        let Ok(Command::Start(arguments)) = arguments else {
            panic!("{arguments:?}");
        };
        assert_eq!(arguments.fill(&[]).unwrap()[2], value);
    }
}

#[test]
fn wrong_arguments_are_refused() {
    for (text, expected) in [
        ("", "the program of the VMM are missing"),
        (SEPARATE, "the program of the VMM are missing"),
        ("--same-user --", "absolute path"),
        ("--same-user -- tivisor run", "absolute path"),
        ("--same-user -- /x/../tivisor run", "absolute path"),
        ("--same-user -- //x run", "absolute path"),
        ("-- /x", "--vmm-user is missing"),
        ("--share-network -- /x", "--vmm-user is missing"),
        ("--vmm-user", "needs a value"),
        ("--vmm-user= -- /x", "cannot be \"\""),
        (
            "--vmm-user a --vmm-user b -- /x",
            "--vmm-user is there twice",
        ),
        ("--api /a --api /b -- /x", "--api is there twice"),
        ("--same-user=yes -- /x", "has no value"),
        (
            "--same-user --vmm-user a -- /x",
            "--same-user cannot be used with",
        ),
        (
            "--same-user --vmm-group a -- /x",
            "--same-user cannot be used with",
        ),
        (
            "--same-user --operator-user a --api /a -- /x",
            "--same-user cannot be used with",
        ),
        ("--vmm-user a --api /a -- /x", "need each other"),
        ("--vmm-user a --operator-user b -- /x", "need each other"),
        (
            "--same-user --variables-user a --variables /s -- /x run",
            "--same-user cannot be used with",
        ),
        ("--vmm-user a --variables /s -- /x run", "need each other"),
        (
            "--vmm-user a --variables-user b -- /x run",
            "need each other",
        ),
        (
            "--same-user --variables /s --variables /t -- /x run",
            "--variables is there twice",
        ),
        (
            "--same-user --for-restore -- /x restore",
            "need --variables",
        ),
        ("--same-user --new-store -- /x run", "need --variables"),
        (
            "--same-user --variables /s --new-store -- /x restore",
            "--new-store needs --for-restore",
        ),
        (
            "--same-user --variables /s --for-restore -- /x run",
            "--for-restore is only for tivisor restore",
        ),
        (
            "--same-user --variables /s -- /x restore",
            "tivisor restore with --variables needs --for-restore",
        ),
        (
            "--same-user --variables /s -- /x",
            "--variables is only for the commands run and restore",
        ),
        (
            "--same-user --variables /s --for-restore -- /x status",
            "--variables is only for the commands run and restore",
        ),
        (
            "--same-user --variables /s -- /x run --variables-with=fd=3",
            "write --variables STORE before --",
        ),
        (
            "--same-user --saved /s -- /x restore",
            "--saved cannot be used with --same-user",
        ),
        (
            "--vmm-user a --saved /s -- /x restore",
            "--saved needs --operator-user",
        ),
        ("--saved /s --saved=/t -- /x", "--saved is there twice"),
        (
            "--vmm-user a --operator-user b --api /a --saved /s -- /x run --cpus 1",
            "--saved is only for the command restore",
        ),
        (
            "--vmm-user a --operator-user b --api /a --saved /s -- /x",
            "--saved is only for the command restore",
        ),
        (
            "--vmm-user a --operator-user b --api /a --saved /s -- /x --paused restore",
            "--saved is only for the command restore",
        ),
        (
            "--vmm-user a --operator-user b --api /a --saved /s -- /x restore /s",
            "restore cannot have \"/s\", because --saved is already",
        ),
        (
            "--vmm-user a --operator-user b --api /a --saved /s -- /x restore --time saved \
             --paused s --cmdline=x",
            "restore cannot have \"s\", because --saved is already",
        ),
        (
            "--vmm-user a --operator-user b --api /a -- /x restore --saved-with=ram-fd=3,state-fd=4",
            "closes what it has inherited: write --saved DIR before --",
        ),
        ("run --same-user -- /x", "there is no argument \"run\""),
        ("--no-limit disk -- /x", "for memory, tasks or cpu"),
        (
            "--no-limit cpu --limit-set-outside cpu -- /x",
            "write only one of",
        ),
        ("--no-limit cpu --no-limit cpu -- /x", "write only one of"),
        ("--tap lan -- /x", "write a name for it"),
        ("--tap =tap0 -- /x", "the name can only have"),
        ("--tap a,b=tap0 -- /x", "the name can only have"),
        ("--tap a= -- /x", "cannot be the name of a tap"),
        (
            "--tap a=1234567890123456 -- /x",
            "cannot be the name of a tap",
        ),
        ("--tap a=tap%d -- /x", "cannot be the name of a tap"),
        ("--tap a=eth0:1 -- /x", "cannot be the name of a tap"),
        (
            "--tap a=t --block a=/dev/x -- /x",
            "two devices have the name",
        ),
    ] {
        is_refused(text, expected);
    }
    // 15 bytes are possible.
    let text = "--same-user --tap a=123456789012345 -- /x --nic-with fd=@a";
    start(text);
}

#[test]
fn every_device_is_used_once_and_in_the_right_way() {
    const DEVICES: &str = "--same-user --tap lan=tap0 --block data=/dev/x/y";
    const BOTH: &str = "--nic-with fd=@lan --disk-with fd=@data";
    start(&format!("{DEVICES} -- /x {BOTH}"));
    for (program, expected) in [
        ("", "the device \"lan\" is not used"),
        ("--nic-with fd=@lan", "the device \"data\" is not used"),
        ("--nic-with fd=@lan --nic-with fd=@lan", "used twice"),
        ("--nic-with fd=@wan", "there is no device \"wan\""),
        ("--nic-with fd=@", "there is no device \"\""),
        ("--nic-with fd=3", "passes only what it has opened itself"),
        (
            "--disk-with discard,fd=3",
            "passes only what it has opened itself",
        ),
        ("--nic-with mac=M,mtu=@lan", "write one fd=@NAME"),
        ("--nic-with", "write one fd=@NAME"),
        ("--nic-with fd=@lan,fd=@lan", "write one fd=@NAME"),
        ("--nic-with fd=@data", "this is a block device"),
        ("--disk-with fd=@lan", "this is a tap"),
        ("--nic-with mtu=@data,fd=@lan", "needs the same name"),
        (
            "--nic-with fd=@lan --disk-with mtu=@data,fd=@data",
            "needs the same name",
        ),
        (
            "--disk-with read-only,fd=@data",
            "read-only goes with --read-only-block",
        ),
        ("--api /x", "opens the socket"),
        ("--api=/x", "opens the socket"),
        ("--api-fd 3", "opens the socket"),
        ("--api-user 3", "opens the socket"),
        ("--variables-with fd=3", "write --variables STORE before --"),
        (
            "--saved-with ram-fd=3,state-fd=4",
            "closes what it has inherited: give the directory to tivisor restore",
        ),
        ("--nic tap0,M", "opens the tap too late"),
    ] {
        is_refused(&format!("{DEVICES} -- /x {program}"), expected);
    }
    is_refused(
        "--same-user --read-only-block cd=/dev/x/y -- /x --disk-with fd=@cd",
        "read-only goes with --read-only-block",
    );
}

/// The files of the control groups of a host.
struct Groups(TestDirectory);

impl Groups {
    /// `a/b` is the own group.
    fn new() -> Self {
        let groups = Self(TestDirectory::for_sockets());
        fs::create_dir_all(groups.0.0.join("a/b")).unwrap();
        groups.write("a/b/cgroup.procs", "1\n42\n");
        for group in ["a", "a/b"] {
            groups.write(&format!("{group}/cgroup.events"), "populated 1\n");
        }
        groups
    }

    fn write(&self, name: &str, text: &str) {
        fs::write(self.0.0.join(name), text).unwrap();
    }

    fn find(&self) -> Result<Group, String> {
        Group::find("0::/a/b\n", &self.0.0, true, 42)
    }

    #[track_caller]
    fn limit(&self, resource: Resource) -> Found {
        self.find().unwrap().limit(resource)
    }

    #[track_caller]
    fn is_unknown(&self, resource: Resource, expected: &str) {
        match self.limit(resource) {
            Found::Unknown(reason) => assert!(reason.contains(expected), "{reason}"),
            other => panic!("{other:?}"),
        }
    }
}

const FILES: [(Resource, &str, &str, &str); 3] = [
    (Resource::Memory, "memory.max", "max\n", "4096\n"),
    (Resource::Tasks, "pids.max", "max\n", "7\n"),
    (Resource::Cpu, "cpu.max", "max 100000\n", "50000 100000\n"),
];

#[test]
fn a_limit_is_found_in_every_group() {
    for (resource, file, none, limit) in FILES {
        let groups = Groups::new();
        // No group has such a file, because nobody uses this controller.
        assert_eq!(groups.limit(resource), Found::None);
        groups.write(&format!("a/b/{file}"), none);
        groups.write(&format!("a/{file}"), none);
        assert_eq!(groups.limit(resource), Found::None);
        let found = |name: &str| Found::Limit {
            value: limit.trim_end().into(),
            file: groups.0.0.join(name),
        };
        for name in [file, &format!("a/{file}"), &format!("a/b/{file}")] {
            groups.write(name, limit);
            assert_eq!(groups.limit(resource), found(name));
        }
        // Others are not affected.
        for (other, ..) in FILES.iter().filter(|(other, ..)| *other != resource) {
            assert_eq!(groups.limit(*other), Found::None);
        }
    }
}

#[test]
fn a_limit_that_cannot_be_seen_is_unknown() {
    let groups = Groups::new();
    let mount = &groups.0.0;
    for (memberships, is_version_2, process, expected) in [
        ("0::/a/b\n", false, 42, "does not use only version 2"),
        (
            "4:memory:/a\n0::/a/b\n",
            true,
            42,
            "does not use only version 2",
        ),
        (
            "0::/a/b\n1:name=systemd:/a\n",
            true,
            42,
            "does not use only version 2",
        ),
        ("4:memory:/a/b\n", true, 42, "does not use only version 2"),
        ("", true, 42, "does not use only version 2"),
        ("0::/../a/b\n", true, 42, "outside of the control groups"),
        ("0::/a/../../b\n", true, 42, "outside of the control groups"),
        // The mount shows other groups than the path means.
        ("0::/other\n", true, 42, "cannot read"),
        ("0::/a/b\n", true, 43, "this process is not in"),
        ("0::/a/b\n", true, 4, "this process is not in"),
    ] {
        let found = Group::find(memberships, mount, is_version_2, process);
        let reason = found.unwrap_err();
        assert!(reason.contains(expected), "{memberships}: {reason}");
    }

    for (resource, file, none, limit) in FILES {
        let groups = Groups::new();
        // The first group that this process sees is not the real root.
        groups.write("cgroup.events", "populated 1\n");
        groups.is_unknown(resource, "is not the root of all control groups");
        groups.write(&format!("a/{file}"), limit);
        assert!(matches!(groups.limit(resource), Found::Limit { .. }));

        // One of the files cannot be read, or has something new.
        let groups = Groups::new();
        fs::create_dir(groups.0.0.join(format!("a/{file}"))).unwrap();
        groups.is_unknown(resource, "cannot read");
        for text in ["", "many\n", "-1\n"] {
            let groups = Groups::new();
            groups.write(&format!("a/{file}"), text);
            groups.is_unknown(resource, "has an unknown value");
            groups.write(&format!("a/b/{file}"), none);
            groups.is_unknown(resource, "has an unknown value");
            groups.write(file, limit);
            assert!(matches!(groups.limit(resource), Found::Limit { .. }));
        }
    }
}

#[test]
fn only_the_right_exception_replaces_a_limit() {
    let limit = Found::Limit {
        value: "4096".into(),
        file: "/x/memory.max".into(),
    };
    let unknown = Found::Unknown("REASON".into());
    let (no, outside) = (Some(Exception::NoLimit), Some(Exception::SetOutside));
    for (found, exception, expected) in [
        (&limit, None, Ok("is \"4096\" in \"/x/memory.max\"")),
        (&limit, no, Ok("is \"4096\"")),
        (&limit, outside, Ok("is \"4096\"")),
        (&Found::None, None, Err("there is no limit for memory, so")),
        (&Found::None, no, Ok("warning: there may be no limit")),
        (&Found::None, outside, Err("also not outside")),
        (
            &unknown,
            None,
            Err("REASON. If somebody has set one outside, use --limit-set-outside"),
        ),
        (&unknown, no, Ok("warning: there may be no limit")),
        (
            &unknown,
            outside,
            Ok("warning: the limit for memory is not visible"),
        ),
    ] {
        match (judge(Resource::Memory, found, exception), expected) {
            (Ok(text), Ok(expected)) | (Err(text), Err(expected)) => {
                assert!(text.contains(expected), "{text}");
            }
            (other, _) => panic!("{found:?} {exception:?}: {other:?}"),
        }
    }
}

#[test]
fn swap_space_is_noticed() {
    let groups = Groups::new();
    assert!(groups.find().unwrap().can_swap());
    groups.write("a/b/memory.swap.max", "max\n");
    assert!(groups.find().unwrap().can_swap());
    groups.write("a/memory.swap.max", "0\n");
    assert!(!groups.find().unwrap().can_swap());
}

fn names() -> Names {
    let users = "root:x:0:0::/:/bin/sh\nvmm:x:100:200::/:\nop:x:101:201::/:\nother:x:102:200::/:\n\
                 toor:x:0:5::/:\nwheel:x:103:0::/:\nnobody:x:65534:65534::/:\nstrange:x:777:5::/:\n\
                 broken:x:many:5\nshort\nvmm:x:1:1::/:\n";
    let groups = "root:x:0:\nkvm:x:300:op,someone\nvmm:x:200:someone\nstrange:x:888:\nbroken:x\n";
    Names {
        users: Ok(users.into()),
        groups: Ok(groups.into()),
        unknown: [777, 888],
    }
}

fn separate(vmm: &str, vmm_group: Option<&str>, operator: Option<&str>) -> UserNames {
    UserNames::Separate {
        vmm: vmm.into(),
        vmm_group: vmm_group.map(str::to_owned),
        variables: None,
        operator: operator.map(str::to_owned),
    }
}

#[test]
fn users_are_found_by_name_and_number() {
    let user = |uid, gid| User { uid, gid };
    for (vmm, group, operator, expected_groups) in [
        ("vmm", Some("kvm"), "op", vec![300]),
        ("100:200", Some("300"), "101:201", vec![300]),
        ("vmm", None, "101:201", vec![]),
    ] {
        let (users, warning) = names().find(&separate(vmm, group, Some(operator))).unwrap();
        let expected = Identity::Separate {
            user: user(100, 200),
            groups: expected_groups,
        };
        assert_eq!(users.vmm, expected);
        assert_eq!(users.operator, Some(user(101, 201)));
        // The operator is in the group `kvm` too, as many users are.
        assert_eq!(warning, None);
    }
    // Numbers need no files.
    let without_files = Names {
        users: Err("no users".into()),
        groups: Err("no groups".into()),
        unknown: [777, 888],
    };
    let numbers = separate("100:200", Some("300"), Some("101:201"));
    assert!(without_files.find(&numbers).is_ok());
    for (wrong, expected) in [
        (separate("vmm", None, None), "no users"),
        (separate("1:1", Some("kvm"), None), "no groups"),
    ] {
        let error = without_files.find(&wrong).unwrap_err();
        assert!(error.contains(expected), "{error}");
    }
}

#[test]
fn the_uefi_variables_have_a_user_of_their_own() {
    let find = |variables: &str| {
        names().find(&UserNames::Separate {
            vmm: "vmm".into(),
            vmm_group: Some("kvm".into()),
            variables: Some(variables.into()),
            operator: Some("op".into()),
        })
    };
    let (users, _) = find("102:202").unwrap();
    let expected = Identity::Separate {
        user: User { uid: 102, gid: 202 },
        groups: vec![],
    };
    assert_eq!(users.variables, Some(expected));
    // Only they can use the store, so the group does not matter.
    assert!(find("other").is_ok());
    for (wrong, expected) in [
        ("vmm", "--vmm-user and --variables-user are the same user"),
        (
            "op",
            "--variables-user and --operator-user are the same user",
        ),
        (
            "102:201",
            "--variables-user and --operator-user have the same primary group",
        ),
        (
            "missing",
            "--variables-user \"missing\": there is no such user",
        ),
        ("root", "is root"),
        ("nobody", "can stand for anybody"),
    ] {
        let error = find(wrong).unwrap_err();
        assert!(error.contains(expected), "{wrong}: {error}");
    }
}

#[test]
fn an_operator_in_the_group_of_the_vmm_is_noticed() {
    let mut names = names();
    names.groups = Ok("kvm:x:300:op\nvmm:x:200:someone,op\n".into());
    for operator in ["op", "101:201"] {
        let (_, warning) = names.find(&separate("vmm", None, Some(operator))).unwrap();
        assert!(
            warning
                .unwrap()
                .contains("primary group of the VMM (group 200)")
        );
    }
}

#[test]
fn wrong_users_are_refused() {
    let root = "is root";
    let anybody = "can stand for anybody";
    for (user, expected) in [
        ("nobody-knows", "no such user in /etc/passwd"),
        ("100", "no such user in /etc/passwd"),
        ("vm", "no such user in /etc/passwd"),
        ("root", root),
        ("toor", root),
        ("wheel", root),
        ("0:5", root),
        ("5:0", root),
        ("nobody", anybody),
        ("65534:5", anybody),
        ("5:65534", anybody),
        ("strange", anybody),
        ("777:5", anybody),
        ("5:888", anybody),
        ("4294967295:5", anybody),
        ("5:4294967295", anybody),
        ("broken", "the numbers"),
        ("short", "the numbers"),
        ("4294967296:5", "the numbers"),
        ("+5:5", "the numbers"),
        ("5:", "the numbers"),
        ("5:5:5", "the numbers"),
    ] {
        let error = names().find(&separate(user, None, None)).unwrap_err();
        assert!(error.contains(expected), "{user}: {error}");
        assert!(error.starts_with("--vmm-user"), "{error}");
        let error = names()
            .find(&separate("vmm", None, Some(user)))
            .unwrap_err();
        assert!(error.starts_with("--operator-user"), "{error}");
        assert!(error.contains(expected), "{user}: {error}");
    }
    for group in ["root", "0", "65534", "888", "strange", "4294967295"] {
        let error = names()
            .find(&separate("vmm", Some(group), None))
            .unwrap_err();
        assert!(
            error.contains("this group is root, or can stand for anybody"),
            "{error}"
        );
    }
    for group in ["missing", "broken", "-1", ""] {
        let error = names()
            .find(&separate("vmm", Some(group), None))
            .unwrap_err();
        assert!(error.contains("no such group"), "{error}");
    }
    for (operator, group, expected) in [
        ("vmm", None, "are the same user"),
        ("100:7", None, "are the same user"),
        ("other", None, "is also a group of the VMM"),
        ("101:300", Some("kvm"), "is also a group of the VMM"),
    ] {
        let error = names()
            .find(&separate("vmm", group, Some(operator)))
            .unwrap_err();
        assert!(error.contains(expected), "{error}");
    }
}

#[test]
fn only_names_that_a_guest_cannot_choose_are_accepted() {
    for name in [
        "/dev/disk/by-id/wwn-0x5000",
        "/dev/disk/by-id/dm-name-vg-lv",
        "/dev/disk/by-path/pci-0000:00:1f.2-ata-1",
        "/dev/vg/lv",
        "/dev/mapper/vg-lv",
        "/dev/zvol/pool/volume",
    ] {
        assert_eq!(check_name(Path::new(name)), Ok(None), "{name}");
    }
    for (names, expected) in [
        (
            &["/dev/sdb", "/dev/dm-0", "/dev/block/8:16", "/dev/mdx"][..],
            "after a restart of the host",
        ),
        (
            &["/dev/md0", "/dev/md127", "/dev/md_data"],
            "the content of disks can decide which array",
        ),
    ] {
        for name in names {
            let warning = check_name(Path::new(name)).unwrap();
            assert!(warning.unwrap().contains(expected), "{name}: {warning:?}");
        }
    }
    for name in [
        "/dev/disk/by-uuid/1",
        "/dev/disk/by-label/data",
        "/dev/disk/by-partuuid/1",
        "/dev/disk/by-partlabel/data",
        "/dev/disk/by-new/1",
        "/dev/disk/by-id",
        "/dev/disk/by-id/lvm-pv-uuid-1",
        "/dev/disk/by-id/md-uuid-1",
        "/dev/disk/by-id/md-name-host:0",
        "/dev/md/data",
        "/dev/md/host/data",
        "/dev/bcache/by-uuid/1",
        "/dev/bcache/by-label/data",
    ] {
        let error = check_name(Path::new(name)).unwrap_err();
        assert!(
            error.contains("the content of a disk decides"),
            "{name}: {error}"
        );
        assert!(error.contains("Use a name in /dev/disk/by-id"), "{error}");
    }
    for name in ["/dev", "/tmp/disk", "/devices/sda", "/run/dev/sda"] {
        let error = check_name(Path::new(name)).unwrap_err();
        assert!(error.contains("this is not in /dev"), "{name}: {error}");
    }
    // Otherwise they could hide one of the names above.
    for name in [
        "dev/sda",
        "",
        "/",
        "/dev/vg/../disk/by-uuid/1",
        "/dev//disk/by-uuid/1",
        "/dev/./disk/by-uuid/1",
        "/dev/sda/",
        "/dev/disk/by-id/.",
    ] {
        let error = check_name(Path::new(name)).unwrap_err();
        assert!(error.contains("write an absolute path"), "{name}: {error}");
    }
}

#[track_caller]
fn cannot_find<T>(result: Result<T, String>, expected: &str) {
    match result {
        Err(error) => assert!(error.contains(expected), "{error}"),
        Ok(_) => panic!("this was accepted, but not expected: {expected}"),
    }
}

/// The tests can run with any umask.
fn create_directory(path: &Path) {
    fs::create_dir(path).unwrap();
    set_mode(path, 0o755);
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn a_directory_that_others_can_change_is_refused() {
    let files = TestDirectory::for_sockets();
    let path = |name: &str| files.0.join(name);
    create_directory(&path("a"));
    create_directory(&path("a/b"));
    fs::write(path("file"), "").unwrap();
    symlink("a", path("link")).unwrap();
    // This one also has a sticky directory on its way.
    let (directory, name) = Directory::of(&path("a/b/new")).unwrap();
    assert_eq!(name, CString::new("new").unwrap());
    fs::write(directory.path_of(&name), "found").unwrap();
    assert_eq!(fs::read(path("a/b/new")).unwrap(), b"found");
    directory.remove(&name).unwrap();
    assert!(!path("a/b/new").exists());

    cannot_find(Directory::of(&path("link/new")), "is a link to a directory");
    cannot_find(Directory::of(&path("file/new")), "is not a directory");
    cannot_find(Directory::of(&path("missing/new")), "No such file");
    cannot_find(Directory::of(&path("a/../new")), "write an absolute path");
    cannot_find(Directory::of(Path::new("new")), "write an absolute path");
    // Everybody can create files there, so whoever is first can choose the socket.
    cannot_find(
        Directory::of(Path::new("/tmp/new")),
        "other users can create files",
    );
    for (mode, is_last) in [(0o775, true), (0o757, true), (0o775, false), (0o722, false)] {
        let changed = if is_last { "a/b" } else { "a" };
        set_mode(&path(changed), mode);
        cannot_find(Directory::of(&path("a/b/new")), "other users can write to");
        set_mode(&path(changed), 0o755);
    }
    // Others cannot replace what is in it, but they could create the socket first.
    set_mode(&path("a"), 0o1777);
    assert!(Directory::of(&path("a/b/new")).is_ok());
    set_mode(&path("a"), 0o755);
    set_mode(&path("a/b"), 0o1777);
    cannot_find(
        Directory::of(&path("a/b/new")),
        "other users can create files",
    );
}

/// Only the operator and root decide what the VMM gets. The user of the test is the operator.
#[test]
fn only_saved_data_that_nobody_else_can_change_are_used() {
    let files = TestDirectory::for_sockets();
    let operator = fs::metadata(&files.0).unwrap().uid();
    let parent = files.0.join("parent");
    let directory = parent.join("saved");
    create_directory(&parent);
    create_directory(&directory);
    let path = |name: &str| directory.join(name);
    for name in ["ram", "state"] {
        fs::write(path(name), name).unwrap();
        set_mode(&path(name), 0o600);
    }
    let open = |directory: &Path| Saved::open_as_operator(directory, operator);
    let is_good = || {
        let saved = open(&directory).unwrap();
        let arguments = saved.arguments();
        for (file, name) in [(saved.ram, "ram"), (saved.state, "state")] {
            // SAFETY: the call has no memory operand.
            let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
            assert_eq!(flags & libc::O_ACCMODE, libc::O_RDONLY);
            let number = file.as_raw_fd();
            assert!(arguments[1].contains(&format!("{name}-fd={number}")));
            let mut text = String::new();
            fs::File::from(file).read_to_string(&mut text).unwrap();
            assert_eq!(text, name);
        }
        assert_eq!(arguments[0], "--saved-with");
    };
    is_good();

    for (path, expected) in [
        (&*directory.join(""), "write an absolute path"),
        (Path::new("saved"), "write an absolute path"),
        (&parent.join("../parent/saved"), "write an absolute path"),
        (&parent.join("missing"), "No such file"),
        (&path("ram"), "is not a directory"),
        (Path::new("/tmp"), "other users can create files"),
    ] {
        cannot_find(open(path), expected);
    }
    symlink("parent", files.0.join("link")).unwrap();
    cannot_find(open(&files.0.join("link/saved")), "is a link");
    symlink("saved", parent.join("link")).unwrap();
    cannot_find(open(&parent.join("link")), "is a link");
    for directory in [&parent, &directory] {
        for mode in [0o720, 0o702] {
            set_mode(directory, mode);
            cannot_find(open(&path("")), "write an absolute path");
            cannot_find(open(&parent.join("saved")), "other users can write to");
        }
        set_mode(directory, 0o700);
    }
    // Here, others could not replace the files, but add one that is missing.
    set_mode(&directory, 0o1777);
    cannot_find(open(&directory), "other users can create files");
    set_mode(&directory, 0o700);

    for name in ["ram", "state"] {
        let (file, kept) = (path(name), files.0.join("kept"));
        for mode in [0o620, 0o602] {
            set_mode(&file, mode);
            cannot_find(open(&directory), "can be changed by other users");
        }
        set_mode(&file, 0o600);
        fs::rename(&file, &kept).unwrap();
        cannot_find(open(&directory), &format!("the file {name:?}: No such"));
        symlink(&kept, &file).unwrap();
        let expected = format!("the file {name:?} is a symbolic link");
        cannot_find(open(&directory), &expected);
        fs::remove_file(&file).unwrap();
        fs::create_dir(&file).unwrap();
        cannot_find(open(&directory), "is not a regular file");
        fs::remove_dir(&file).unwrap();
        // Nobody writes to it, but this must not wait.
        let pipe = CString::new(file.as_os_str().as_bytes()).unwrap();
        // SAFETY: the name ends with a zero.
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        cannot_find(open(&directory), "is not a regular file");
        fs::remove_file(&file).unwrap();
        fs::rename(&kept, &file).unwrap();
    }
    is_good();
    // Everything belongs to somebody else than the operator.
    let other = Saved::open_as_operator(&directory, operator + 1);
    cannot_find(other, &format!("belongs to the user {operator}"));
}

#[test]
fn links_have_the_same_conditions() {
    let files = TestDirectory::for_sockets();
    let path = |name: &str| files.0.join(name);
    for name in ["by-id", "mapper", "open"] {
        create_directory(&path(name));
    }
    fs::write(path("disk"), "").unwrap();
    symlink("../disk", path("by-id/relative")).unwrap();
    symlink(path("disk"), path("by-id/absolute")).unwrap();
    symlink("relative", path("by-id/twice")).unwrap();
    symlink("loop", path("by-id/loop")).unwrap();
    symlink("../open/disk", path("by-id/open")).unwrap();
    symlink("../mapper", path("by-id/directory")).unwrap();
    symlink("../link/disk", path("by-id/through")).unwrap();
    symlink("missing", path("by-id/broken")).unwrap();
    symlink("..", path("by-id/parent")).unwrap();
    symlink(".", path("link")).unwrap();
    let find = |name: &str| Node::find(&path(name));
    let is_same = |node: Node| {
        let opened = node.open(libc::O_RDONLY).unwrap();
        let opened = tivisor_common::open_file::status(&opened).unwrap();
        (opened.st_dev, opened.st_ino) == (node.status.st_dev, node.status.st_ino)
            && node.path() == path("disk")
    };
    for name in ["disk", "by-id/relative", "by-id/absolute", "by-id/twice"] {
        assert!(is_same(find(name).unwrap()), "{name}");
    }
    cannot_find(find("by-id/loop"), "leads nowhere");
    cannot_find(find("by-id/broken"), "No such file");
    cannot_find(find("by-id/through"), "is a link to a directory");
    cannot_find(find("by-id/parent"), "this is a directory");
    cannot_find(find("link/disk"), "is a link to a directory");
    let directory = find("by-id/directory").unwrap();
    assert_eq!(directory.status.st_mode & libc::S_IFMT, libc::S_IFDIR);

    // The directory to which a link leads counts as much as the first one.
    fs::write(path("open/disk"), "").unwrap();
    assert!(find("by-id/open").is_ok());
    set_mode(&path("open"), 0o777);
    cannot_find(find("by-id/open"), "other users can write to");
    set_mode(&path("open"), 0o1777);
    cannot_find(find("by-id/open"), "other users can create files");
    symlink("../disk", path("open/link")).unwrap();
    cannot_find(find("open/link"), "is not only from root");
    set_mode(&path("by-id"), 0o777);
    cannot_find(find("by-id/relative"), "other users can write to");
    set_mode(&path("by-id"), 0o755);

    // What was found is what is opened, whatever the name means by then.
    let node = find("by-id/relative").unwrap();
    fs::rename(path("disk"), path("old")).unwrap();
    fs::write(path("disk"), "another one").unwrap();
    let opened = fs::File::from(node.open(libc::O_RDONLY).unwrap());
    assert_eq!(opened.metadata().unwrap().len(), 0);
}

#[test]
fn a_name_with_other_bytes_stays_the_same() {
    let files = TestDirectory::for_sockets();
    let name = OsStr::from_bytes(b"a \xff\n");
    let path: PathBuf = files.0.join(name);
    fs::write(&path, "").unwrap();
    assert!(Node::find(&path).is_ok_and(|node| node.path() == path));
}

/// `check_name` sees each of them.
#[test]
fn every_name_on_the_way_is_known() {
    let files = TestDirectory::for_sockets();
    let path = |name: &str| files.0.join(name);
    fs::write(path("disk"), "").unwrap();
    symlink("disk", path("second")).unwrap();
    symlink(path("second"), path("first")).unwrap();
    let node = Node::find(&path("first")).unwrap();
    assert_eq!(node.names, ["first", "second", "disk"].map(path));
}

/// Root becomes the user of the VMM for a moment, and must not trust its files then.
#[test]
fn a_directory_of_the_effective_user_is_not_safe() {
    // SAFETY: the call has no operands.
    if unsafe { libc::geteuid() } != 0 {
        println!("NOT TESTED, this needs root");
        return;
    }
    const USER: u32 = 50_001;
    let files = TestDirectory::for_sockets();
    set_mode(&files.0, 0o755);
    let directory = files.0.join("of-user");
    create_directory(&directory);
    fs::write(directory.join("disk"), "").unwrap();
    std::os::unix::fs::chown(&directory, Some(USER), Some(USER)).unwrap();
    let find = move || Node::find(&directory.join("disk"));
    cannot_find(find(), "belongs to the user 50001");
    let other = std::thread::spawn(move || {
        // The function of the C library would change all threads.
        // SAFETY: the call has no memory operand.
        let result = unsafe { libc::syscall(libc::SYS_setresuid, -1, USER, -1) };
        assert_eq!(result, 0);
        find()
    });
    cannot_find(other.join().unwrap(), "belongs to the user 50001");
}

#[test]
fn only_the_block_device_that_was_checked_is_used() {
    // SAFETY: all fields can be zero.
    let mut checked: libc::stat = unsafe { std::mem::zeroed() };
    checked.st_mode = libc::S_IFBLK | 0o600;
    (checked.st_dev, checked.st_ino, checked.st_rdev) = (1, 2, 3);
    assert!(is_same_block(&checked, &checked));
    let changes: [fn(&mut libc::stat); 4] = [
        |status| status.st_mode = libc::S_IFCHR | 0o600,
        |status| status.st_dev += 1,
        |status| status.st_ino += 1,
        |status| status.st_rdev += 1,
    ];
    for change in changes {
        let mut opened = checked;
        change(&mut opened);
        assert!(!is_same_block(&checked, &opened));
    }
}

#[test]
fn only_the_file_system_of_version_2_counts() {
    assert!(!is_version_2("/proc"));
    assert!(!is_version_2("/missing"));
}

#[test]
fn only_the_own_socket_is_removed() {
    let files = TestDirectory::for_sockets();
    let path = files.0.join("api");
    let test = move || {
        // The umask changes for a moment, and the other threads of the tests must not notice that.
        // SAFETY: the call has no memory operand.
        assert_eq!(unsafe { libc::unshare(libc::CLONE_FS) }, 0);
        let create = || Socket::create(&path, None).unwrap();
        drop(create());
        assert!(!path.exists());

        let socket = create();
        fs::remove_file(&path).unwrap();
        fs::write(&path, "another file").unwrap();
        drop(socket);
        assert_eq!(fs::read(&path).unwrap(), b"another file");
    };
    std::thread::spawn(test).join().unwrap();
}

#[test]
fn hidden_processes_are_noticed() {
    let numbered = |id: u32, root: &str, system: &str| {
        format!("{id} 25 0:29 {root} /proc rw,nosuid shared:12 - {system}\n")
    };
    let mount = |root, system| numbered(30, root, system);
    let normal = mount("/", "proc proc rw");
    // Another one at the same place, whatever the order is.
    let other = numbered(3, "/", "proc proc rw,hidepid=2") + &numbered(300, "/1", "tmpfs x rw");
    for mounts in [
        normal.clone(),
        other.clone() + &normal,
        normal.clone() + &other,
        mount("/", "proc proc rw,hidepid=0"),
        mount("/", "proc proc rw,hidepid=off,gid=5"),
    ] {
        assert_eq!(check_mount(&mounts, 30), Ok(()), "{mounts}");
    }
    for (mounts, expected) in [
        (other, "the mount of /proc is not known"),
        (
            numbered(3, "/", "proc proc rw") + &mount("/", "proc proc rw,hidepid=1"),
            "hidepid=1, which can hide",
        ),
        (
            mount("/", "proc proc rw,gid=5,hidepid=invisible"),
            "hidepid=invisible",
        ),
        (
            mount("/", "proc proc rw,hidepid=ptraceable"),
            "hidepid=ptraceable",
        ),
        (mount("/", "tmpfs proc rw"), "not a complete"),
        (mount("/1", "proc proc rw"), "not a complete"),
    ] {
        cannot_find(check_mount(&mounts, 30), expected);
    }
}

#[test]
fn only_the_own_namespace_counts() {
    let own = std::process::id();
    let is_own = |numbers: &str| is_own_namespace(&format!("Pid:\t{own}\nNSpid:{numbers}\n"));
    assert!(is_own(&format!("\t{own}")));
    // The number in the other namespace, which can be the same one.
    assert!(!is_own(&format!("\t{own}\t{own}")));
    assert!(!is_own(&format!("\t{}\t{own}", own + 1)));
    assert!(!is_own(&format!("\t{}", own + 1)));
    assert!(!is_own(""));
    assert!(!is_own_namespace(&format!("Pid:\t{own}\n")));
}

#[test]
fn only_a_process_that_has_ended_can_be_left() {
    let status = |state: &str, uids: &str, threads: &str| {
        format!("Name:\tUid: 7\nState:\t{state}\nUid:\t{uids}\nThreads:\t{threads}\n")
    };
    let other = "1\t1\t1\t1";
    for uids in ["7\t1\t1\t1", "1\t7\t1\t1", "1\t1\t7\t1", "1\t1\t1\t7"] {
        assert_eq!(can_act(&status("S (sleeping)", uids, "1"), 7), Some(true));
        assert_eq!(can_act(&status("T (stopped)", uids, "1"), 7), Some(true));
        assert_eq!(can_act(&status("Z (zombie)", uids, "1"), 7), Some(false));
        // Its first thread has ended, but another one has not.
        assert_eq!(can_act(&status("Z (zombie)", uids, "2"), 7), Some(true));
    }
    assert_eq!(can_act(&status("S (sleeping)", other, "1"), 7), Some(false));
    for wrong in [
        String::new(),
        status("S", "7 7 7", "1"),
        status("S", "7 7 7 x", "1"),
        status("", other, "1"),
        status("S", other, ""),
        "Uid:\t1\t1\t1\t1\n".into(),
    ] {
        assert_eq!(can_act(&wrong, 7), None, "{wrong:?}");
    }
}
