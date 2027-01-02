use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant, SystemTime};
use std::{fs, io, thread};

use super::connection::{
    Closed, Connection, Limits, Next, PAUSE as PART_PAUSE, ROOM_PAUSE, SEND_FLAGS, Shared,
};
use super::descriptors::Closer;
use super::events::Events;
use super::rate::Rate;
use super::request::{Answer, answer};
use super::server::{MAX_CONNECTIONS, Server, Users, allowed, milliseconds, peer};
use super::stream::{PEEK_FLAGS, RECEIVE_FLAGS, Stream};
use super::{Operator, socket};
use crate::directory::Directory;
use crate::filter::Evaluate;
use crate::json::{self, MESSAGE_SIZE, Value, read_message};
use crate::lists;
use crate::seccomp::Allowed;

mod client;
mod console;
#[path = "../../tests/common/descriptors.rs"]
mod descriptors;
mod device_jobs;
mod events;
mod input;
mod operations;
mod save;
mod stream;
mod vm;
use descriptors::send_descriptors;
use vm::Fake;

/// Longer than everything on a busy host.
const TIMEOUT: Duration = Duration::from_secs(600);

const INFO: &str = r#"{"method":"org.varlink.service.GetInfo"}"#;
/// Another interface, so descriptors do not end the connection. There is no such method yet.
const UNKNOWN: &str = r#"{"method":"io.github.tjst-t.tivisor.vm0.Unknown"}"#;
const DESCRIBE: &str = r#"{"method":"org.varlink.service.GetInterfaceDescription","parameters":{"interface":"io.github.tjst-t.tivisor.vm0"}}"#;
const DEFINITION: &str =
    include_str!("../../../../docs/spec/02-management-api/io.github.tjst-t.tivisor.vm0.varlink");

#[test]
fn the_lists_of_the_threads_are_known() {
    let files = [(7, "LISTENER"), (8, "EPOLL"), (9, "WAKE")];
    lists::check("api", &allowed(&7, &8, &9), &files);
    lists::check("api-control", &super::control::allowed(), &[]);
    let operations = super::control::allowed_for_operations();
    lists::check("api-operation", &operations, &[]);
    lists::check("console", &super::console::allowed(), &[]);
    lists::check("api-close", &super::descriptors::allowed(), &[]);
}

fn terminated(message: &str) -> Vec<u8> {
    [message.as_bytes(), b"\0"].concat()
}

/// The reply that a request must have.
fn reply(request: &str) -> Vec<u8> {
    match answer(request.as_bytes(), 0) {
        Answer::Reply(reply) => reply,
        answer => panic!("{request}: {answer:?}"),
    }
}

/// Reads a reply like a client: the error and the parameters.
fn parse(reply: &[u8]) -> (Option<String>, Vec<(String, Value)>) {
    let (&nul, message) = reply.split_last().unwrap();
    assert_eq!(nul, 0);
    let (mut error, mut parameters) = (None, Vec::new());
    let message = read_message(message, json::Limits::RESPONSE).unwrap();
    for (name, value) in message.members() {
        match (name.as_str(), value) {
            ("error", Value::String(name)) => error = Some(name.clone()),
            ("parameters", Value::Object(object)) => {
                for (name, value) in object.members() {
                    let value = match value {
                        Value::String(value) => Value::String(value.clone()),
                        Value::Array(values) => {
                            assert!(values.iter().all(|v| matches!(v, Value::String(_))));
                            Value::Integer(values.len() as i64)
                        }
                        value => panic!("{name}: {value:?}"),
                    };
                    parameters.push((name.clone(), value));
                }
            }
            member => panic!("{member:?}"),
        }
    }
    (error, parameters)
}

#[test]
fn the_service_describes_itself() {
    let (error, parameters) = parse(&reply(INFO));
    assert_eq!(error, None);
    let names: Vec<_> = parameters.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["vendor", "product", "version", "url", "interfaces"]);
    assert_eq!(parameters[4].1, Value::Integer(2));

    let own = include_str!("org.varlink.service.varlink");
    for (interface, definition) in [
        ("org.varlink.service", own),
        ("io.github.tjst-t.tivisor.vm0", DEFINITION),
    ] {
        assert!(definition.contains(&format!("\ninterface {interface}\n")));
        let request = DESCRIBE.replace("io.github.tjst-t.tivisor.vm0", interface);
        let expected = ("description".into(), Value::String(definition.into()));
        assert_eq!(parse(&reply(&request)), (None, vec![expected]));
    }
}

#[test]
fn what_cannot_be_done_has_an_error() {
    let own = "org.varlink.service";
    let vm = "io.github.tjst-t.tivisor.vm0";
    let long = "x".repeat(1000);
    for (request, error, parameter, value) in [
        // The methods in the definition, and others.
        (
            UNKNOWN.into(),
            "MethodNotFound",
            "method",
            format!("{vm}.Unknown"),
        ),
        (
            format!(r#"{{"method":"{vm}.Pau"}}"#),
            "MethodNotFound",
            "method",
            format!("{vm}.Pau"),
        ),
        (
            format!(r#"{{"method":"{vm}."}}"#),
            "MethodNotFound",
            "method",
            format!("{vm}."),
        ),
        (
            format!(r#"{{"method":"{own}.Pause"}}"#),
            "MethodNotFound",
            "method",
            format!("{own}.Pause"),
        ),
        (
            r#"{"method":"org.example.Pause"}"#.into(),
            "InterfaceNotFound",
            "interface",
            "org.example".into(),
        ),
        (
            format!(r#"{{"method":"{long}.Pause"}}"#),
            "InterfaceNotFound",
            "interface",
            long.clone(),
        ),
        (
            DESCRIBE.replace(vm, "org.example"),
            "InterfaceNotFound",
            "interface",
            "org.example".into(),
        ),
        // Before the parameters, which nobody can know then.
        (
            format!(r#"{{"method":"{own}.X","parameters":{{"a":1}}}}"#),
            "MethodNotFound",
            "method",
            format!("{own}.X"),
        ),
        (
            format!(r#"{{"method":"{own}.X","parameters":[]}}"#),
            "MethodNotFound",
            "method",
            format!("{own}.X"),
        ),
        (
            format!(r#"{{"method":"{vm}.Save","parameters":[]}}"#),
            "InvalidParameter",
            "parameter",
            "parameters".into(),
        ),
        // The members of the request.
        (
            "{}".into(),
            "InvalidParameter",
            "parameter",
            "method".into(),
        ),
        (
            r#"{"method":1}"#.into(),
            "InvalidParameter",
            "parameter",
            "method".into(),
        ),
        (
            r#"{"method":"GetInfo"}"#.into(),
            "InvalidParameter",
            "parameter",
            "method".into(),
        ),
        (
            INFO.replace('}', r#","more":1}"#),
            "InvalidParameter",
            "parameter",
            "more".into(),
        ),
        (
            INFO.replace('}', r#","upgrade":true}"#),
            "InvalidParameter",
            "parameter",
            "upgrade".into(),
        ),
        (
            INFO.replace('}', r#","upgrade":0}"#),
            "InvalidParameter",
            "parameter",
            "upgrade".into(),
        ),
        (
            INFO.replace('}', r#","parameters":[]}"#),
            "InvalidParameter",
            "parameter",
            "parameters".into(),
        ),
        (
            INFO.replace('}', r#","mroe":true}"#),
            "InvalidParameter",
            "parameter",
            "mroe".into(),
        ),
        // The parameters.
        (
            INFO.replace('}', r#","parameters":{"a\n":null}}"#),
            "InvalidParameter",
            "parameter",
            "a\n".into(),
        ),
        (
            format!(r#"{{"method":"{own}.GetInterfaceDescription"}}"#),
            "InvalidParameter",
            "parameter",
            "interface".into(),
        ),
        (
            DESCRIBE.replace(&format!("\"{vm}\""), "3"),
            "InvalidParameter",
            "parameter",
            "interface".into(),
        ),
        (
            DESCRIBE.replace("}}", r#","b":2}}"#),
            "InvalidParameter",
            "parameter",
            "b".into(),
        ),
    ] {
        let expected = vec![(parameter.into(), Value::String(value))];
        let result = parse(&reply(&request));
        assert_eq!(
            result,
            (Some(format!("{own}.{error}")), expected),
            "{request}"
        );
        // Nobody waits for the error.
        let oneway = request
            .replacen('{', r#"{"oneway":true,"#, 1)
            .replace(",}", "}");
        assert_eq!(answer(oneway.as_bytes(), 0), Answer::Nothing, "{oneway}");
    }
}

#[test]
fn flags_do_not_change_the_reply_of_a_method_with_one_reply() {
    for flags in [
        r#""more":true"#,
        r#""more":false,"oneway":false,"upgrade":false"#,
        r#""more":null,"oneway":null,"upgrade":null,"parameters":null"#,
        r#""parameters":{}"#,
    ] {
        let request = INFO.replace('}', &format!(",{flags}}}"));
        assert_eq!(reply(&request), reply(INFO), "{flags}");
    }
    let oneway = INFO.replace('}', r#","oneway":true}"#);
    assert_eq!(answer(oneway.as_bytes(), 0), Answer::Nothing);
}

#[test]
fn the_connection_ends_if_nobody_knows_who_waits_for_what() {
    for request in [
        "",
        "{",
        "[]",
        r#"{"method":"a.B","method":"a.B"}"#,
        r#"{"method":"a.B","oneway":1}"#,
        r#"{"method":"a.B","parameters":{"a":1.5}}"#,
    ] {
        assert_eq!(answer(request.as_bytes(), 0), Answer::Close, "{request}");
    }
    assert_eq!(answer(&[b'{', 0xff, b'}'], 0), Answer::Close);
    // The standard interface has nothing to do with descriptors.
    for (request, expected) in [
        (INFO, Answer::Close),
        (UNKNOWN, Answer::Reply(reply(UNKNOWN))),
    ] {
        assert_eq!(answer(request.as_bytes(), 1), expected, "{request}");
    }
}

/// One connection without a thread, at a time that the test chooses.
struct Pair {
    client: UnixStream,
    connection: Connection,
    shared: Shared,
    /// Nobody closes the descriptors, so that the test can count them.
    closing: Receiver<OwnedFd>,
    now: Instant,
}

impl Pair {
    fn new() -> Self {
        let (closer, closing) = Closer::stuck();
        Self::with(closer, closing)
    }

    fn with(closer: Closer, closing: Receiver<OwnedFd>) -> Self {
        let (client, server) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        let now = Instant::now();
        let limits = Limits::DEFAULT;
        Self {
            client,
            connection: Connection::new(Stream::new(server.into(), &closer), &limits, now),
            shared: Shared {
                limits,
                rate: Rate::new(limits.all_requests, limits.all_requests, now),
                closer,
                answer,
                events: Events::default(),
            },
            closing,
            now,
        }
    }

    fn step(&mut self) -> Result<Next, Closed> {
        self.connection.step(&mut self.shared, self.now)
    }

    /// Closes the connection as the server does. Returns how many files the other thread had to close
    /// until now, with those of the requests.
    fn close(&mut self) -> usize {
        while self.connection.close(self.now).is_some() {}
        self.closing.try_iter().count()
    }

    /// Does everything that is possible at this time, without the pause after a part of a request.
    fn work(&mut self) -> Result<Next, Closed> {
        loop {
            match self.step()? {
                Next::Now => {}
                Next::At(time) if time == self.now + PART_PAUSE => {}
                next => return Ok(next),
            }
        }
    }

    /// The same, and does not wait for the limit of the rate.
    fn work_later(&mut self) -> Result<Next, Closed> {
        // No test has more requests.
        for _ in 0..10_000 {
            match self.work()? {
                Next::At(time) => self.now = time,
                next => return Ok(next),
            }
        }
        panic!("the delay does not end");
    }

    /// Makes the buffer for replies as small as possible. The usual size depends on the host.
    fn shrink_buffer(&self) {
        let size: libc::c_int = 1;
        // SAFETY: the value is valid for its size.
        let result = unsafe {
            libc::setsockopt(
                self.connection.as_fd().as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&raw const size).cast(),
                size_of_val(&size) as libc::socklen_t,
            )
        };
        assert_eq!(result, 0);
    }

    fn send(&self, data: &[u8]) {
        assert_eq!((&self.client).write(data).unwrap(), data.len());
    }

    fn send_with(&self, data: &[u8], descriptors: &[RawFd]) {
        let sent = send_descriptors(&self.client, data, descriptors).unwrap();
        assert_eq!(sent, data.len());
    }

    /// What the client can receive now.
    fn received(&self) -> Vec<u8> {
        let mut data = Vec::new();
        // This keeps what was there before the error that there is no more now.
        let _ = (&self.client).read_to_end(&mut data);
        data
    }

    fn at(&mut self, limit: Duration) -> &mut Self {
        self.now += limit;
        self
    }
}

const MS: Duration = Duration::from_millis(1);

#[test]
fn it_does_not_matter_how_the_bytes_arrive() {
    let requests = [terminated(INFO), terminated(UNKNOWN), terminated(DESCRIBE)].concat();
    let expected = [reply(INFO), reply(UNKNOWN), reply(DESCRIBE)].concat();
    let check = |pieces: &[&[u8]]| {
        let mut pair = Pair::new();
        let mut received = Vec::new();
        for piece in pieces {
            pair.send(piece);
            assert!(matches!(pair.work(), Ok(Next::Readable(_))));
            received.extend(pair.received());
        }
        assert!(received == expected, "{}", pieces[0].len());
    };
    check(&[&requests]);
    check(&requests.chunks(1).collect::<Vec<_>>());
    for i in 1..requests.len() {
        let (first, second) = requests.split_at(i);
        check(&[first, second]);
    }
}

#[test]
fn the_next_request_has_to_wait_until_the_reply_is_taken() {
    let mut pair = Pair::new();
    pair.shrink_buffer();
    pair.send(&terminated(DESCRIBE).repeat(45));
    // The client takes nothing.
    assert_eq!(
        pair.work(),
        Ok(Next::Writable(pair.now + pair.shared.limits.reply))
    );
    // And then, all replies are there, one after the other.
    let mut received = Vec::new();
    while received.len() < 45 * reply(DESCRIBE).len() {
        let new = pair.received();
        assert!(!new.is_empty());
        received.extend(new);
        pair.work().unwrap();
    }
    assert!(received == reply(DESCRIBE).repeat(45));
}

/// Each call does a limited part, so that the other connections get their turn.
#[test]
fn one_step_is_one_request() {
    let mut pair = Pair::new();
    pair.send(&terminated(INFO).repeat(3));
    for _ in 0..3 {
        assert_eq!(pair.step(), Ok(Next::Now));
        assert_eq!(pair.received(), reply(INFO));
    }
    assert!(matches!(pair.step(), Ok(Next::Readable(_))));
}

#[test]
fn a_request_can_have_64_kib() {
    for (length, is_possible) in [(MESSAGE_SIZE - 1, true), (MESSAGE_SIZE, false)] {
        let mut pair = Pair::new();
        let mut request = INFO.as_bytes().to_vec();
        request.resize(length, b' ');
        pair.send(&request);
        assert_eq!(pair.work().is_ok(), is_possible, "{length}");
        if is_possible {
            pair.send(&[0]);
            assert!(pair.work().is_ok());
            assert_eq!(pair.received(), reply(INFO));
        }
    }
}

#[test]
fn a_client_that_only_receives_still_gets_its_replies() {
    let mut pair = Pair::new();
    pair.send(&terminated(INFO).repeat(2));
    pair.client.shutdown(std::net::Shutdown::Write).unwrap();
    assert_eq!(pair.work(), Err(Closed));
    assert_eq!(pair.received(), reply(INFO).repeat(2));

    // The end in a request, or of all.
    for data in [&INFO.as_bytes()[..5], b""] {
        let mut pair = Pair::new();
        pair.send(data);
        pair.client.shutdown(std::net::Shutdown::Both).unwrap();
        // The end is read separately.
        let result = pair.work().and_then(|_| pair.work());
        assert_eq!(result, Err(Closed));
    }
}

#[test]
fn a_request_has_to_be_complete_after_10_seconds() {
    let mut pair = Pair::new();
    let deadline = pair.now + 299_000 * MS + 10_000 * MS;
    pair.at(299_000 * MS).send(b"{");
    assert_eq!(pair.work(), Ok(Next::Readable(deadline)));
    // More bytes do not give it more time.
    pair.at(9_999 * MS).send(b" ");
    assert_eq!(pair.work(), Ok(Next::Readable(deadline)));
    pair.at(MS).send(b" ");
    assert_eq!(pair.work(), Err(Closed));

    // If this side is late, what was sent in time counts.
    let mut pair = Pair::new();
    pair.send(b"{");
    pair.work().unwrap();
    pair.send(&terminated(INFO)[1..]);
    assert!(pair.at(60_000 * MS).work().is_ok());
    assert_eq!(pair.received(), reply(INFO));
}

/// A client that sends single bytes does not wake up the thread for each of them.
#[test]
fn after_a_part_of_a_request_there_is_a_pause() {
    let mut pair = Pair::new();
    pair.send(b"{");
    assert_eq!(pair.step(), Ok(Next::At(pair.now + 10 * MS)));
    pair.send(b" ");
    assert_eq!(pair.at(10 * MS).step(), Ok(Next::At(pair.now + 10 * MS)));
    assert!(matches!(pair.at(10 * MS).step(), Ok(Next::Readable(_))));
    // The rest is answered at once.
    pair.send(&terminated(INFO)[1..]);
    assert_eq!(pair.step(), Ok(Next::Now));
    assert_eq!(pair.received(), reply(INFO));
}

#[test]
fn a_connection_without_requests_ends_after_5_minutes() {
    let mut pair = Pair::new();
    assert_eq!(pair.work(), Ok(Next::Readable(pair.now + 300_000 * MS)));
    pair.at(299_999 * MS).send(&terminated(INFO));
    // Each request begins it again.
    assert_eq!(pair.work(), Ok(Next::Readable(pair.now + 300_000 * MS)));
    assert!(pair.at(299_999 * MS).work().is_ok());
    assert_eq!(pair.at(MS).work(), Err(Closed));
}

#[test]
fn a_reply_has_to_be_taken_in_10_seconds() {
    let mut pair = Pair::new();
    // One reply does not fit.
    pair.shrink_buffer();
    pair.shared.answer = |_, _| Answer::Reply(vec![b'x'; MESSAGE_SIZE]);
    pair.send(&terminated(INFO));
    let deadline = pair.now + 10_000 * MS;
    assert_eq!(pair.work(), Ok(Next::Writable(deadline)));
    // A part of it does not give the client more time.
    let first = pair.received();
    assert_eq!(pair.at(9_999 * MS).work(), Ok(Next::Writable(deadline)));
    let second = pair.received();
    assert!(!first.is_empty() && !second.is_empty());
    assert_eq!(pair.at(MS).work(), Err(Closed));
}

/// The time for the rest of the next request does not begin while the client has to take a
/// reply.
#[test]
fn a_reply_does_not_shorten_the_time_for_the_next_request() {
    let mut pair = Pair::new();
    pair.shrink_buffer();
    let mut requests = terminated(DESCRIBE).repeat(45);
    requests.push(b'{');
    pair.send(&requests);
    assert!(matches!(pair.work(), Ok(Next::Writable(_))));
    pair.at(9_000 * MS);
    while pair.received().is_empty() || !matches!(pair.work(), Ok(Next::Readable(_))) {}
    assert_eq!(pair.work(), Ok(Next::Readable(pair.now + 10_000 * MS)));
}

#[test]
fn too_many_requests_are_delayed_but_not_refused() {
    let mut pair = Pair::new();
    pair.send(&terminated(UNKNOWN).repeat(120));
    // At once, and then 50 in each second.
    assert_eq!(pair.work(), Ok(Next::At(pair.now + 20 * MS)));
    assert_eq!(pair.received(), reply(UNKNOWN).repeat(50));
    assert_eq!(pair.work(), Ok(Next::At(pair.now + 20 * MS)));
    assert!(pair.received().is_empty());
    let start = pair.now;
    assert!(matches!(pair.work_later(), Ok(Next::Readable(_))));
    assert_eq!(pair.now, start + 70 * 20 * MS);
    assert_eq!(pair.received(), reply(UNKNOWN).repeat(70));

    // All connections together.
    let mut pair = Pair::new();
    pair.shared.rate = Rate::new(200, 10, pair.now);
    pair.send(&terminated(INFO).repeat(11));
    assert_eq!(pair.work(), Ok(Next::At(pair.now + 5 * MS)));
    assert_eq!(pair.received(), reply(INFO).repeat(10));
}

#[test]
fn a_rate_allows_a_burst_and_then_has_an_order() {
    let start = Instant::now();
    let mut rate = Rate::new(200, 200, start);
    let waits = (0..203).map(|_| rate.count(start).as_micros());
    let expected = [vec![0; 200], vec![5_000, 10_000, 15_000]].concat();
    assert_eq!(waits.collect::<Vec<_>>(), expected);
    // Nobody passes those that wait.
    assert_eq!(rate.count(start + 10 * MS), 10 * MS);
    // After a pause, not more than one burst.
    let later = start + 3_600_000 * MS;
    let waits = (0..201).filter(|_| rate.count(later).is_zero());
    assert_eq!(waits.count(), 200);
}

/// Every descriptor arrives at the thread that closes them, some of them with the connection.
#[test]
fn descriptors_are_closed_and_belong_to_one_request() {
    let file = fs::File::open("/dev/null").unwrap();
    let files = [file.as_raw_fd(); 5];
    let (info, save) = (terminated(INFO), terminated(UNKNOWN));
    /// What the client sends, and with how many descriptors.
    type Parts<'a> = &'a [(&'a [u8], usize)];
    let cases: [(&str, Parts, Option<Vec<u8>>, usize); 10] = [
        ("one", &[(&save, 1)], Some(reply(UNKNOWN)), 1),
        (
            "as many as possible",
            &[(&save, 4)],
            Some(reply(UNKNOWN)),
            4,
        ),
        // The copies, and the connection with the others.
        ("too many", &[(&save, 5)], None, 5),
        (
            "in parts",
            &[(&save[..1], 2), (&save[1..], 0)],
            Some(reply(UNKNOWN)),
            2,
        ),
        (
            "later than the request",
            &[(&save[..1], 0), (&save[1..], 1)],
            None,
            1,
        ),
        ("twice", &[(&save[..1], 1), (&save[1..], 1)], None, 2),
        ("standard interface", &[(&info, 1)], None, 1),
        ("wrong JSON", &[(b"{\0", 3)], None, 3),
        (
            "two requests at once",
            &[(&[&save[..], &save].concat(), 1)],
            None,
            1,
        ),
        (
            "again after the reply",
            &[(&save, 1), (&save, 2)],
            Some(reply(UNKNOWN).repeat(2)),
            3,
        ),
    ];
    for (name, parts, expected, count) in cases {
        let mut pair = Pair::new();
        let mut result = Ok(());
        for &(data, count) in parts {
            pair.send_with(data, &files[..count]);
            result = result.and(pair.work().map(|_| ()));
        }
        assert_eq!(result.is_ok(), expected.is_some(), "{name}");
        assert_eq!(pair.received(), expected.unwrap_or_default(), "{name}");
        assert_eq!(pair.close(), count, "{name}");
    }

    // The kernel can return both requests with the descriptors of the second one.
    let mut pair = Pair::new();
    pair.send(&save);
    pair.send_with(&save, &files[..1]);
    assert_eq!(pair.work(), Err(Closed));
    assert_eq!(pair.close(), 1);

    // The connection ends in the request, or the rest does not come.
    for is_late in [false, true] {
        let mut pair = Pair::new();
        pair.send_with(b"{", &files[..1]);
        pair.work().unwrap();
        if is_late {
            pair.at(10_000 * MS);
        } else {
            pair.client.shutdown(std::net::Shutdown::Both).unwrap();
        }
        assert_eq!(pair.work(), Err(Closed));
        assert_eq!(pair.close(), 1);
    }
}

#[test]
fn another_thread_closes_the_descriptors() {
    let mut pair = Pair::with(Closer::new().unwrap(), mpsc::channel().1);
    for _ in 0..40 {
        // Not a pipe, because reading that has no time limit.
        let (reader, writer) = UnixStream::pair().unwrap();
        reader.set_read_timeout(Some(TIMEOUT)).unwrap();
        pair.send_with(&terminated(UNKNOWN), &[writer.as_raw_fd(); 4]);
        drop(writer);
        // Otherwise there is no room for them.
        let start = Instant::now();
        while !pair.shared.closer.has_room(4) {
            assert!(start.elapsed() < TIMEOUT);
            thread::yield_now();
        }
        pair.work().unwrap();
        // The end only comes after all four are closed.
        assert_eq!(read(&reader, &mut [0]).unwrap(), 0);
    }
}

#[test]
fn only_the_user_and_root_may_connect() {
    let users = |this, other| Users { this, other };
    for (user, users, is_allowed) in [
        (1000, users(1000, None), true),
        (0, users(1000, None), true),
        (0, users(0, None), true),
        (1001, users(1000, None), false),
        (1000, users(0, None), false),
        (1001, users(1000, Some(1001)), true),
        (1000, users(1000, Some(1001)), true),
        (0, users(1000, Some(1001)), true),
        (1002, users(1000, Some(1001)), false),
        (1000, users(1000, Some(0)), true),
        (1001, users(1000, Some(0)), false),
    ] {
        assert_eq!(users.has(user), is_allowed, "{user} {users:?}");
    }
    let (one, _other) = UnixStream::pair().unwrap();
    // SAFETY: the call has no memory operand.
    let user = unsafe { libc::geteuid() };
    assert_eq!(peer(&one.into()).unwrap(), user);
}

/// A server on a thread, and the file of its socket. The file is not created like the one of the
/// product, because that changes the umask of all tests.
struct Running {
    path: PathBuf,
    /// Dropped before the directory is removed.
    server: Option<Server>,
    failure: Receiver<()>,
    _directory: Directory,
}

impl Running {
    fn new(user_offset: u32, limits: Limits, answer: fn(&[u8], usize) -> Answer) -> Self {
        let operator = Fake::new(|| panic!("nobody asks"));
        Self::with_operator(user_offset, limits, answer, operator)
    }

    fn with_operator(
        user_offset: u32,
        limits: Limits,
        answer: fn(&[u8], usize) -> Answer,
        operator: impl Operator + Send + Sync + 'static,
    ) -> Self {
        let closer = Closer::new().unwrap();
        Self::with_closer(user_offset, limits, answer, operator, closer)
    }

    fn with_closer(
        user_offset: u32,
        limits: Limits,
        answer: fn(&[u8], usize) -> Answer,
        operator: impl Operator + Send + Sync + 'static,
        closer: Closer,
    ) -> Self {
        Self::with_all(user_offset, limits, answer, Arc::new(operator), closer)
    }

    /// The test also uses the VM.
    fn with_shared(operator: Arc<dyn Operator + Send + Sync>) -> Self {
        Self::with_all(0, Limits::DEFAULT, answer, operator, Closer::new().unwrap())
    }

    fn with_all(
        user_offset: u32,
        limits: Limits,
        answer: fn(&[u8], usize) -> Answer,
        operator: Arc<dyn Operator + Send + Sync>,
        closer: Closer,
    ) -> Self {
        let directory = Directory::for_sockets();
        let path = directory.0.join("api");
        let listener = UnixListener::bind(&path).unwrap();
        // SAFETY: the call has no memory operand.
        let this = unsafe { libc::geteuid() } + user_offset;
        let users = Users { this, other: None };
        let (sender, failure) = mpsc::channel();
        let on_failure = move || sender.send(()).unwrap();
        let server = Server::start_with(
            listener, users, limits, answer, operator, closer, on_failure,
        )
        .unwrap();
        Self {
            path,
            server: Some(server),
            failure,
            _directory: directory,
        }
    }

    fn connect(&self) -> UnixStream {
        let client = UnixStream::connect(&self.path).unwrap();
        client.set_read_timeout(Some(TIMEOUT)).unwrap();
        client.set_write_timeout(Some(TIMEOUT)).unwrap();
        client
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.server = None;
    }
}

/// Receives something. With a time limit, a pause of the whole process ends the call with an error,
/// also without any handler of a signal.
fn read(mut socket: &UnixStream, buffer: &mut [u8]) -> io::Result<usize> {
    loop {
        match socket.read(buffer) {
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

/// Sends a request and receives the reply. An error or `None` means that the connection was
/// closed.
fn call(client: &mut UnixStream, request: &str) -> io::Result<Option<Vec<u8>>> {
    client.write_all(&terminated(request))?;
    receive_reply(client)
}

/// The next reply. `None` if the connection was closed.
fn receive_reply(client: &mut UnixStream) -> io::Result<Option<Vec<u8>>> {
    let mut reply = Vec::new();
    let mut byte = [0];
    while reply.last() != Some(&0) {
        if read(client, &mut byte)? == 0 {
            return Ok(None);
        }
        reply.push(byte[0]);
    }
    Ok(Some(reply))
}

fn is_closed(client: &mut UnixStream) -> bool {
    match read(client, &mut [0]) {
        Ok(length) => length == 0,
        Err(e) => e.kind() == ErrorKind::ConnectionReset,
    }
}

#[test]
fn another_user_gets_no_reply() {
    // SAFETY: the call has no memory operand.
    if unsafe { libc::geteuid() } == 0 {
        println!("NOT TESTED, because root is always allowed");
    } else {
        let server = Running::new(1, Limits::DEFAULT, answer);
        assert!(is_closed(&mut server.connect()));
    }
    let server = Running::new(0, Limits::DEFAULT, answer);
    assert_eq!(
        call(&mut server.connect(), INFO).unwrap(),
        Some(reply(INFO))
    );
}

#[test]
fn a_connection_that_is_too_many_is_closed() {
    let server = Running::new(0, Limits::DEFAULT, answer);
    let mut clients: Vec<_> = (0..MAX_CONNECTIONS).map(|_| server.connect()).collect();
    for client in &mut clients {
        assert_eq!(call(client, INFO).unwrap(), Some(reply(INFO)));
    }
    assert!(is_closed(&mut server.connect()));
    // The others still work, and one that ends makes room.
    for client in &mut clients {
        assert_eq!(call(client, INFO).unwrap(), Some(reply(INFO)));
    }
    clients.pop();
    let start = Instant::now();
    while !matches!(call(&mut server.connect(), INFO), Ok(Some(_))) {
        assert!(start.elapsed() < TIMEOUT);
    }
}

/// Also if they never send a request.
#[test]
fn new_connections_are_delayed_like_requests() {
    // SAFETY: the call has no memory operand.
    if unsafe { libc::geteuid() } == 0 {
        println!("NOT TESTED, because root is always allowed");
        return;
    }
    let limits = Limits {
        all_requests: 1,
        ..Limits::DEFAULT
    };
    let start = Instant::now();
    // Each connection is accepted and closed at once.
    let server = Running::new(1, limits, answer);
    let mut clients: Vec<_> = (0..4).map(|_| server.connect()).collect();
    for client in &mut clients {
        assert!(is_closed(client));
    }
    // The first two do not wait.
    assert!(start.elapsed() >= Duration::from_secs(2));
}

/// Otherwise all of them would have to be accepted before the next client, even if they are gone.
#[test]
fn few_connections_can_wait() {
    let limits = Limits {
        // At most one in a second is accepted.
        all_requests: 1,
        ..Limits::DEFAULT
    };
    let server = Running::new(0, limits, answer);
    // SAFETY: all fields can be zero.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let path = server.path.as_os_str().as_encoded_bytes();
    for (to, from) in address.sun_path.iter_mut().zip(path) {
        *to = *from as libc::c_char;
    }
    let connect = || {
        let kind = libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
        // SAFETY: the call has no memory operand.
        let socket = unsafe { libc::socket(libc::AF_UNIX, kind, 0) };
        assert!(socket >= 0);
        // SAFETY: `socket` was just created and has no other owner.
        let socket = unsafe { OwnedFd::from_raw_fd(socket) };
        let size = size_of_val(&address) as libc::socklen_t;
        // SAFETY: the address is valid for its size.
        match unsafe { libc::connect(socket.as_raw_fd(), (&raw const address).cast(), size) } {
            0 => Ok(socket),
            _ => Err(io::Error::last_os_error()),
        }
    };
    let mut clients = Vec::new();
    let error = loop {
        match connect() {
            Ok(client) => clients.push(client),
            Err(e) => break e,
        }
        assert!(clients.len() < 100);
    };
    assert_eq!(error.kind(), ErrorKind::WouldBlock);
    assert!(clients.len() >= 16, "{}", clients.len());
}

/// Whoever can connect may put another file there at once, and that one is not removed.
#[test]
fn the_file_is_known_before_anybody_can_connect() {
    let directory = Directory::for_sockets();
    let path = directory.0.join("api");
    let (_socket, file) = socket::bind(&path).unwrap();
    let error = UnixStream::connect(&path).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::ConnectionRefused);
    let new = directory.0.join("new");
    fs::write(&new, "data").unwrap();
    fs::rename(&new, &path).unwrap();
    file.remove();
    assert_eq!(fs::read(&path).unwrap(), b"data");
}

#[test]
fn a_path_that_the_kernel_would_read_differently_is_refused() {
    for path in ["", "\0api", "/tmp/a\0b", &"s".repeat(108)] {
        let error = socket::bind(path.as_ref()).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidInput, "{path:?}");
    }
}

/// Otherwise the thread would use the CPU until another one has answered.
#[test]
fn a_connection_that_waits_for_the_vm_does_not_wake_the_thread() {
    let now = Instant::now();
    let later = now + Duration::from_secs(1);
    assert_eq!(Next::Answered.deadline(now), None);
    assert_eq!(Next::Event.deadline(now), None);
    assert_eq!(Next::Now.deadline(now), Some(now));
    for next in [
        Next::Readable(later),
        Next::Writable(later),
        Next::At(later),
    ] {
        assert_eq!(next.deadline(now), Some(later));
    }
}

/// Otherwise the thread would use the CPU until the time has come.
#[test]
fn a_wait_is_not_shorter_than_it_has_to_be() {
    for (nanoseconds, expected) in [
        (0, 0),
        (1, 1),
        (999_999, 1),
        (1_000_000, 1),
        (1_000_001, 2),
        (2_147_483_646_000_001, libc::c_int::MAX),
        (u64::MAX, libc::c_int::MAX),
    ] {
        let timeout = Some(Duration::from_nanos(nanoseconds));
        assert_eq!(milliseconds(timeout), expected, "{nanoseconds}");
    }
    assert_eq!(milliseconds(None), -1);
}

/// The connection and the socket are closed, and the process learns it.
#[test]
fn a_panic_only_ends_the_api() {
    let server = Running::new(0, Limits::DEFAULT, |_, _| panic!("as the test wants"));
    let mut client = server.connect();
    let mut other = server.connect();
    assert!(!matches!(call(&mut client, INFO), Ok(Some(_))));
    assert!(is_closed(&mut other));
    server.failure.recv_timeout(TIMEOUT).unwrap();
    let error = UnixStream::connect(&server.path).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::ConnectionRefused);
}

#[test]
fn the_end_of_the_server_closes_all() {
    let mut server = Running::new(0, Limits::DEFAULT, answer);
    let mut client = server.connect();
    assert_eq!(call(&mut client, INFO).unwrap(), Some(reply(INFO)));
    server.server = None;
    assert!(is_closed(&mut client));
    // Without a call of `on_failure`.
    assert!(server.failure.recv_timeout(TIMEOUT).is_err());
}

#[test]
fn the_thread_can_only_make_the_calls_of_a_server() {
    let (listener, epoll, wake) = (7, 9, 11);
    let allowed: Allowed = allowed(&listener, &epoll, &wake);
    let [socket, peer] = [libc::SOL_SOCKET as u64, libc::SO_PEERCRED as u64];
    let [receive, send] = [RECEIVE_FLAGS as u64, SEND_FLAGS as u64];
    let (peek, in_line) = (PEEK_FLAGS as u64, libc::SO_OOBINLINE as u64);
    let [closed, waits_not] = [libc::SOCK_CLOEXEC as u64, libc::SOCK_NONBLOCK as u64];
    let both = closed | waits_not;
    let upper = 1 << 32;
    for (call, arguments, expected) in [
        (libc::SYS_accept4, [7, 0, 0, both, 0], true),
        (libc::SYS_accept4, [8, 0, 0, both, 0], false),
        // Another program could inherit the connection, or a client could stop the thread.
        (libc::SYS_accept4, [7, 0, 0, waits_not, 0], false),
        (libc::SYS_accept4, [7, 0, 0, closed, 0], false),
        (libc::SYS_epoll_wait, [9, 1, 1, 0, 0], true),
        (libc::SYS_epoll_wait, [7, 1, 1, 0, 0], false),
        (libc::SYS_epoll_ctl, [9, 1, 1, 0, 0], true),
        (libc::SYS_epoll_ctl, [8, 1, 1, 0, 0], false),
        (libc::SYS_getsockopt, [3, socket, peer, 0, 0], true),
        (libc::SYS_getsockopt, [3, socket, peer + 1, 0, 0], false),
        (libc::SYS_getsockopt, [3, socket + 1, peer, 0, 0], false),
        (libc::SYS_recvmsg, [3, 1, receive, 0, 0], true),
        (libc::SYS_recvmsg, [3, 1, peek, 0, 0], true),
        (libc::SYS_recvmsg, [3, 1, 0, 0, 0], false),
        (
            libc::SYS_shutdown,
            [3, libc::SHUT_RDWR as u64, 0, 0, 0],
            true,
        ),
        // The client could still send something.
        (
            libc::SYS_shutdown,
            [3, libc::SHUT_WR as u64, 0, 0, 0],
            false,
        ),
        (libc::SYS_setsockopt, [3, socket, in_line, 0, 0], true),
        (libc::SYS_setsockopt, [3, socket + 1, in_line, 0, 0], false),
        (
            libc::SYS_recvmsg,
            [3, 1, libc::MSG_DONTWAIT as u64, 0, 0],
            false,
        ),
        (libc::SYS_sendto, [3, 1, 1, send, 0], true),
        (libc::SYS_sendto, [3, 1, 1, 0, 0], false),
        (libc::SYS_sendto, [3, 1, 1, send, 1], false),
        (libc::SYS_sendto, [3, 1, 1, send, upper], false),
        (libc::SYS_read, [11, 1, 8, 0, 0], true),
        (libc::SYS_read, [11, 1, 9, 0, 0], false),
        (libc::SYS_read, [3, 1, 8, 0, 0], false),
        // This could give away descriptors.
        (libc::SYS_sendmsg, [3, 1, send, 0, 0], false),
        (libc::SYS_sendmmsg, [3, 1, 1, send, 0], false),
        (libc::SYS_socket, [1, 1, 0, 0, 0], false),
        (libc::SYS_connect, [3, 1, 1, 0, 0], false),
        (libc::SYS_ioctl, [3, 0, 0, 0, 0], false),
        (libc::SYS_setsockopt, [3, socket, peer, 0, 0], false),
    ] {
        assert_eq!(
            allowed.permits(call, arguments),
            expected,
            "{call} {arguments:?}"
        );
    }
}
