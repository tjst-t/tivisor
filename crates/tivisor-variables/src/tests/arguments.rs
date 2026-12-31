//! The command line.

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;

use crate::arguments::{Command, Connection, Start, USAGE, parse};

fn run(text: &str) -> Result<Command, String> {
    parse(text.split_whitespace().map(OsString::from))
}

fn serve(connection: Connection, start: Start) -> Result<Command, String> {
    Ok(Command::Serve {
        store: "STORE".into(),
        connection,
        start,
    })
}

fn keep(start: Start) -> Result<Command, String> {
    Ok(Command::Keep {
        store: "STORE".into(),
        connection: 3,
        control: 4,
        start,
    })
}

#[test]
fn correct_arguments_are_understood() {
    let user = 1000;
    let socket = || Connection::Socket {
        path: "PATH".into(),
        user,
    };
    let usual = Start::Usual;
    let [old, new] = [false, true].map(|is_new| Start::Restore { is_new });
    for (text, expected) in [
        ("serve STORE --fd 3", serve(Connection::Connected(3), usual)),
        ("serve --fd 3 STORE", serve(Connection::Connected(3), usual)),
        (
            "serve STORE --fd 3 --for-restore",
            serve(Connection::Connected(3), old),
        ),
        (
            "serve STORE --new-store --fd 3 --for-restore",
            serve(Connection::Connected(3), new),
        ),
        (
            "serve STORE --socket PATH --peer-user 1000",
            serve(socket(), usual),
        ),
        (
            "serve STORE --peer-user 1000 --socket PATH --for-restore",
            serve(socket(), old),
        ),
        (
            "serve STORE --listen-fd 4 --peer-user 1000",
            serve(Connection::Listening { socket: 4, user }, usual),
        ),
        ("keep STORE --fd 3 --control-fd 4", keep(usual)),
        ("keep --control-fd 4 STORE --fd 3 --for-restore", keep(old)),
        (
            "keep STORE --fd 3 --control-fd 4 --for-restore --new-store",
            keep(new),
        ),
        ("keep --help", Ok(Command::Help)),
        (
            "create STORE --template none",
            Ok(Command::Create {
                store: "STORE".into(),
            }),
        ),
        ("--help", Ok(Command::Help)),
        ("create --help", Ok(Command::Help)),
        ("serve -h --fd", Ok(Command::Help)),
        ("--version", Ok(Command::Version)),
    ] {
        assert_eq!(run(text), expected, "{text}");
    }
    assert!(USAGE.lines().all(|line| line.len() <= 100));
    // Every option is explained.
    for option in [
        "--fd",
        "--control-fd",
        "--socket",
        "--listen-fd",
        "--peer-user",
        "--for-restore",
        "--new-store",
        "--template",
    ] {
        assert!(USAGE.contains(&format!("\n  {option} ")), "{option}");
    }
}

#[test]
fn wrong_arguments_are_refused() {
    for (text, expected) in [
        ("", "command is missing"),
        ("Serve STORE --fd 3", "no command"),
        ("serve --fd 3", "directory"),
        ("serve STORE OTHER --fd 3", "one argument too many"),
        ("serve STORE", "exactly one"),
        (
            "serve STORE --fd 3 --socket PATH --peer-user 1",
            "exactly one",
        ),
        (
            "serve STORE --fd 3 --listen-fd 4 --peer-user 1",
            "exactly one",
        ),
        ("serve STORE --fd 3 --fd 4", "twice"),
        ("serve STORE --fd 3 --peer-user 1", "cannot be used"),
        ("serve STORE --fd 3 --template none", "cannot be used"),
        ("serve STORE --fd 3 --new-store", "needs --for-restore"),
        ("serve STORE --fd 3 --other", "no argument"),
        ("serve STORE --fd=3", "no argument"),
        ("serve STORE --fd", "needs a value"),
        ("serve STORE --fd 2", "from 3"),
        ("serve STORE --fd -3", "from 3"),
        ("serve STORE --fd +3", "from 3"),
        ("serve STORE --fd 3x", "from 3"),
        ("serve STORE --fd 2147483648", "from 3"),
        ("serve STORE --socket PATH", "needs --peer-user"),
        ("serve STORE --listen-fd 3", "needs --peer-user"),
        (
            "serve STORE --socket PATH --peer-user me",
            "number of a user",
        ),
        (
            "serve STORE --socket PATH --peer-user 4294967295",
            "number of a user",
        ),
        (
            "serve STORE --socket PATH --peer-user 4294967296",
            "number of a user",
        ),
        // Another connection could bring the keys back that it wants (8.5).
        (
            "serve STORE --listen-fd 3 --peer-user 1 --for-restore",
            "cannot be used with --listen-fd",
        ),
        ("keep STORE --fd 3", "--control-fd is missing"),
        ("keep STORE --control-fd 3", "--fd is missing"),
        ("keep STORE --fd 3 --control-fd 3", "different descriptors"),
        ("keep STORE --fd 3 --control-fd 2", "from 3"),
        ("keep --fd 3 --control-fd 4", "directory"),
        (
            "keep STORE --fd 3 --control-fd 4 --new-store",
            "needs --for-restore",
        ),
        // It never waits for somebody to connect, so nobody else can.
        (
            "keep STORE --fd 3 --control-fd 4 --socket PATH",
            "cannot be used",
        ),
        (
            "keep STORE --fd 3 --control-fd 4 --peer-user 1",
            "cannot be used",
        ),
        ("serve STORE --fd 3 --control-fd 4", "cannot be used"),
        ("create STORE", "--template is missing"),
        ("create STORE --template microsoft", "no template"),
        ("create STORE --template none --fd 3", "cannot be used"),
        ("create --template none", "directory"),
    ] {
        let error = run(text).unwrap_err();
        assert!(error.contains(expected), "{text}: {error}");
    }
    let strange = ["serve", "STORE", "--fd"].map(OsString::from).into_iter();
    let strange = strange.chain([OsString::from_vec(vec![0xff])]);
    assert!(parse(strange).is_err());
}
