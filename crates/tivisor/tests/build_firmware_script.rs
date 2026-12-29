//! `scripts/build-firmware.sh`, with programs that imitate Git and the build. Nothing is downloaded
//! or compiled.
//!
//! The image and the file with its information have to belong together whatever happens. Otherwise,
//! TiVisor would refuse a good image, or somebody would use a wrong one.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use tivisor::firmware::info::{Info, Kind};

#[path = "common/directory.rs"]
mod directory;
use directory::Directory;

const SCRIPT: &str = include_str!("../../../scripts/build-firmware.sh");
/// Where all real builds happen. The tests use their own directory.
const BUILD: &str = "build=/var/tmp/tivisor-firmware\n";
const LIMIT: Duration = Duration::from_secs(60);

/// Instead of `git`. The only submodule is `module`.
const GIT: &str = r#"#!/bin/sh
for argument in "$@"; do
    case $argument in
    --work-tree=*) tree=${argument#*=} ;;
    ls-tree) printf '160000 commit 1111111111111111111111111111111111111111\tmodule\n' ;;
    config) echo https://localhost/module ;;
    checkout) echo : >"$tree/edksetup.sh" ;;
    esac
done
"#;

/// Instead of the build of EDK II. The file `mode` tells what goes wrong, and `builds` gets a line for
/// each call. The image tells how many builds there were.
const BUILD_PROGRAM: &str = r#"#!/bin/sh
set -eu
here=${0%/*}
echo build >>"$here/builds"
case $(cat "$here/mode") in
fail) exit 1 ;;
hang) : >"$here/hangs"; sleep 60 ;;
slow) sleep 1 ;;
esac
size=4194304
[ "$(cat "$here/mode")" != short ] || size=1000
directory=Build/OvmfX64/RELEASE_GCC/FV
mkdir -p "$directory"
wc -l <"$here/builds" >"$directory/OVMF.fd"
truncate -s "$size" "$directory/OVMF.fd"
"#;

struct Test(Directory);

impl Test {
    fn new() -> Self {
        let test = Self(Directory::new_in(&std::env::temp_dir()));
        let work = format!("build={}\n", test.path("work").display());
        assert_eq!(SCRIPT.matches(BUILD).count(), 1);
        for directory in ["scripts", "bin"] {
            fs::create_dir(test.path(directory)).unwrap();
        }
        test.program("scripts/build-firmware.sh", &SCRIPT.replace(BUILD, &work));
        test.program("bin/git", GIT);
        test.program("bin/build", BUILD_PROGRAM);
        for tool in "g++ gcc iasl ld make nasm objcopy python3".split(' ') {
            test.program(&format!("bin/{tool}"), "#!/bin/sh\necho version 1\n");
        }
        test.set_mode("good");
        test
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.0.join(name)
    }

    fn program(&self, name: &str, content: &str) {
        fs::write(self.path(name), content).unwrap();
        fs::set_permissions(self.path(name), PermissionsExt::from_mode(0o755)).unwrap();
    }

    fn set_mode(&self, mode: &str) {
        fs::write(self.path("bin/mode"), mode).unwrap();
    }

    fn builds(&self) -> usize {
        let builds = fs::read_to_string(self.path("bin/builds")).unwrap_or_default();
        builds.lines().count()
    }

    fn start(&self, arguments: &[&str]) -> Child {
        let path = format!(
            "{}:{}",
            self.path("bin").display(),
            std::env::var("PATH").unwrap()
        );
        Command::new(self.path("scripts/build-firmware.sh"))
            .args(arguments)
            .env("PATH", path)
            .env("JOBS", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // So that a test can end everything that belongs to it.
            .process_group(0)
            .spawn()
            .unwrap()
    }

    fn run(&self, arguments: &[&str]) -> Output {
        self.start(arguments).wait_with_output().unwrap()
    }

    #[track_caller]
    fn succeeds(&self, arguments: &[&str]) -> String {
        let output = self.run(arguments);
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn image(&self, name: &str) -> PathBuf {
        self.path(".tmp/firmware").join(name)
    }

    /// The image and its information are both there and belong together, or both are not.
    #[track_caller]
    fn has(&self, name: &str, kind: Option<Kind>) {
        let image = self.image(name);
        let info = self.image(&format!("{name}.info"));
        let Some(kind) = kind else {
            assert!(!image.exists() && !info.exists());
            return;
        };
        let info = Info::parse(&fs::read(info).unwrap()).unwrap();
        assert_eq!(info.check(&fs::read(image).unwrap(), kind), Ok(()));
    }
}

fn kill_all(child: &mut Child) {
    let group = libc::pid_t::try_from(child.id()).unwrap();
    // SAFETY: the call has no memory operands, and the group belongs to this test.
    unsafe { libc::kill(-group, libc::SIGKILL) };
    child.wait().unwrap();
}

fn wait_for(path: &Path) {
    let start = Instant::now();
    while !path.exists() {
        assert!(start.elapsed() < LIMIT, "{path:?} does not appear");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn both_images_have_their_information() {
    let test = Test::new();
    assert!(test.succeeds(&[]).contains("built: "));
    test.has("OVMF.fd", Some(Kind::Plain));
    test.has("OVMF-variables.fd", None);
    assert!(test.succeeds(&["variables"]).contains("built: "));
    test.has("OVMF.fd", Some(Kind::Plain));
    test.has("OVMF-variables.fd", Some(Kind::Variables));
    for arguments in [&[][..], &["variables"]] {
        assert!(test.succeeds(arguments).contains("already present: "));
    }
    assert_eq!(test.builds(), 2);
    assert!(!test.run(&["other"]).status.success());
    assert!(!test.run(&["variables", "variables"]).status.success());
}

/// TiVisor refuses each of these, and tells the user to run the script.
#[test]
fn wrong_information_is_repaired() {
    let test = Test::new();
    test.succeeds(&["variables"]);
    let path = test.image("OVMF-variables.fd.info");
    let good = fs::read(&path).unwrap();
    let changes: [(&str, Vec<u8>); 7] = [
        ("empty", vec![]),
        ("a line more", [&good[..], b"\n"].concat()),
        ("a zero more", [&good[..], b"\0"].concat()),
        (
            "a zero in between",
            [&good[..20], b"\0", &good[20..]].concat(),
        ),
        ("no end of the line", good[..good.len() - 1].to_vec()),
        ("another", b"something else\n".into()),
        ("missing", vec![]),
    ];
    for (name, wrong) in changes {
        assert!(Info::parse(&wrong).is_err(), "{name}");
        fs::write(&path, wrong).unwrap();
        if name == "missing" {
            fs::remove_file(&path).unwrap();
        }
        test.succeeds(&["variables"]);
        assert!(fs::read(&path).unwrap() == good, "{name}");
        assert!(!test.image("partial-info").exists());
    }
    assert_eq!(test.builds(), 1);
}

/// No test may use an image of an older version of the script, or a part of a new one.
#[test]
fn a_build_that_fails_leaves_no_image() {
    for mode in ["fail", "short"] {
        let test = Test::new();
        for is_new in [true, false] {
            test.set_mode(mode);
            let output = test.run(&["variables"]);
            assert!(!output.status.success(), "{mode}: {output:?}");
            test.has("OVMF-variables.fd", None);
            test.set_mode("good");
            test.succeeds(&["variables"]);
            test.has("OVMF-variables.fd", Some(Kind::Variables));
            if is_new {
                // Not the image that the script knows any more.
                fs::write(test.image("OVMF-variables.fd"), "another").unwrap();
            }
        }
        assert_eq!(test.builds(), 4, "{mode}");
    }
}

#[test]
fn a_build_that_is_killed_leaves_no_image() {
    let test = Test::new();
    test.succeeds(&[]);
    fs::write(test.image("OVMF.fd"), "another").unwrap();
    test.set_mode("hang");
    let mut child = test.start(&[]);
    wait_for(&test.path("bin/hangs"));
    test.has("OVMF.fd", None);
    kill_all(&mut child);
    test.has("OVMF.fd", None);
    test.set_mode("good");
    test.succeeds(&[]);
    test.has("OVMF.fd", Some(Kind::Plain));
}

/// The second one waits, and then uses what the first one has made.
#[test]
fn two_builds_do_not_disturb_each_other() {
    let test = Test::new();
    test.set_mode("slow");
    let children = [&[][..], &[], &["variables"]].map(|arguments| test.start(arguments));
    let mut present = 0;
    for child in children {
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        present += usize::from(String::from_utf8_lossy(&output.stdout).contains("already present"));
    }
    assert_eq!((present, test.builds()), (1, 2));
    test.has("OVMF.fd", Some(Kind::Plain));
    test.has("OVMF-variables.fd", Some(Kind::Variables));
}
