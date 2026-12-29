//! Nothing that a client sends makes the thread `api` close a file. Here, the other thread never closes
//! one either, unless the test does that. So a file that is closed was closed by the wrong thread.

use std::sync::atomic::{AtomicU64, Ordering};

use super::descriptors::send_with_flags;
use super::*;
use crate::api::descriptors::MAX_KEPT;
use crate::api::stream::{Closing, Received};

/// Knows whether somebody has a file still open. The client gives its only descriptor away.
struct Probe {
    reader: UnixStream,
}

impl Probe {
    fn new() -> (Self, OwnedFd) {
        let (reader, writer) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        (Self { reader }, writer.into())
    }

    fn is_open(&self) -> bool {
        match (&self.reader).read(&mut [0]) {
            Ok(length) => {
                assert_eq!(length, 0);
                false
            }
            Err(e) => {
                assert_eq!(e.kind(), ErrorKind::WouldBlock);
                true
            }
        }
    }
}

/// Nobody has them open any more. Other tests start processes, which have copies of all descriptors of this
/// one until they execute their program. So this can take a moment, but whatever this process itself
/// keeps stays open.
#[track_caller]
fn assert_closed<'a>(probes: impl IntoIterator<Item = &'a Probe>, about: &dyn std::fmt::Debug) {
    let start = Instant::now();
    for probe in probes {
        while probe.is_open() {
            assert!(start.elapsed() < TIMEOUT, "still open: {about:?}");
            thread::sleep(Duration::from_millis(1));
        }
    }
}

fn send_file(client: &UnixStream, data: &[u8]) -> io::Result<Probe> {
    let (probe, file) = Probe::new();
    send_descriptors(client, data, &[file.as_raw_fd()]).map(|_| probe)
}

/// A client, the other side of its connection, and what the thread `api-close` has got.
fn connected() -> (UnixStream, Stream, Closer, Receiver<OwnedFd>) {
    let (client, server) = UnixStream::pair().unwrap();
    let (closer, closing) = Closer::stuck();
    let stream = Stream::new(server.into(), &closer);
    (client, stream, closer, closing)
}

fn set_option(socket: &impl AsRawFd, option: libc::c_int, value: libc::c_int) {
    // SAFETY: the value is valid for its size.
    let result = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            option,
            (&raw const value).cast(),
            size_of_val(&value) as libc::socklen_t,
        )
    };
    assert_eq!(result, 0, "{}", io::Error::last_os_error());
}

/// How often the client sends, whether with a file, and with which flags: all possibilities up to this
/// number of calls.
fn all_ways(calls: usize) -> Vec<Vec<(bool, libc::c_int)>> {
    let mut all = vec![Vec::new()];
    let mut last = all.clone();
    for _ in 0..calls {
        last = last
            .iter()
            .flat_map(|before| {
                [
                    (false, 0),
                    (true, 0),
                    (false, libc::MSG_OOB),
                    (true, libc::MSG_OOB),
                ]
                .map(|next| [&before[..], &[next]].concat())
            })
            .collect();
        all.extend(last.clone());
    }
    all
}

/// Sends as one of [`all_ways`] says. Returns the files and all of the data.
fn send_all(client: &UnixStream, ways: &[(bool, libc::c_int)]) -> (Vec<Probe>, Vec<u8>) {
    let (mut probes, mut sent) = (Vec::new(), Vec::new());
    for (i, &(has_file, flags)) in ways.iter().enumerate() {
        let data = [b'a' + 2 * i as u8, b'b' + 2 * i as u8];
        let (probe, file) = Probe::new();
        let files = [file.as_raw_fd()];
        let files = &files[..usize::from(has_file)];
        assert_eq!(send_with_flags(client, &data, files, flags).unwrap(), 2);
        sent.extend(data);
        if has_file {
            probes.push(probe);
        }
    }
    (probes, sent)
}

/// How the client ends.
#[derive(Debug, Clone, Copy)]
enum End {
    NotYet,
    OnlyReceives,
    Gone,
}

#[test]
fn whatever_was_sent_no_file_is_closed_with_the_connection() {
    for ways in all_ways(4) {
        for end in [End::NotYet, End::OnlyReceives, End::Gone] {
            let (client, mut stream, closer, closing) = connected();
            let (probes, _) = send_all(&client, &ways);
            let client = match end {
                End::NotYet => Some(client),
                End::OnlyReceives => {
                    client.shutdown(std::net::Shutdown::Write).unwrap();
                    Some(client)
                }
                End::Gone => None,
            };
            assert_eq!(stream.close(), Closing::Done);
            let is_open = probes.iter().all(Probe::is_open);
            assert!(is_open, "{ways:?} {end:?}");
            // The other thread only gets what can take long.
            let sockets: Vec<_> = closing.try_iter().collect();
            let expected = usize::from(!probes.is_empty());
            assert_eq!(sockets.len(), expected, "{ways:?} {end:?}");
            assert!(closer.has_room(MAX_KEPT - expected));
            // And the client learns the end at once.
            if let Some(client) = client {
                client.set_read_timeout(Some(TIMEOUT)).unwrap();
                assert!(is_closed(&mut { client }), "{ways:?} {end:?}");
            }
            drop(sockets);
            assert_closed(&probes, &(&ways, end));
        }
    }
}

/// And everything arrives, in the order in which it was sent.
#[test]
fn whatever_was_sent_no_file_is_closed_by_reading() {
    for ways in all_ways(4) {
        // Also in parts.
        for size in [1, 100] {
            let (client, stream, _closer, closing) = connected();
            let (probes, sent) = send_all(&client, &ways);
            client.shutdown(std::net::Shutdown::Write).unwrap();
            let (mut received, mut files) = (Vec::<u8>::new(), Vec::new());
            loop {
                let mut buffer = [0; 100];
                match stream.receive(&mut buffer[..size], |_| true).unwrap() {
                    Received::Data {
                        length,
                        descriptors,
                    } => {
                        files.extend(descriptors.iter().map(|_| received.len()));
                        received.extend(&buffer[..length]);
                    }
                    Received::End => break,
                    received => panic!("{ways:?}: {received:?}"),
                }
                assert!(probes.iter().all(Probe::is_open), "{ways:?} {size}");
            }
            assert_eq!(received, sent, "{ways:?} {size}");
            assert_eq!(files.len(), probes.len(), "{ways:?} {size}");
            if size == 1 {
                // Each came with the first byte of its message, not with the end of the one before.
                let with_file = ways.iter().enumerate().filter(|(_, way)| way.0);
                assert!(
                    files.iter().copied().eq(with_file.map(|(i, _)| 2 * i)),
                    "{ways:?}"
                );
            }
            // The other thread also gets copies that belonged to a later part.
            assert!(closing.try_iter().count() >= files.len(), "{ways:?} {size}");
        }
    }
}

/// The client can send a file at any moment, also between two calls of this side.
#[test]
fn what_comes_after_the_look_is_not_read() {
    let (client, stream, _closer, closing) = connected();
    let mut buffer = [0; 100];
    (&client).write_all(b"ab").unwrap();
    let seen = stream.look(&mut buffer).unwrap();
    assert_eq!((seen.length, seen.is_truncated), (2, false));
    let probe = send_file(&client, b"cd").unwrap();
    let received = stream.take(&mut buffer, seen.length, Vec::new()).unwrap();
    assert!(matches!(received, Received::Data { length: 2, .. }));
    assert_eq!(&buffer[..2], b"ab");
    assert!(probe.is_open());

    // If they are there already, both are seen together. Nobody has to take them.
    (&client).write_all(b"ef").unwrap();
    let is_right = |data: &[u8]| {
        assert_eq!(data, b"cd");
        false
    };
    let received = stream.receive(&mut buffer, is_right).unwrap();
    assert!(matches!(received, Received::Refused), "{received:?}");
    assert!(probe.is_open());
    assert_eq!(closing.try_iter().count(), 0);

    let (client, stream, _closer, _closing) = connected();
    (&client).write_all(b"ab").unwrap();
    let probe = send_file(&client, b"cd").unwrap();
    let is_right = |data: &[u8]| {
        assert_eq!(data, b"abcd");
        false
    };
    let received = stream.receive(&mut buffer, is_right).unwrap();
    assert!(matches!(received, Received::Refused), "{received:?}");
    assert!(probe.is_open());
}

/// The kernel can add something else to the data, and says the same if there is no room for it.
#[test]
fn only_descriptors_are_refused() {
    let mut pair = Pair::new();
    set_option(&pair.connection.as_fd(), libc::SO_PASSCRED, 1);
    pair.send(&terminated(INFO));
    pair.work().unwrap();
    assert_eq!(pair.received(), reply(INFO));

    // There is no room for both, so nobody knows how many there are. The same happens if this process
    // cannot have more descriptors.
    let probe = send_file(&pair.client, &terminated(UNKNOWN)).unwrap();
    assert_eq!(pair.work(), Err(Closed));
    assert!(probe.is_open());
    assert_eq!(pair.close(), 1);
    assert_closed([&probe], &"");
}

/// Then nobody knows whether everything can be seen.
#[test]
fn a_socket_without_the_option_is_not_read_and_not_closed_here() {
    let (closer, closing) = Closer::stuck();
    // Nothing else refuses the option.
    let no_socket = fs::File::open("/dev/null").unwrap();
    let mut stream = Stream::new(no_socket.into(), &closer);
    let received = stream.receive(&mut [0], |_| true).unwrap();
    assert!(matches!(received, Received::Refused), "{received:?}");
    assert_eq!(stream.close(), Closing::Done);
    assert_eq!(closing.try_iter().count(), 1);
}

/// The peers of [`whatever_was_sent_no_file_is_closed_with_the_connection`] have ended. These go on.
#[test]
fn nothing_arrives_after_the_connection_was_emptied() {
    for _ in 0..200 {
        let (client, mut stream, _closer, closing) = connected();
        let server = stream.socket().try_clone().unwrap();
        thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| while (&client).write_all(b"abc").is_ok() {});
            }
            thread::yield_now();
            while stream.close() != Closing::Done {}
        });
        // The senders have ended, because they have learned it.
        assert_eq!(closing.try_iter().count(), 0);
        let (closer, _closing) = Closer::stuck();
        let rest = Stream::new(server, &closer);
        let seen = rest.look(&mut [0]).unwrap();
        assert_eq!((seen.length, seen.is_truncated), (0, false));
    }
}

/// The other connections get their turn.
#[test]
fn a_connection_with_much_data_is_closed_in_parts() {
    const PART: usize = 256 * 1024;
    let (client, mut stream, _closer, closing) = connected();
    set_option(&client, libc::SO_SNDBUF, libc::c_int::MAX);
    client.set_nonblocking(true).unwrap();
    let mut length = 0;
    while let Ok(sent) = (&client).write(&[0; 64 * 1024]) {
        length += sent;
    }
    let parts = length / PART;
    if parts == 0 {
        println!("NOT TESTED, because the host has small buffers: {length}");
    }
    for _ in 0..parts {
        assert_eq!(stream.close(), Closing::Unfinished);
    }
    assert_eq!(stream.close(), Closing::Done);
    assert_eq!(closing.try_iter().count(), 0);
}

const REQUESTS: usize = MAX_KEPT / 4;

/// It asks for nothing, but its files take as long as those of a request.
fn fill(pair: &mut Pair) {
    let file = fs::File::open("/dev/null").unwrap();
    for _ in 0..REQUESTS {
        pair.send_with(&terminated(UNKNOWN), &[file.as_raw_fd(); 4]);
        pair.work().unwrap();
    }
    assert_eq!(pair.received(), reply(UNKNOWN).repeat(REQUESTS));
}

#[test]
fn a_request_waits_until_there_is_room_for_its_files() {
    for room in [0, 3, 4] {
        for is_in_time in [true, false] {
            let mut pair = Pair::new();
            fill(&mut pair);
            // Without files, nothing changes.
            pair.send(&terminated(UNKNOWN));
            pair.work().unwrap();
            assert_eq!(pair.received(), reply(UNKNOWN));

            let probe = send_file(&pair.client, &terminated(UNKNOWN)).unwrap();
            // The time for the request begins now, and not again with each look.
            let deadline = pair.now + pair.shared.limits.request;
            assert_eq!(pair.work(), Ok(Next::At(pair.now + ROOM_PAUSE)));
            pair.now = deadline - ROOM_PAUSE / 2;
            assert_eq!(pair.work(), Ok(Next::At(deadline)));
            pair.shared.closer.make_room(room);
            pair.now = deadline - MS;
            if is_in_time {
                let next = pair.work();
                let expected = match room {
                    4 => reply(UNKNOWN),
                    _ => Vec::new(),
                };
                assert_eq!(next == Ok(Next::At(deadline)), room != 4);
                assert_eq!(pair.received(), expected);
                assert!(probe.is_open());
                continue;
            }
            pair.now = deadline;
            if room == 4 {
                // What is there in time counts, as for each request.
                pair.work().unwrap();
                assert_eq!(pair.received(), reply(UNKNOWN));
                continue;
            }
            assert_eq!(pair.work(), Err(Closed));
            // The connection keeps its place until the other thread can take it.
            let next = pair.connection.close(pair.now);
            assert!(probe.is_open());
            if room == 0 {
                assert_eq!(next, Some(Next::At(pair.now + ROOM_PAUSE)));
                assert!(pair.connection.is_closing());
                pair.shared.closer.make_room(1);
            }
            assert_eq!(pair.connection.close(pair.now), None);
            assert!(probe.is_open());
            assert_eq!(pair.closing.try_iter().count(), MAX_KEPT + 1);
            assert_closed([&probe], &"");
        }
    }
}

/// Files that a request still has count too. Otherwise more would wait later than there may be.
#[test]
fn files_count_from_the_beginning() {
    let file = fs::File::open("/dev/null").unwrap();
    let mut pair = Pair::new();
    pair.send_with(b"{", &[file.as_raw_fd(); 4]);
    pair.work().unwrap();
    assert!(pair.shared.closer.has_room(MAX_KEPT - 4));
    assert!(!pair.shared.closer.has_room(MAX_KEPT - 3));
    // Closing them later does not count them again.
    assert_eq!(pair.close(), 4);
    assert!(pair.shared.closer.has_room(MAX_KEPT - 4));
    assert!(!pair.shared.closer.has_room(MAX_KEPT - 3));
}

/// A server whose other thread never closes anything, as if all files were on a server that does not
/// answer.
fn server_with(user_offset: u32, answer: fn(&[u8], usize) -> Answer) -> (Running, Closer, Files) {
    let (closer, files) = Closer::stuck();
    let operator = Fake::new(|| panic!("nobody asks"));
    let limits = Limits::DEFAULT;
    let server = Running::with_closer(user_offset, limits, answer, operator, closer.clone());
    (server, closer, files)
}

type Files = Receiver<OwnedFd>;

fn works(client: &mut UnixStream) {
    assert_eq!(call(client, INFO).unwrap(), Some(reply(INFO)));
}

#[test]
fn files_that_are_never_closed_do_not_delay_the_others() {
    let (server, _closer, files) = server_with(0, answer);
    let mut other = server.connect();
    works(&mut other);
    let mut probes = Vec::new();
    // Each one leaves its files in another way.
    for i in 0..5 {
        let mut client = server.connect();
        let (probe, file) = Probe::new();
        let request = terminated(UNKNOWN);
        let numbers = [file.as_raw_fd(); 5];
        match i {
            // Too many.
            0 => _ = send_descriptors(&client, &request, &numbers).unwrap(),
            // Not at the beginning.
            1 => {
                client.write_all(b"{").unwrap();
                send_descriptors(&client, &request, &numbers[..1]).unwrap();
            }
            // The client is gone. This can come before or after the server has seen them.
            2 => {
                send_descriptors(&client, &request, &numbers[..4]).unwrap();
                client = server.connect();
                client.shutdown(std::net::Shutdown::Both).unwrap();
            }
            // Behind a request whose reply nobody has read.
            3 => {
                client.write_all(&request).unwrap();
                send_descriptors(&client, b"{\0", &numbers[..1]).unwrap();
            }
            // As it should be.
            _ => {
                send_descriptors(&client, &request, &numbers[..4]).unwrap();
                assert_eq!(receive_reply(&mut client).unwrap(), Some(reply(UNKNOWN)));
            }
        }
        drop(file);
        if i < 4 {
            // Not with the reply to a request before.
            while !matches!(receive_reply(&mut client), Ok(None) | Err(_)) {}
        }
        probes.push(probe);
        works(&mut other);
        works(&mut server.connect());
    }
    assert!(probes.iter().all(Probe::is_open));
    // The server gives everything to the other thread, also at the end.
    drop((other, server));
    let start = Instant::now();
    while probes.iter().any(Probe::is_open) {
        assert!(start.elapsed() < TIMEOUT);
        while files.try_recv().is_ok() {}
        thread::sleep(MS);
    }
}

/// Such a connection is closed at once, and can have files already.
#[test]
fn the_files_of_another_user_are_not_closed_here() {
    // SAFETY: the call has no memory operand.
    if unsafe { libc::geteuid() } == 0 {
        println!("NOT TESTED, because root is always allowed");
        return;
    }
    let (server, _closer, files) = server_with(1, answer);
    let mut probes = Vec::new();
    for _ in 0..MAX_KEPT {
        let mut client = server.connect();
        // The server can be faster.
        probes.extend(send_file(&client, b"a"));
        assert!(is_closed(&mut client));
        assert!(probes.iter().all(Probe::is_open));
    }
    println!("{} of {MAX_KEPT} had a file", probes.len());
    drop(files);
}

/// The clock of the thread `api` of the next test.
static CLOCK: AtomicU64 = AtomicU64::new(u64::MAX);

fn answer_and_tell_clock(message: &[u8], descriptors: usize) -> Answer {
    let mut clock = 0;
    // SAFETY: this thread is running, and the result is written to `clock`.
    let result = unsafe { libc::pthread_getcpuclockid(libc::pthread_self(), &mut clock) };
    assert_eq!(result, 0);
    CLOCK.store(clock as u32 as u64, Ordering::Release);
    answer(message, descriptors)
}

fn cpu_time() -> Duration {
    let clock = CLOCK.load(Ordering::Acquire) as u32 as libc::clockid_t;
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: the pointer is valid. The thread is still running.
    assert_eq!(unsafe { libc::clock_gettime(clock, &mut time) }, 0);
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

#[test]
fn a_full_queue_only_stops_new_connections_and_requests_with_files() {
    let (server, closer, _files) = server_with(0, answer_and_tell_clock);
    let mut other = server.connect();
    works(&mut other);
    // One of them ends while there is no room, the other one waits with its request.
    let mut ends = server.connect();
    works(&mut ends);
    let mut waits = server.connect();
    works(&mut waits);
    let file = fs::File::open("/dev/null").unwrap();
    let mut user = server.connect();
    for _ in 0..REQUESTS {
        send_descriptors(&user, &terminated(UNKNOWN), &[file.as_raw_fd(); 4]).unwrap();
        assert_eq!(receive_reply(&mut user).unwrap(), Some(reply(UNKNOWN)));
    }

    ends.write_all(b"{").unwrap();
    let first = send_file(&ends, &terminated(UNKNOWN)[1..]).unwrap();
    let second = send_file(&waits, &terminated(UNKNOWN)).unwrap();
    let mut new = server.connect();
    new.write_all(&terminated(INFO)).unwrap();
    works(&mut other);
    let (start, before) = (Instant::now(), cpu_time());
    thread::sleep(Duration::from_secs(2));
    let (time, used) = (start.elapsed(), cpu_time() - before);
    // It looks a few times in a second, and does nothing else.
    assert!(used < time / 10, "{used:?} of {time:?}");
    works(&mut other);
    for client in [&mut new, &mut waits] {
        client.set_nonblocking(true).unwrap();
        let error = read(client, &mut [0]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::WouldBlock);
        client.set_nonblocking(false).unwrap();
    }
    assert!(first.is_open() && second.is_open());

    // For the connection that ends, the new one and the request.
    closer.make_room(1 + 1 + 4);
    assert_eq!(receive_reply(&mut new).unwrap(), Some(reply(INFO)));
    assert_eq!(receive_reply(&mut waits).unwrap(), Some(reply(UNKNOWN)));
    works(&mut other);
    assert!(first.is_open() && second.is_open());
}
