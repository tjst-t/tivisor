use std::fmt::Write;
#[cfg(not(miri))]
use std::process::Command;

use super::*;

const IMAGE: &[u8] = b"any image";
const OTHER: &[u8] = b"any imagf";

/// What the script writes about `image`.
fn text(kind: &str, image: &[u8]) -> String {
    let (source, options) = TESTED[0];
    text_with(kind, source, options, image)
}

fn text_with(kind: &str, source: &str, options: &str, image: &[u8]) -> String {
    let mut hash = String::new();
    for byte in sha256(image) {
        write!(hash, "{byte:02x}").unwrap();
    }
    format!(
        "tivisor-firmware-info 1\nkind {kind}\nedk2 {source}\noptions {options}\nsha256 {hash}\n"
    )
}

/// The results with and without a store for variables.
fn both(info: Option<&[u8]>) -> (Result<Kind, Problem>, Result<Option<Problem>, Problem>) {
    (
        check_with_variables(IMAGE, info).map(|info| info.kind()),
        check_without_variables(IMAGE, info),
    )
}

/// Every line of the table in 10.1 of 06-variable-service.md.
#[test]
fn only_the_right_kind_can_start() {
    use Problem::*;
    let (source, options) = TESTED[0];
    let other_source = source.replace('5', "6");
    let version = |version| {
        let text = text("variables", IMAGE);
        text.replacen("info 1", &format!("info {version}"), 1)
    };
    let warns = |problem| (Err(problem), Ok(Some(problem)));
    for (info, expected) in [
        (
            text("variables", IMAGE),
            (Ok(Kind::Variables), Err(WrongKind(Kind::Variables))),
        ),
        (
            text("plain", IMAGE),
            (Err(WrongKind(Kind::Plain)), Ok(None)),
        ),
        // Nobody knows the kind of the image here, whatever the text says.
        (text("variables", OTHER), warns(OtherImage)),
        (text("plain", OTHER), warns(OtherImage)),
        (text("variables-2", IMAGE), warns(Unknown)),
        (version("2"), warns(Unknown)),
        (version("999999999"), warns(Unknown)),
        (
            "tivisor-firmware-info 2\nsomething new\n".into(),
            warns(Unknown),
        ),
        (version("1000000000"), warns(Damaged)),
        (version("01"), warns(Damaged)),
        (version("0"), warns(Damaged)),
        (version(""), warns(Damaged)),
        (version("+2"), warns(Damaged)),
        (String::new(), warns(Damaged)),
        // Only a VM with variables depends on this.
        (
            text_with("variables", &other_source, options, IMAGE),
            (Err(NotTested), Err(WrongKind(Kind::Variables))),
        ),
        (
            text_with(
                "variables",
                source,
                &options.replace("TPM1_ENABLE=FALSE", "TPM1_ENABLE=TRUE"),
                IMAGE,
            ),
            (Err(NotTested), Err(WrongKind(Kind::Variables))),
        ),
        (
            text_with("plain", &other_source, "-D X", IMAGE),
            (Err(WrongKind(Kind::Plain)), Ok(None)),
        ),
    ] {
        assert_eq!(both(Some(info.as_bytes())), expected, "{info}");
    }
    assert_eq!(both(None), (Err(Missing), Ok(None)));
}

/// A saved VM needs its image also if a later version of TiVisor does not know it any more.
#[test]
fn a_restore_compares_the_kind_and_the_image() {
    let info = Info::parse(text_with("variables", &"0".repeat(40), "-D X", IMAGE).as_bytes());
    let info = info.unwrap();
    assert_eq!(info.check(IMAGE, Kind::Variables), Ok(()));
    let wrong_kind = Err(Problem::WrongKind(Kind::Variables));
    assert_eq!(info.check(IMAGE, Kind::Plain), wrong_kind);
    assert_eq!(info.check(OTHER, Kind::Variables), Err(Problem::OtherImage));
}

#[test]
fn the_length_is_limited() {
    let with_length = |len: usize| {
        let empty = text_with("plain", TESTED[0].0, "", IMAGE).len();
        let text = text_with("plain", TESTED[0].0, &"x".repeat(len - empty), IMAGE);
        assert_eq!(text.len(), len);
        Info::parse(text.as_bytes())
    };
    assert!(with_length(Info::MAX_LEN).is_ok());
    assert_eq!(with_length(Info::MAX_LEN + 1), Err(Problem::Damaged));
}

/// Every single change either gives another value, or is found. So no two texts mean the same.
#[test]
fn each_information_has_one_form() {
    let original = text("variables", IMAGE);
    let value = Info::parse(original.as_bytes()).unwrap();
    let mut accepted = 0;
    let mut check = |changed: &[u8]| {
        if let Ok(info) = Info::parse(changed) {
            assert_ne!(info, value, "{:?}", String::from_utf8_lossy(changed));
            // Whoever prints a value must not print control characters with it.
            let is_text = |b: &u8| matches!(b, b' '..=b'~' | b'\n');
            assert!(
                changed.iter().all(is_text),
                "{:?}",
                String::from_utf8_lossy(changed)
            );
            accepted += 1;
        }
    };
    let bytes = original.as_bytes();
    for i in 0..bytes.len() {
        // Without the rest, and without this byte.
        assert_eq!(Info::parse(&bytes[..i]), Err(Problem::Damaged), "{i}");
        check(&[&bytes[..i], &bytes[i + 1..]].concat());
        for new in [
            0, b'\t', b'\n', b'\r', b' ', b'A', b'a', b'0', b'~', 0x7f, 0xff,
        ] {
            check(&[&bytes[..i], &[new], &bytes[i..]].concat());
            if bytes[i] != new {
                check(&[&bytes[..i], &[new], &bytes[i + 1..]].concat());
            }
        }
    }
    // Changes of the commit ID, the options and the hash are other values.
    assert!(accepted > 100, "{accepted}");

    let lines: Vec<_> = original.split_inclusive('\n').collect();
    for i in 0..lines.len() {
        let mut without = lines.clone();
        without.remove(i);
        let mut twice = lines.clone();
        twice.insert(i, lines[i]);
        let mut swapped = lines.clone();
        swapped.swap(i, (i + 1) % lines.len());
        for changed in [without, twice, swapped] {
            let changed = changed.concat();
            assert_eq!(
                Info::parse(changed.as_bytes()),
                Err(Problem::Damaged),
                "{changed}"
            );
        }
    }
    for changed in [
        original.clone() + "\n",
        original.clone() + "more",
        original.replace('\n', "\r\n"),
        original.replace("sha256 ", "sha256 00"),
        original.replace("edk2 ", "edk2 00"),
        original.replace("kind variables", "kind Variables"),
        original.replace("kind variables", "kind "),
        original.replace("options ", "options  "),
    ] {
        assert_eq!(
            Info::parse(changed.as_bytes()),
            Err(Problem::Damaged),
            "{changed}"
        );
    }
}

/// The messages name the command that helps, and say no more than what is known.
#[test]
fn the_messages_tell_what_to_do() {
    use Problem::*;
    let command = "scripts/build-firmware.sh variables";
    for (problem, has_command) in [
        (Missing, true),
        (Damaged, false),
        (Unknown, false),
        (OtherImage, false),
        (WrongKind(Kind::Plain), true),
        (WrongKind(Kind::Variables), false),
        (NotTested, true),
    ] {
        let message = problem.to_string();
        assert_eq!(message.contains(command), has_command, "{message}");
        assert!(message.contains("\nhint: "), "{message}");
    }
    let message = NotTested.to_string();
    assert!(message.contains("that does not mean that the image is wrong"));
}

/// The list has what the script builds now. It runs the part of the script that chooses that.
#[cfg(not(miri))]
#[test]
fn the_script_builds_a_tested_version() {
    const SCRIPT: &str = include_str!("../../../../../scripts/build-firmware.sh");
    let start = SCRIPT.find("\ncommit=").unwrap();
    let end = SCRIPT.find("\nsize=").unwrap();
    let describe = SCRIPT.find("\ndescribe() {").unwrap();
    let describe = &SCRIPT[describe..][..SCRIPT[describe..].find("\n}\n").unwrap() + 3];
    for (name, kind) in [("plain", Kind::Plain), ("variables", Kind::Variables)] {
        // The image is an empty file.
        let part = &SCRIPT[start..end];
        let program = format!("set -eu\nkind={name}{part}{describe}describe /dev/null");
        let output = Command::new("sh").args(["-c", &program]).output().unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{output:?}");
        let info = Info::parse(&output.stdout).unwrap_or_else(|e| panic!("{e}: {text}"));
        assert_eq!(info.check(b"", kind), Ok(()), "{text}");
        assert_eq!(info.is_tested(), kind == Kind::Variables, "{text}");
    }
}
