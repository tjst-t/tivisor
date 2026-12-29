//! `OpenConsole`, with a serial port that only the test uses.

use super::events::SUBSCRIBE;
use super::vm::{VM, asked, check, decide, fields, read as read_reply, running, status, text};
use super::*;
use crate::api::connection::COLLECT;
use crate::api::console::{AFTER_LOSS, Grant, INPUT, KEPT, PART, Read as Output, TAKEN_OVER};
use crate::api::console::{Holds, Unavailable, missing};
use crate::api::control::Reply;
use crate::api::request::{Asked, Question};
use crate::api::server::MAX_LASTING;
use crate::api::{Console, Vm};
use crate::serial::{SerialInput, TestEnd};
use crate::virtio::Signal;
use crate::virtio::tests::OnDrop;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const OPEN: &str = r#"{"method":"io.github.tjst-t.tivisor.vm0.OpenConsole","upgrade":true}"#;

fn open(parameters: &str) -> String {
    OPEN.replace('}', &format!(",\"parameters\":{parameters}}}"))
}

fn take_over() -> String {
    open(r#"{"take_over":true}"#)
}

/// Bytes in which each position can be recognized.
fn pattern(range: std::ops::Range<usize>) -> Vec<u8> {
    range.map(|i| (i % 251 + i / 251 % 7) as u8).collect()
}

fn unconnected() -> Console {
    Console::new(SerialInput::new())
}

/// Everything that the client can get now.
fn read_all(grant: &mut Grant) -> Vec<u8> {
    let mut all = Vec::new();
    let mut part = Vec::new();
    while grant.read(&mut part) == Output::Data {
        all.append(&mut part);
    }
    all
}

#[test]
fn a_new_client_gets_as_much_of_the_last_output_as_it_wants() {
    for total in [0, 1, 100, KEPT - 1, KEPT, KEPT + 1, 3 * KEPT + 17] {
        for piece in [1, 7, 4096, KEPT, KEPT + 5] {
            let console = unconnected();
            let output = pattern(0..total);
            output.chunks(piece).for_each(|p| console.add_output(p));
            for recent in [0, 1, 99, PART, PART + 1, KEPT - 1, KEPT] {
                let mut grant = console.grant(true, recent as u64).unwrap();
                let start = total - recent.min(total);
                let expected = &output[start..];
                assert!(read_all(&mut grant) == expected, "{total} {piece} {recent}");
                // And then what follows.
                assert_eq!(read_all(&mut grant), b"");
            }
        }
    }
}

#[test]
fn a_client_gets_all_output_once_unless_it_is_too_slow() {
    let console = unconnected();
    let mut grant = console.grant(false, 0).unwrap();
    let output = pattern(0..10 * KEPT);
    let mut received = Vec::new();
    // It never has more to read than what is kept.
    for piece in output.chunks(KEPT) {
        console.add_output(piece);
        received.extend(read_all(&mut grant));
    }
    assert!(received == output);

    for lost in [1, 5000, 10 * KEPT] {
        let output = pattern(0..KEPT + lost);
        output.chunks(4096).for_each(|p| console.add_output(p));
        let (missed, rest) = output.split_at(output.len() - AFTER_LOSS);
        let expected = [missing(missed.len() as u64).as_bytes(), rest].concat();
        assert!(read_all(&mut grant) == expected, "{lost}");
        console.add_output(b"more");
        assert_eq!(read_all(&mut grant), b"more");
    }
}

/// A part of the output for a client is never much more than this, also with the text about what is
/// missing.
#[test]
fn a_client_takes_a_limited_part() {
    let console = unconnected();
    let mut grant = console.grant(false, 0).unwrap();
    console.add_output(&vec![0; 2 * KEPT]);
    let mut part = Vec::new();
    grant.read(&mut part);
    let text = missing((2 * KEPT - AFTER_LOSS) as u64);
    assert_eq!(part.len(), PART + text.len());
}

/// Whoever serves the clients. It looks whether there was a signal.
fn has_signal(signal: &Signal) -> bool {
    let mut count = [0; 8];
    // SAFETY: the buffer is valid for its size.
    let length = unsafe {
        let file = signal.as_fd().as_raw_fd();
        libc::read(file, count.as_mut_ptr().cast(), count.len())
    };
    length == 8
}

/// Each signal is a system call of a vCPU, so there must not be one for each byte.
#[test]
fn only_a_client_that_waits_costs_a_signal() {
    let console = unconnected();
    let signal = Signal::new().unwrap();
    let _running = console.start(signal.clone()).unwrap();
    console.add_output(b"nobody");
    assert!(!has_signal(&signal));
    let mut grant = console.grant(false, 0).unwrap();
    console.add_output(b"has not looked yet");
    assert!(!has_signal(&signal));
    let mut part = Vec::new();
    assert_eq!(grant.read(&mut part), Output::Data);
    console.add_output(b"may look again");
    assert!(!has_signal(&signal));
    part.clear();
    assert_eq!(grant.read(&mut part), Output::Data);
    assert_eq!(grant.read(&mut Vec::new()), Output::Nothing);
    console.add_output(b"first");
    assert!(has_signal(&signal));
    console.add_output(b"second");
    assert!(!has_signal(&signal));
    console.end();
    assert!(has_signal(&signal));
}

#[test]
fn nothing_follows_the_end() {
    let console = unconnected();
    let mut grant = console.grant(false, 0).unwrap();
    console.add_output(b"last");
    assert!(!grant.is_over());
    console.end();
    console.add_output(b"too late");
    assert!(grant.is_over());
    let mut part = Vec::new();
    assert_eq!(grant.read(&mut part), Output::Data);
    assert_eq!(part, b"last");
    part.clear();
    assert_eq!(grant.read(&mut part), Output::End);
    // Also for one that comes later.
    let mut late = console.grant(true, 2).unwrap();
    assert_eq!(late.read(&mut part), Output::Data);
    assert_eq!(part, b"st");
    assert_eq!(late.read(&mut Vec::new()), Output::End);
}

#[test]
fn only_the_last_client_has_the_console() {
    let console = unconnected();
    let first = console.grant(false, 0).unwrap();
    assert_eq!(first.holds(), Holds::Yes);
    let refused = console.grant(false, 0).map(|_| ());
    assert_eq!(refused, Err(Unavailable::InUse));
    assert_eq!(first.send(b"of the first"), 12);
    let second = console.grant(true, 0).unwrap();
    assert_eq!(first.holds(), Holds::TakenOver);
    assert_eq!(second.holds(), Holds::Yes);
    // Its input is gone, and more of it is not taken.
    assert_eq!(second.room(), INPUT);
    assert_eq!(first.send(b"more"), 0);
    assert_eq!(second.room(), INPUT);
    // The end of the old one does not matter any more.
    second.send(b"of the second");
    drop(first);
    assert_eq!(second.room(), INPUT - 13);
    assert_eq!(console.check(false), Err(Unavailable::InUse));
    drop(second);
    assert_eq!(console.check(false), Ok(()));
    assert_eq!(console.grant(false, 0).unwrap().room(), INPUT);
}

#[test]
fn the_input_waits_until_the_guest_reads_it() {
    let (input, guest) = TestEnd::connected(3);
    let console = Console::new(input.clone());
    let signal = Signal::new().unwrap();
    let _running = console.start(signal.clone()).unwrap();
    let grant = console.grant(false, 0).unwrap();
    let data = pattern(0..3 * INPUT);
    let mut sent = grant.send(&data);
    guest.wait_for(3);
    // Until there is no room. However much a client sends, this is all that is kept.
    loop {
        let count = grant.send(&data[sent..]);
        sent += count;
        if grant.room() == 0 {
            break;
        }
        thread::yield_now();
    }
    let start = Instant::now();
    while sent < INPUT + 3 {
        assert!(start.elapsed() < TIMEOUT);
        sent += grant.send(&data[sent..]);
        thread::yield_now();
    }
    assert_eq!(sent, INPUT + 3);
    assert_eq!(grant.room(), 0);
    has_signal(&signal);
    // Not for each byte that the guest reads.
    guest.take_more(&input, 100);
    guest.wait_for(103);
    assert!(!has_signal(&signal));
    guest.take_more(&input, INPUT);
    while !has_signal(&signal) {
        assert!(start.elapsed() < TIMEOUT);
        thread::sleep(MS);
    }
    while sent < data.len() {
        assert!(start.elapsed() < TIMEOUT);
        guest.take_more(&input, INPUT);
        sent += grant.send(&data[sent..]);
        thread::yield_now();
    }
    assert!(guest.wait_for(data.len()) == data);
}

/// The thread `console` has passed on a piece, but a new client has the console before it says so.
#[test]
fn the_input_of_a_new_client_stays_when_the_guest_has_got_that_of_the_old_one() {
    let console = unconnected();
    let old = console.grant(false, 0).unwrap();
    assert_eq!(old.send(b"old"), 3);
    let (client, piece, length) = console.next_piece().unwrap();
    assert_eq!(piece[..length], *b"old");
    let new = console.grant(true, 0).unwrap();
    assert_eq!(new.send(b"new one"), 7);
    console.remove(client, length);
    let (client, piece, length) = console.next_piece().unwrap();
    assert_eq!(piece[..length], *b"new one");
    console.remove(client, 4);
    let (_, piece, length) = console.next_piece().unwrap();
    assert_eq!(piece[..length], *b"one");
}

/// A guest that begins to read later must not get old commands.
#[test]
fn the_input_of_a_client_that_is_gone_is_dropped() {
    for takes_over in [false, true] {
        let (input, guest) = TestEnd::connected(0);
        let console = Console::new(input.clone());
        let _running = console.start(Signal::new().unwrap()).unwrap();
        let first = console.grant(false, 0).unwrap();
        first.send(&[b'a'; 1000]);
        // The thread may already have a copy of a piece.
        thread::sleep(20 * MS);
        let second = match takes_over {
            true => {
                let second = console.grant(true, 0).unwrap();
                drop(first);
                second
            }
            false => {
                drop(first);
                console.grant(false, 0).unwrap()
            }
        };
        let expected = [b'b'; 1000];
        second.send(&expected);
        guest.take_more(&input, 10_000);
        let start = Instant::now();
        loop {
            let received = guest.wait_for(1000);
            let rest = received.iter().position(|b| *b == b'b').unwrap_or(0);
            assert!(rest <= 16, "{rest}");
            if received.len() - rest == 1000 {
                assert!(received[rest..] == expected);
                break;
            }
            assert!(start.elapsed() < TIMEOUT);
            thread::sleep(MS);
        }
    }
}

/// Also if nobody comes after it.
#[test]
fn the_input_of_the_last_client_is_dropped() {
    let (input, guest) = TestEnd::connected(0);
    let console = Console::new(input.clone());
    let _running = console.start(Signal::new().unwrap()).unwrap();
    let client = console.grant(false, 0).unwrap();
    assert_eq!(client.send(&[b'a'; 1000]), 1000);
    // The thread may already have a copy of a piece.
    thread::sleep(20 * MS);
    drop(client);
    guest.take_more(&input, 10_000);
    // Long enough for all of it.
    thread::sleep(200 * MS);
    let received = guest.wait_for(0).len();
    assert!(received <= 16, "{received}");
}

/// The guest writes just when the server has found nothing. Without a signal, the output would stop
/// until the guest writes more.
#[test]
fn no_signal_is_lost_when_output_comes_while_the_server_looks() {
    const ROUNDS: usize = 100_000;
    let console = unconnected();
    let signal = Signal::new().unwrap();
    let _running = console.start(signal.clone()).unwrap();
    let mut grant = console.grant(false, 0).unwrap();
    let (added, taken) = (&AtomicUsize::new(0), &AtomicUsize::new(0));
    let pause = |count: usize| (0..count % 64).for_each(|_| std::hint::spin_loop());
    let has_ended = &AtomicBool::new(false);
    thread::scope(|scope| {
        // The other thread has to end after a failure too.
        let _end = OnDrop(|| has_ended.store(true, Ordering::Relaxed));
        let writer = scope.spawn(|| {
            for round in 0..ROUNDS {
                let mut tries = 0;
                while taken.load(Ordering::Acquire) < round {
                    if has_ended.load(Ordering::Relaxed) {
                        return;
                    }
                    tries += 1;
                    match tries < 1000 {
                        true => std::hint::spin_loop(),
                        false => thread::yield_now(),
                    }
                }
                pause(round);
                console.add_output(b"a");
                added.store(round + 1, Ordering::Release);
            }
        });
        let mut part = Vec::new();
        for round in 0..ROUNDS {
            pause(round / 64);
            while grant.read(&mut part) == Output::Nothing {
                loop {
                    let has_ended = writer.is_finished();
                    // Whoever has added it has also sent the signal before this is true.
                    let was_added = added.load(Ordering::Acquire) > round;
                    if waits_for(&signal, 100 * MS) {
                        break;
                    }
                    assert!(!was_added, "in round {round}");
                    assert!(!has_ended, "the writer has failed in round {round}");
                }
            }
            assert_eq!(part, b"a");
            part.clear();
            taken.store(round + 1, Ordering::Release);
        }
    });
}

/// Whether there is a signal during this time. Takes it.
fn waits_for(signal: &Signal, time: Duration) -> bool {
    let mut file = libc::pollfd {
        fd: signal.as_fd().as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: the pointer is valid for one entry.
    unsafe { libc::poll(&mut file, 1, time.as_millis() as libc::c_int) };
    has_signal(signal)
}

#[test]
fn a_request_for_the_console_is_checked() {
    let ask = |request: &str| answer(request.as_bytes(), 0);
    let question = |recent_bytes, take_over| {
        asked(Question::OpenConsole {
            recent_bytes,
            take_over,
        })
    };
    assert_eq!(ask(OPEN), Answer::Ask(question(0, false)));
    let request = open(r#"{"recent_bytes":65536,"take_over":true,"instance":"0f"}"#);
    let expected = Asked {
        instance: Some("0f".into()),
        ..question(65536, true)
    };
    assert_eq!(ask(&request), Answer::Ask(expected));
    let nulls = open(r#"{"recent_bytes":null,"take_over":null,"instance":null}"#);
    assert_eq!(ask(&nulls), Answer::Ask(question(0, false)));

    let error = |request: &str| match ask(request) {
        Answer::Reply(reply) => parse(&reply),
        answer => panic!("{request}: {answer:?}"),
    };
    let own = |name: &str| Some(format!("org.varlink.service.{name}"));
    for upgrade in ["", r#","upgrade":false"#, r#","more":true"#] {
        let request = OPEN.replace(r#","upgrade":true"#, upgrade);
        assert_eq!(error(&request), (own("ExpectedUpgrade"), vec![]));
        let oneway = request.replacen('{', r#"{"oneway":true,"#, 1);
        assert_eq!(ask(&oneway), Answer::Nothing);
    }
    for (parameters, name) in [
        (r#"{"recent_bytes":65537}"#, "recent_bytes"),
        (r#"{"recent_bytes":-1}"#, "recent_bytes"),
        (r#"{"recent_bytes":"1"}"#, "recent_bytes"),
        (r#"{"take_over":1}"#, "take_over"),
        (r#"{"instance":1}"#, "instance"),
        // To repeat it means something else.
        (r#"{"request_id":"a"}"#, "request_id"),
    ] {
        let expected = vec![("parameter".into(), text(name))];
        assert_eq!(
            error(&open(parameters)),
            (own("InvalidParameter"), expected)
        );
    }
    // Nobody knows what follows on the connection.
    for flag in [r#""more":true,"#, r#""oneway":true,"#] {
        let request = OPEN.replacen('{', &format!("{{{flag}"), 1);
        assert_eq!(ask(&request), Answer::Close, "{request}");
    }
}

/// In the order of 6.4.
#[test]
fn a_client_is_refused_for_the_first_reason() {
    for (instance, is_used, takes_over, has_room, descriptors, expected) in [
        (None, false, false, true, 0, None),
        (Some("00ff"), true, true, true, 0, None),
        (Some("00fe"), true, false, false, 1, Some("OtherInstance")),
        (None, true, false, false, 1, Some("ConsoleInUse")),
        (None, true, true, false, 1, Some("TooManyConnections")),
        (None, false, false, true, 1, Some("DescriptorRejected")),
    ] {
        let fake = Fake::new(|| status(Vm::Created(running())));
        let console = fake.console.clone();
        let user = is_used.then(|| console.grant(false, 0).unwrap());
        let asked = Asked {
            instance: instance.map(str::to_owned),
            has_room,
            descriptors,
            ..asked(Question::OpenConsole {
                recent_bytes: 0,
                take_over: takes_over,
            })
        };
        let reply = decide(fake, &asked);
        match (reply, expected) {
            (Reply::Console(reply, grant), None) => {
                let (error, parameters) = read_reply(&reply);
                assert_eq!(error, None);
                check("(summary: Summary, instance: string)", Some(&parameters));
                assert_eq!(grant.holds(), Holds::Yes);
            }
            (Reply::Send(reply), Some(expected)) => {
                let (error, parameters) = read_reply(&reply);
                assert_eq!(error, Some(format!("{VM}.{expected}")));
                check(fields("error", expected), Some(&parameters));
                // The other client still has it.
                assert!(user.is_none_or(|user| user.holds() == Holds::Yes));
            }
            _ => panic!("{asked:?}"),
        }
    }
}

/// A connection with the console. The reply was taken.
fn connected(console: &Console) -> Pair {
    let mut pair = Pair::new();
    let grant = console.grant(true, 0).unwrap();
    pair.connection.open_console(b"reply\0".to_vec(), grant);
    pair.work_on_console().unwrap();
    assert_eq!(pair.received(), b"reply\0");
    pair
}

const WAITS: Next = Next::Console {
    reads: true,
    writes: false,
    until: None,
};

impl Pair {
    /// Does everything that is possible without waiting for more output.
    fn work_on_console(&mut self) -> Result<Next, Closed> {
        loop {
            match self.step()? {
                Next::Console {
                    until: Some(time), ..
                } if time <= self.now => {}
                next => return Ok(next),
            }
        }
    }
}

#[test]
fn single_bytes_are_sent_together_but_the_first_one_at_once() {
    let console = unconnected();
    let mut pair = connected(&console);
    assert_eq!(pair.work_on_console(), Ok(WAITS));
    // There is no limit for the time.
    assert_eq!(pair.at(3_600_000 * MS).work_on_console(), Ok(WAITS));
    console.add_output(b"a");
    let collects = Next::Console {
        reads: true,
        writes: false,
        until: Some(pair.now + COLLECT),
    };
    assert_eq!(pair.work_on_console(), Ok(collects));
    assert_eq!(pair.received(), b"a");
    for byte in b"bcd" {
        console.add_output(&[*byte]);
        assert_eq!(pair.work_on_console(), Ok(collects));
        assert_eq!(pair.received(), b"");
    }
    pair.at(COLLECT).work_on_console().unwrap();
    assert_eq!(pair.received(), b"bcd");
    assert_eq!(pair.at(COLLECT).work_on_console(), Ok(WAITS));
    assert_eq!(pair.received(), b"");
}

/// It only waits for room, and has what is left when it reads again.
#[test]
fn a_client_that_reads_nothing_costs_no_memory_and_no_time() {
    let console = unconnected();
    let mut pair = connected(&console);
    pair.shrink_buffer();
    let output = pattern(0..5 * KEPT);
    for piece in output.chunks(1000) {
        console.add_output(piece);
        pair.at(COLLECT).work_on_console().unwrap();
    }
    let blocked = Next::Console {
        reads: true,
        writes: true,
        until: None,
    };
    // Also a day later.
    assert_eq!(pair.at(86_400_000 * MS).work_on_console(), Ok(blocked));
    let mut received = Vec::new();
    loop {
        let new = pair.received();
        if new.is_empty() && pair.at(COLLECT).work_on_console() == Ok(WAITS) {
            break;
        }
        received.extend(new);
        pair.at(COLLECT).work_on_console().unwrap();
    }
    // The first part, what is missing, and the last part.
    let marker = b"\x18\r\n[tivisor: ";
    let first = received
        .windows(marker.len())
        .position(|w| w == marker)
        .unwrap();
    assert!(received[..first] == output[..first]);
    let rest = &received[received.len() - AFTER_LOSS..];
    assert!(rest == &output[output.len() - AFTER_LOSS..]);
    let lost = output.len() - AFTER_LOSS - first;
    assert_eq!(
        received.len(),
        first + missing(lost as u64).len() + AFTER_LOSS
    );
    assert!(received[first..].starts_with(missing(lost as u64).as_bytes()));
}

/// The client may send input together with its request, as much as a request can have.
#[test]
fn what_follows_the_request_is_input() {
    let (input, guest) = TestEnd::connected(0);
    let console = Console::new(input.clone());
    let signal = Signal::new().unwrap();
    let _running = console.start(signal.clone()).unwrap();
    let mut pair = Pair::new();
    let data = pattern(0..3 * INPUT);
    pair.send(&[&terminated(OPEN)[..], &data].concat());
    pair.shared.answer = |_, _| {
        Answer::Ask(asked(Question::OpenConsole {
            recent_bytes: 0,
            take_over: false,
        }))
    };
    assert_eq!(pair.work(), Ok(Next::Answered));
    let grant = console.grant(false, 0).unwrap();
    pair.connection.open_console(b"reply\0".to_vec(), grant);
    let full = Next::Console {
        reads: false,
        writes: false,
        until: None,
    };
    assert_eq!(pair.work_on_console(), Ok(full));
    // And later input, which has to wait.
    pair.send(b"later");
    assert_eq!(pair.work_on_console(), Ok(full));
    let start = Instant::now();
    guest.take_more(&input, usize::MAX / 2);
    // Without the signal, nobody would continue.
    while pair.work_on_console() != Ok(WAITS) {
        while !has_signal(&signal) {
            assert!(start.elapsed() < TIMEOUT);
            thread::sleep(MS);
        }
    }
    let expected = [&data[..], b"later"].concat();
    assert!(guest.wait_for(expected.len()) == expected);
}

/// The thread would otherwise use the CPU, because there is always something to read.
#[test]
fn a_client_whose_input_is_full_is_not_read() {
    let console = unconnected();
    let mut pair = connected(&console);
    pair.send(&pattern(0..2 * INPUT));
    let full = Next::Console {
        reads: false,
        writes: false,
        until: None,
    };
    for taken in [INPUT, INPUT] {
        assert_eq!(pair.work_on_console(), Ok(full));
        let (client, ..) = console.next_piece().unwrap();
        console.remove(client, taken);
    }
    assert_eq!(pair.work_on_console(), Ok(WAITS));
}

/// The thread would otherwise use the CPU, because the end is always readable.
#[test]
fn a_client_that_only_receives_still_gets_the_output() {
    let (input, guest) = TestEnd::connected(usize::MAX / 2);
    let console = Console::new(input);
    let _running = console.start(Signal::new().unwrap()).unwrap();
    let mut pair = connected(&console);
    pair.send(b"last");
    pair.client.shutdown(std::net::Shutdown::Write).unwrap();
    pair.work_on_console().unwrap();
    let waits = Next::Console {
        reads: false,
        writes: false,
        until: None,
    };
    assert_eq!(pair.work_on_console(), Ok(waits));
    assert_eq!(guest.wait_for(4), b"last");
    console.add_output(b"output");
    pair.work_on_console().unwrap();
    assert_eq!(pair.received(), b"output");
    pair.client.shutdown(std::net::Shutdown::Both).unwrap();
    console.add_output(b"nobody");
    assert_eq!(pair.at(COLLECT).work_on_console(), Err(Closed));
}

#[test]
fn descriptors_end_the_console() {
    let file = fs::File::open("/dev/null").unwrap();
    for count in [1, 5] {
        let console = unconnected();
        let mut pair = connected(&console);
        pair.send_with(b"a", &[file.as_raw_fd(); 5][..count]);
        assert_eq!(pair.work_on_console(), Err(Closed));
        // Nobody has received them.
        assert_eq!(pair.close(), 1);
        // The next client can have it at once.
        assert!(console.grant(false, 0).is_ok());
    }
}

#[test]
fn a_client_learns_why_it_loses_the_console() {
    let console = unconnected();
    let mut pair = connected(&console);
    console.add_output(b"output");
    let second = console.grant(true, 0).unwrap();
    assert_eq!(pair.work_on_console(), Err(Closed));
    assert_eq!(pair.received(), TAKEN_OVER);
    drop(pair);
    assert_eq!(second.holds(), Holds::Yes);
    // Whether there is room for that or not.
    let mut pair = connected(&console);
    pair.shrink_buffer();
    console.add_output(&vec![b'a'; KEPT]);
    pair.work_on_console().unwrap();
    let _third = console.grant(true, 0).unwrap();
    assert_eq!(pair.work_on_console(), Err(Closed));
    // Before the reply, the client expects nothing else.
    let mut pair = Pair::new();
    let grant = console.grant(true, 0).unwrap();
    pair.connection.open_console(b"reply\0".to_vec(), grant);
    let _fourth = console.grant(true, 0).unwrap();
    assert_eq!(pair.work_on_console(), Err(Closed));
    assert_eq!(pair.received(), b"");
}

/// `is_answering` tells for whom the end of the process waits.
#[test]
fn the_end_waits_for_the_last_output() {
    let console = unconnected();
    let mut pair = Pair::new();
    let events = pair.shared.events.clone();
    let grant = console.grant(false, 0).unwrap();
    pair.connection.open_console(b"reply\0".to_vec(), grant);
    assert!(pair.connection.is_answering(&events));
    pair.work_on_console().unwrap();
    console.add_output(b"a");
    pair.work_on_console().unwrap();
    console.add_output(b"b");
    assert!(!pair.connection.is_answering(&events));
    console.end();
    assert!(pair.connection.is_answering(&events));
    pair.at(COLLECT).work_on_console().unwrap();
    assert_eq!(pair.at(COLLECT).work_on_console(), Err(Closed));
    assert_eq!(pair.received(), b"reply\0ab");
}

/// A server whose guest reads as much as the test wants.
struct Serving {
    server: Running,
    console: Console,
    input: SerialInput,
    guest: Arc<TestEnd>,
}

impl Serving {
    fn new(room: usize) -> Self {
        let (input, guest) = TestEnd::connected(room);
        let mut operator = Fake::new(|| status(Vm::Created(running())));
        let console = Console::new(input.clone());
        operator.console = console.clone();
        Self {
            server: Running::with_operator(0, Limits::DEFAULT, answer, operator),
            console,
            input,
            guest,
        }
    }

    /// The error of the reply, and the connection.
    fn ask(&self, request: &str) -> (Option<String>, UnixStream) {
        let mut client = self.server.connect();
        let reply = call(&mut client, request).unwrap().unwrap();
        (read_reply(&reply).0, client)
    }

    fn open(&self, request: &str) -> UnixStream {
        let (error, client) = self.ask(request);
        assert_eq!(error, None);
        client
    }
}

fn receive(client: &mut UnixStream, expected: &[u8]) {
    let mut data = vec![0; expected.len()];
    let mut filled = 0;
    while filled < data.len() {
        let length = read(client, &mut data[filled..]).unwrap();
        assert_ne!(length, 0, "{:?}", String::from_utf8_lossy(&data[..filled]));
        filled += length;
    }
    assert!(data == expected, "{:?}", String::from_utf8_lossy(&data));
}

fn leave(client: &UnixStream) {
    client.shutdown(std::net::Shutdown::Both).unwrap();
}

fn in_use() -> Option<String> {
    Some(format!("{VM}.ConsoleInUse"))
}

#[test]
fn a_console_carries_bytes_in_both_directions() {
    let serving = Serving::new(usize::MAX / 2);
    serving.console.add_output(b"before");
    let mut client = serving.open(&open(r#"{"recent_bytes":3}"#));
    receive(&mut client, b"ore");
    let data = pattern(0..100_000);
    thread::scope(|scope| {
        let mut writer = client.try_clone().unwrap();
        let sent = &data;
        scope.spawn(move || writer.write_all(sent).unwrap());
        for piece in data.chunks(5_000) {
            serving.console.add_output(piece);
            receive(&mut client, piece);
        }
    });
    assert!(serving.guest.wait_for(data.len()) == data);
    // An error leaves the connection usable for another request.
    let (error, mut other) = serving.ask(OPEN);
    assert_eq!(error, in_use());
    assert_eq!(call(&mut other, INFO).unwrap(), Some(reply(INFO)));
    leave(&client);
    let start = Instant::now();
    while read_reply(&call(&mut other, OPEN).unwrap().unwrap()).0 == in_use() {
        assert!(start.elapsed() < TIMEOUT);
    }
    serving.console.add_output(b"next");
    receive(&mut other, b"next");
}

#[test]
fn a_client_can_take_over_the_console() {
    let serving = Serving::new(0);
    let mut clients = vec![serving.open(OPEN)];
    clients[0].write_all(b"old").unwrap();
    for _ in 0..20 {
        let new = serving.open(&take_over());
        let mut old = clients.pop().unwrap();
        receive(&mut old, TAKEN_OVER);
        assert!(is_closed(&mut old));
        clients.push(new);
        assert_eq!(serving.ask(OPEN).0, in_use());
    }
    // Many at once. One has it at the end, and none stays without an answer.
    let path = &serving.server.path;
    thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(move || {
                for _ in 0..50 {
                    let mut client = UnixStream::connect(path).unwrap();
                    // Some of them do not even wait for the reply.
                    let _ = client.write_all(&terminated(&take_over()));
                    let _ = read(&client, &mut [0]);
                }
            });
        }
    });
    let mut last = serving.open(&take_over());
    serving.guest.take_more(&serving.input, 1000);
    last.write_all(b"new").unwrap();
    let start = Instant::now();
    while !serving.guest.wait_for(3).ends_with(b"new") {
        assert!(start.elapsed() < TIMEOUT);
        thread::sleep(MS);
    }
    // At most what the thread had taken from the first client.
    assert!(serving.guest.wait_for(3).len() <= 6);
}

/// The one that is replaced does not count. Otherwise nobody could replace a console that somebody
/// has forgotten.
#[test]
fn a_console_counts_as_a_connection_that_lasts() {
    let serving = Serving::new(0);
    let mut others: Vec<_> = (1..MAX_LASTING).map(|_| serving.open(SUBSCRIBE)).collect();
    let too_many = Some(format!("{VM}.TooManyConnections"));
    let mut first = serving.open(OPEN);
    assert_eq!(serving.ask(SUBSCRIBE).0, too_many);
    for _ in 0..3 {
        let second = serving.open(&take_over());
        receive(&mut first, TAKEN_OVER);
        first = second;
        assert_eq!(serving.ask(SUBSCRIBE).0, too_many);
    }
    leave(&first);
    let start = Instant::now();
    let last = loop {
        let (error, client) = serving.ask(SUBSCRIBE);
        match error {
            None => break client,
            error => assert_eq!(error, too_many),
        }
        assert!(start.elapsed() < TIMEOUT);
    };
    others.push(last);
    for request in [OPEN, &take_over()] {
        assert_eq!(serving.ask(request).0, too_many);
    }
}

/// Whatever moment a client leaves at, the next one can have the console.
#[test]
fn no_client_leaves_the_console_in_use() {
    let serving = Serving::new(usize::MAX / 2);
    for i in 0..60 {
        let mut client = serving.server.connect();
        client.write_all(&terminated(OPEN)).unwrap();
        match i % 3 {
            0 => {}
            1 => drop(read(&client, &mut [0])),
            _ => client.write_all(b"unread").unwrap(),
        }
        leave(&client);
        let start = Instant::now();
        while serving.console.check(false).is_err() {
            assert!(start.elapsed() < TIMEOUT);
            thread::sleep(MS);
        }
        // The rate of requests is limited.
        thread::sleep(10 * MS);
    }
}

#[test]
fn the_end_sends_the_last_output_and_closes_the_console() {
    let serving = Serving::new(0);
    let replies = serving.server.server.as_ref().unwrap().replies();
    let mut client = serving.open(OPEN);
    let start = Instant::now();
    let output = pattern(0..KEPT);
    serving.console.add_output(&output);
    serving.console.end();
    replies.finish(TIMEOUT);
    assert!(start.elapsed() < TIMEOUT);
    client.set_nonblocking(true).unwrap();
    receive(&mut client, &output);
    assert_eq!(read(&client, &mut [0]).unwrap(), 0);
    let mut late = serving.open(&open(r#"{"recent_bytes":10}"#));
    receive(&mut late, &output[KEPT - 10..]);
    assert!(is_closed(&mut late));

    // One that reads nothing cannot delay the end for longer than that.
    let waits = || {
        let serving = Serving::new(0);
        let _client = serving.open(OPEN);
        for _ in 0..100 {
            // More than its socket can have.
            serving.console.add_output(&output);
            thread::sleep(MS);
        }
        serving.console.end();
        let replies = serving.server.server.as_ref().unwrap().replies();
        let start = Instant::now();
        replies.finish(50 * MS);
        assert!(start.elapsed() < TIMEOUT);
        start.elapsed() >= 50 * MS
    };
    // On a busy host, the server can miss most of the output, so that the socket has room.
    assert!((0..20).any(|_| waits()));
}

/// The thread for the input has a defect. The VM and the other requests go on.
#[test]
fn a_panic_ends_only_the_console() {
    let (input, _guest) = TestEnd::connected(0);
    let mut operator = Fake::new(|| status(Vm::Created(running())));
    operator.console = Console::new(input);
    let console = operator.console.clone();
    let server = Running::with_operator(0, Limits::DEFAULT, answer, operator);
    let mut client = server.connect();
    call(&mut client, OPEN).unwrap().unwrap();
    console.panic_at_next_piece();
    client.write_all(b"a").unwrap();
    assert!(is_closed(&mut client));
    let mut client = server.connect();
    for request in [OPEN.into(), take_over()] {
        let reply = call(&mut client, &request).unwrap().unwrap();
        assert_eq!(read_reply(&reply).0, Some(format!("{VM}.Internal")));
    }
    console.add_output(b"nobody waits");
    assert_eq!(call(&mut client, INFO).unwrap(), Some(reply(INFO)));
}
