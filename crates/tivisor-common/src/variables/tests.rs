//! The rows are those of the table in 3.4 of the design of this process, and then of 3.2, 3.3 and 4.1.

use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::channel;
use std::thread;
use std::time::{Duration, Instant};

use super::socket::Socket;
use super::*;
use crate::codec::Error;
use crate::filter::Evaluate;
use crate::generation::{Generation, Reason, StoreId};
use crate::seccomp::Allowed;
use crate::variable_peer::{Packet, Raw, Service, Step, Usual, generation, pair};

const SHORT: Duration = Duration::from_millis(300);
/// More than any test needs on a busy host.
const LONG: Duration = Duration::from_secs(20);
const TIMEOUTS: Timeouts = Timeouts {
    opening: LONG,
    storing: LONG,
    checking: LONG,
    saving: LONG,
};

/// `Hello` with the version of this program.
fn hello_bytes() -> Vec<u8> {
    let program = PROGRAM.as_bytes();
    let start = b"TVVARS\r\n\x01\0\x01\0";
    [&start[..], &[program.len() as u8, 0, 0, 0], program, &[1]].concat()
}

type Change<T> = fn(&mut T);

/// The generation 1 of `variable_peer`.
fn generation_bytes(sequence: u8) -> Vec<u8> {
    [
        &[0x5a; 16][..],
        &[1, 0, 0, 0, 0, 0, 0, 0],
        &[sequence, 0, 0, 0, 0, 0, 0, 0],
        &[33, 0, 0, 0, 1],
        &[sequence; 32],
    ]
    .concat()
}

fn refusal(outcome: Outcome, text: &str) -> Refusal {
    let note = Note::new(text);
    Refusal { outcome, note }
}

fn prepared(sequence: u64, text: &str) -> Reply {
    let (generation, note) = (generation(sequence), Note::new(text));
    Reply::Prepared { generation, note }
}

fn recorded() -> Recorded {
    Recorded {
        owner: 1,
        generation: Some(generation(1)),
    }
}

fn saved(phase: Phase, state: Vec<u8>) -> Saved {
    Saved {
        generation: generation(1),
        phase,
        state,
    }
}

/// What the VM has after [`requests`].
fn saved_now(phase: Phase, state: Vec<u8>) -> Saved {
    Saved {
        generation: generation(2),
        ..saved(phase, state)
    }
}

fn guest(len: usize) -> GuestRequest {
    GuestRequest::new((0..len).map(|i| (i % 251) as u8).collect()).unwrap()
}

/// One correct request of each kind, in the order of [`Kind::ALL`].
fn requests() -> [Request; 10] {
    [
        Request::Hello(Hello::new(Image::Variables)),
        Request::Open(recorded()),
        Request::Load(saved(Phase::Start, vec![7])),
        Request::Prepare { creates: true },
        Request::Activate(generation(2)),
        Request::Guest(guest(24)),
        Request::Phase(Phase::EndOfDxe),
        Request::Reset,
        Request::Save,
        Request::Finish,
    ]
}

/// The requests that lead to a state in which this kind is possible.
fn before(kind: Kind) -> Vec<Request> {
    let [hello, open, _, prepare, activate, ..] = requests();
    let all = vec![hello, open, prepare, activate];
    let count = match kind {
        Kind::Hello => 0,
        Kind::Open => 1,
        Kind::Load | Kind::Prepare => 2,
        Kind::Activate => 3,
        _ => 4,
    };
    all.into_iter().take(count).collect()
}

fn of_kind(kind: Kind) -> Request {
    requests()[kind as usize - 1].clone()
}

/// A VMM and a process with the variables that sends whatever the test wants.
fn client(timeouts: Timeouts) -> (Client, Raw) {
    let (ours, theirs) = pair();
    (Client::new(ours, timeouts).unwrap(), Raw::new(theirs))
}

/// The same after `Hello`, `Open`, `Prepare` and `Activate`, or what `kind` needs.
fn client_before(kind: Kind, timeouts: Timeouts) -> (Client, Raw) {
    let (mut client, raw) = client(timeouts);
    let mut usual = Usual::default();
    for (request, number) in before(kind).into_iter().zip(1..) {
        client.start(request.clone(), None).unwrap();
        let (kind, _) = raw.receive_message().unwrap();
        let content = match &request {
            Request::Hello(_) => vec![1, 0, 0, 0, 1, 0],
            _ => {
                let len = 0;
                let asked = messages::Asked {
                    kind: request.kind(),
                    len,
                };
                usual.answer(&request).into_message(asked).unwrap().1
            }
        };
        raw.send_message(kind | 0x8000, number, &content).unwrap();
        assert!(matches!(client.proceed(), Ok(Progress::Reply(_))));
    }
    (client, raw)
}

/// Sends the request, and then these packets. Returns what the VMM makes of them.
fn answered(kind: Kind, packets: &[Packet]) -> Result<Vec<Progress>, Fault> {
    let (mut client, raw) = client_before(kind, TIMEOUTS);
    client.start(of_kind(kind), None).unwrap();
    raw.receive_message().unwrap();
    for packet in packets {
        raw.send(&packet.to_bytes()).unwrap();
    }
    let mut all = Vec::new();
    let result = loop {
        match client.proceed() {
            Ok(Progress::Waiting) => break Ok(all),
            Ok(Progress::Reply(Reply::Refused(refusal))) => {
                all.push(Progress::Reply(Reply::Refused(refusal)));
                break Ok(all);
            }
            Ok(progress) => all.push(progress),
            Err(fault) => break Err(fault),
        }
    };
    if let Err(fault) = result {
        // Nothing works any more, and the other process notices it.
        assert_eq!(client.descriptor(), None);
        assert_eq!(client.deadline(), None);
        assert_eq!(client.proceed(), Err(fault));
        assert_eq!(client.start(Request::Finish, None), Err(fault));
        assert_eq!(client.call(Request::Finish, None), Err(fault));
        raw.wait_for_end();
    }
    result
}

fn invalid(text: &'static str) -> Fault {
    Fault::Invalid(Problem::Packet(text))
}

fn number_of(kind: Kind) -> u64 {
    before(kind).len() as u64 + 1
}

/// Sends messages to the process with the variables, after what `kind` needs.
fn server_before(kind: Kind) -> (Raw, Service) {
    let (ours, theirs) = pair();
    let service = Service::usual(theirs, true);
    let raw = Raw::new(ours);
    for (request, number) in before(kind).into_iter().zip(1..) {
        let (kind, content) = (request.kind() as u16, request.into_content().unwrap());
        raw.send_message(kind, number, &content).unwrap();
        raw.receive_message().unwrap();
    }
    (raw, service)
}

/// Why the process with the variables has closed the connection after these packets, instead of the
/// next request `kind`.
fn refused_packets(kind: Kind, packets: &[Vec<u8>]) -> Fault {
    let (raw, service) = server_before(kind);
    let count = number_of(kind) as usize - 1;
    for packet in packets {
        raw.send(packet).unwrap();
    }
    // There is no answer, and the connection is closed.
    assert_eq!(raw.receive(), None);
    let (fault, requests) = service.end();
    assert_eq!(
        requests.len(),
        count.saturating_sub(1),
        "a request was handled"
    );
    fault
}

// The format

#[test]
fn the_bytes_of_all_messages_are_known() {
    let g = generation_bytes;
    // The number in the header, and the content.
    let content = [
        hello_bytes(),
        [&[1, 0, 0, 0, 0, 0, 0, 0, 1][..], &g(1)].concat(),
        [&g(1)[..], &[0, 1, 0, 0, 0, 7]].concat(),
        vec![1],
        g(2),
        (0..24).collect(),
        vec![1],
        vec![],
        vec![],
        vec![],
    ];
    for ((request, kind), content) in requests().into_iter().zip(Kind::ALL).zip(content) {
        assert_eq!(request.kind(), kind);
        assert_eq!(kind as u16, kind.number());
        assert_eq!(request.clone().into_content(), Ok(content.clone()));
        if kind == Kind::Hello {
            assert_eq!(Hello::read(&content), Ok(Ok(Hello::new(Image::Variables))));
        } else {
            assert_eq!(Request::read(kind, content), Ok(request));
        }
    }
    let numbers: Vec<_> = Kind::ALL.map(Kind::number).into();
    assert_eq!(numbers, (1..=10).collect::<Vec<_>>());

    let opened = Opened {
        is_new: false,
        store: Some(generation(1).store),
        candidate: Some(Candidate {
            generation: generation(1),
            reason: Reason::Restored,
            is_prepared: true,
            source: Some(generation(3)),
            secure_boot: true,
        }),
        newest: None,
        unused: vec![generation(4)],
        note: Note::new("x"),
    };
    let opened_bytes = [
        &[0, 1][..],
        &[0x5a; 16],
        &[1],
        &g(1),
        &[4, 1, 1],
        &g(3),
        &[1, 0, 1, 0, 0, 0],
        &g(4),
        &[1, 0, 0, 0, b'x'],
    ]
    .concat();
    let hello = Reply::Hello {
        version: 1,
        max_request: 0x10000,
    };
    let activated = Reply::Activated {
        note: Note::new("z"),
    };
    let refusal = refusal(Outcome::Unknown, "no");
    let replies = [
        (Kind::Hello, hello, 0x8001, vec![1, 0, 0, 0, 1, 0]),
        (
            Kind::Open,
            Reply::Opened(opened.into()),
            0x8002,
            opened_bytes,
        ),
        (
            Kind::Load,
            Reply::Loaded { is_candidate: true },
            0x8003,
            vec![1],
        ),
        (
            Kind::Prepare,
            prepared(2, "y"),
            0x8004,
            [&g(2)[..], &[1, 0, 0, 0, b'y']].concat(),
        ),
        (Kind::Activate, activated, 0x8005, vec![1, 0, 0, 0, b'z']),
        (Kind::Guest, Reply::Guest(vec![9; 24]), 0x8006, vec![9; 24]),
        (Kind::Phase, Reply::Phase, 0x8007, vec![]),
        (Kind::Reset, Reply::Reset, 0x8008, vec![]),
        (
            Kind::Save,
            Reply::Saved(saved_now(Phase::Start, vec![5])),
            0x8009,
            [&g(2)[..], &[0, 1, 0, 0, 0, 5]].concat(),
        ),
        (
            Kind::Finish,
            Reply::Finished(Some(generation(2))),
            0x800a,
            [&[1][..], &g(2)].concat(),
        ),
        (
            Kind::Activate,
            Reply::Refused(refusal),
            0xc002,
            vec![1, 2, 0, 0, 0, b'n', b'o'],
        ),
    ];
    for (kind, reply, number, content) in replies {
        let asked = messages::Asked { kind, len: 24 };
        let message = reply.clone().into_message(asked);
        assert_eq!(message, Ok((number, content.clone())), "{reply:?}");
        let progress = answered(kind, &Packet::split(number, number_of(kind), &content));
        assert_eq!(progress, Ok(vec![Progress::Reply(reply)]));
    }
    assert_eq!(messages::saving(true), Ok((0xc001, vec![1])));
    for (phase, byte) in Phase::ALL.into_iter().zip(0..) {
        assert_eq!(Request::Phase(phase).into_content(), Ok(vec![byte]));
    }
}

/// Another version of the program can only tell what is wrong if these stay as they are. **Never
/// change the bytes in this test.**
#[test]
fn what_other_versions_have_to_understand_never_changes() {
    // The header: kind 1, zero, the length, number 1, position 0, the length.
    let hello = hello_bytes();
    let len = hello.len() as u8;
    let header = [
        1, 0, 0, 0, len, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, len, 0, 0, 0,
    ];
    let (mut vmm, raw) = client(TIMEOUTS);
    vmm.start(of_kind(Kind::Hello), None).unwrap();
    let sent = raw.receive().unwrap();
    assert_eq!(sent, [&header[..], &hello].concat());

    // A VMM of the future. After the versions, everything can be different.
    let (ours, theirs) = pair();
    let service = Service::usual(theirs, false);
    let raw = Raw::new(ours);
    let hello = b"TVVARS\r\n\x02\0\x05\0\xff\xff\xff\xffanything";
    let header = [
        1, 0, 0, 0, 24, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 24, 0, 0, 0,
    ];
    raw.send(&[&header[..], hello].concat()).unwrap();
    let packet = raw.receive().unwrap();
    // Kind 0xc002, and the number of the request.
    let len = packet.len() as u8 - 24;
    assert_eq!(packet[..4], [2, 0xc0, 0, 0]);
    assert_eq!(packet[4..8], [len, 0, 0, 0]);
    assert_eq!(packet[8..20], [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(packet[20..24], [len, 0, 0, 0]);
    // Nothing has changed, and the text with its length.
    assert_eq!(packet[24..29], [0, len - 5, 0, 0, 0]);
    let text = str::from_utf8(&packet[29..]).unwrap();
    assert!(text.contains("the versions 2 to 5"), "{text}");
    assert_eq!(raw.receive(), None);
    assert_eq!(service.end(), (invalid("the versions do not fit"), vec![]));

    // The VMM understands the same from a process of the future.
    let reply = Packet::new(0xc002, 1, b"\0\x05\0\0\0too o");
    let progress = answered(Kind::Hello, &[reply]).unwrap();
    let [Progress::Reply(Reply::Refused(refusal))] = &progress[..] else {
        panic!("{progress:?}");
    };
    assert_eq!(
        (refusal.outcome, refusal.note.text()),
        (Outcome::Unchanged, "too o")
    );
}

#[test]
fn hello_compares_the_programs() {
    let hello = |change: &dyn Fn(&mut Vec<u8>)| {
        let mut content = hello_bytes();
        change(&mut content);
        let (ours, theirs) = pair();
        let service = Service::usual(theirs, false);
        let raw = Raw::new(ours);
        raw.send_message(1, 1, &content).unwrap();
        let message = raw.receive_message();
        drop(raw);
        (message.map(|(kind, _)| kind), service.end().0)
    };
    let does_not_fit = (Some(0xc002), invalid("the versions do not fit"));
    // The range has the version of this program.
    let accepted = (Some(0x8001), Fault::Closed);
    assert_eq!(hello(&|_| {}), accepted);
    assert_eq!(
        hello(&|c| c[8..12].copy_from_slice(&[0, 0, 9, 0])),
        accepted
    );
    assert_eq!(
        hello(&|c| c[8..12].copy_from_slice(&[0, 0, 0, 0])),
        does_not_fit
    );
    assert_eq!(
        hello(&|c| c[8..12].copy_from_slice(&[2, 0, 9, 0])),
        does_not_fit
    );
    assert_eq!(
        hello(&|c| c[8..12].copy_from_slice(&[2, 0, 0, 0])),
        does_not_fit
    );
    // Another release.
    assert_eq!(hello(&|c| c[16] = b'9'), does_not_fit);
    // Not even that is known.
    let text = "the first message is not from a VMM";
    assert_eq!(hello(&|c| c[0] = b'X'), (None, invalid(text)));
    let fault = Fault::Invalid(Problem::Content(Error::Value("the kind of the firmware")));
    assert_eq!(hello(&|c| *c.last_mut().unwrap() = 2), (None, fault));
    let fault = Fault::Invalid(Problem::Content(Error::ExtraData));
    assert_eq!(hello(&|c| c.push(0)), (None, fault));
    let fault = Fault::Invalid(Problem::Content(Error::Truncated));
    assert_eq!(hello(&|c| c.truncate(11)), (None, fault));
    assert_eq!(hello(&|c| c.truncate(c.len() - 1)), (None, fault));
}

// 3.4, first row: what the process with the variables does not accept

/// One mistake in a header, and why it is one.
const HEADERS: [(&str, Change<Packet>); 9] = [
    ("a part of the header that must be zero is not", |p| {
        p.reserved = 1;
    }),
    ("a part of the header that must be zero is not", |p| {
        p.reserved = 0x100;
    }),
    ("a packet does not have the length in its header", |p| {
        p.len += 1;
    }),
    ("a packet does not have the length in its header", |p| {
        p.content.push(0);
    }),
    ("a packet does not have the length in its header", |p| {
        p.content.pop();
    }),
    ("a message is not divided into the largest packets", |p| {
        p.total += 1;
    }),
    ("a message is not divided into the largest packets", |p| {
        p.position += 1;
    }),
    ("a packet is behind the end of its message", |p| {
        p.position = p.total + 1;
    }),
    ("a packet is behind the end of its message", |p| {
        (p.position, p.len) = (p.total, 0);
        p.content.clear();
    }),
];

#[test]
fn wrong_headers_end_the_connection() {
    for (text, change) in HEADERS {
        // To the process with the variables.
        let mut packet = Packet::new(6, 5, &[0; 24]);
        change(&mut packet);
        let fault = refused_packets(Kind::Guest, &[packet.to_bytes()]);
        assert_eq!(fault, invalid(text));
        // And to the VMM.
        let mut packet = Packet::new(0x8006, 5, &[0; 24]);
        change(&mut packet);
        assert_eq!(answered(Kind::Guest, &[packet]), Err(invalid(text)));
    }
    // A header that is not complete.
    let bytes = Packet::new(8, 5, &[]).to_bytes();
    for len in 1..24 {
        let fault = refused_packets(Kind::Reset, &[bytes[..len].into()]);
        assert_eq!(fault, invalid("a packet is shorter than its header"));
    }
    // An empty one looks like the end.
    let fault = refused_packets(Kind::Reset, &[vec![]]);
    assert_eq!(fault, Fault::Closed);
    let mut packet = Packet::new(0x8008, 5, &[]);
    packet.len = 1;
    let text = "a packet does not have the length in its header";
    assert_eq!(answered(Kind::Reset, &[packet]), Err(invalid(text)));
}

#[test]
fn wrong_parts_of_a_message_end_the_connection() {
    let changes: [(&str, Change<Vec<Packet>>); 9] = [
        ("a packet does not continue its message", |all| {
            all[1].number += 1;
        }),
        ("a packet does not continue its message", |all| {
            all[1].kind += 1
        }),
        ("a packet does not continue its message", |all| {
            all.swap(1, 2);
        }),
        ("a packet does not continue its message", |all| {
            all[1] = all[0].clone();
        }),
        ("a packet does not continue its message", |all| {
            all.remove(1);
        }),
        ("a message does not begin at its beginning", |all| {
            all.remove(0);
        }),
        // Another length of the whole, which fits to this packet.
        ("a packet does not continue its message", |all| {
            all[1].total += 1;
        }),
        // Smaller packets.
        ("a message is not divided into the largest packets", |all| {
            all[0].content.pop();
            all[0].len -= 1;
        }),
        ("a message is not divided into the largest packets", |all| {
            all[1].content.pop();
            all[1].len -= 1;
        }),
    ];
    // 3 packets each.
    let state = vec![3; 80_000];
    let load = Request::Load(saved(Phase::Start, state.clone()));
    let load = load.into_content().unwrap();
    let asked = messages::Asked {
        kind: Kind::Save,
        len: 0,
    };
    let reply = Reply::Saved(saved_now(Phase::Start, state));
    let (_, save) = reply.clone().into_message(asked).unwrap();
    let right = Packet::split(0x8009, 5, &save);
    assert_eq!(
        answered(Kind::Save, &right),
        Ok(vec![Progress::Reply(reply)])
    );
    for (text, change) in changes {
        let mut all = Packet::split(3, 3, &load);
        assert_eq!(all.len(), 3);
        change(&mut all);
        // The rest cannot be sent if the connection is closed already.
        let (raw, service) = server_before(Kind::Load);
        for packet in &all {
            let _ = raw.send(&packet.to_bytes());
        }
        assert_eq!(raw.receive(), None);
        assert_eq!(service.end().0, invalid(text));

        let mut all = right.clone();
        change(&mut all);
        assert_eq!(answered(Kind::Save, &all), Err(invalid(text)));
    }
}

#[test]
fn a_packet_can_have_nothing_but_its_data() {
    let long = "a packet is too long";
    assert_eq!(
        refused_packets(Kind::Guest, &[vec![0; 32793]]),
        invalid(long)
    );
    let (mut client, raw) = client_before(Kind::Guest, TIMEOUTS);
    raw.send(&[0; 32793]).unwrap();
    assert_eq!(client.proceed(), Err(invalid(long)));

    // Descriptors do not arrive.
    let (ours, theirs) = pair();
    let (reader, writer) = std::io::pipe().unwrap();
    send_with_descriptor(&ours, &[0; 24], writer.as_raw_fd());
    drop(writer);
    let mut server = Server::new(theirs, false).unwrap();
    let text = "there is something besides the data of a packet";
    assert_eq!(server.greet(), Err(invalid(text)));
    // The kernel has closed the only one that was left.
    assert_eq!(std::io::read_to_string(reader).unwrap(), "");
}

/// The kernel closes them in the thread that receives them, and that can take as long as the other side
/// wants.
#[test]
fn a_descriptor_cannot_make_anyone_wait() {
    for is_server in [false, true] {
        let (ours, theirs) = pair();
        let slow = slow_to_close();
        let limit = Instant::now() + SHORT;
        let (mut client, mut server) = (None, None);
        match is_server {
            false => client = Some(Client::new(ours, TIMEOUTS).unwrap()),
            true => server = Some(Server::new(ours, false).unwrap()),
        }
        if let Some(client) = &mut client {
            client.start(of_kind(Kind::Hello), Some(limit)).unwrap();
        }
        let sent = try_with_descriptor(&theirs, &[0; 24], slow.as_raw_fd());
        if !can_refuse_descriptors(&theirs) {
            // Linux before 6.16. The connection works, see the other tests.
            assert!(sent.is_ok());
            println!("NOT TESTED: this kernel has no SO_PASSRIGHTS");
            // Now nothing is slow any more.
            set_linger(&slow, 0);
            continue;
        }
        assert_eq!(sent.unwrap_err().raw_os_error(), Some(libc::EPERM));
        let start = Instant::now();
        let fault = match (&mut client, &mut server) {
            (Some(client), _) => loop {
                match client.proceed() {
                    Ok(_) => thread::sleep(Duration::from_millis(1)),
                    Err(fault) => break fault,
                }
            },
            (_, Some(server)) => {
                drop(theirs);
                server.greet().unwrap_err()
            }
            _ => unreachable!(),
        };
        drop((client, server));
        let expected = [Fault::TimedOut, Fault::Closed][usize::from(is_server)];
        assert_eq!(fault, expected);
        assert!(start.elapsed() < SLOW / 2, "{:?}", start.elapsed());
        set_linger(&slow, 0);
    }
}

/// How long it takes to close [`slow_to_close`].
const SLOW: Duration = Duration::from_secs(10);

/// A connection whose other side reads nothing, and which waits for that at its end.
fn slow_to_close() -> std::net::TcpStream {
    use std::io::Write;
    use std::sync::{Mutex, PoisonError};
    // The other ends stay until the tests are over.
    static OTHERS: Mutex<Vec<std::net::TcpStream>> = Mutex::new(Vec::new());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut stream = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let other = listener.accept().unwrap().0;
    let mut others = OTHERS.lock().unwrap_or_else(PoisonError::into_inner);
    others.push(other);
    stream.set_nonblocking(true).unwrap();
    while stream.write(&[0; 1 << 16]).is_ok() {}
    stream.set_nonblocking(false).unwrap();
    set_linger(&stream, SLOW.as_secs() as libc::c_int);
    stream
}

fn set_linger(socket: &impl AsRawFd, seconds: libc::c_int) {
    let value = libc::linger {
        l_onoff: 1,
        l_linger: seconds,
    };
    // SAFETY: the value is valid for the call.
    let result = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_LINGER,
            (&raw const value).cast(),
            size_of::<libc::linger>() as libc::socklen_t,
        )
    };
    assert_eq!(result, 0);
}

fn can_refuse_descriptors(socket: &OwnedFd) -> bool {
    let mut value: libc::c_int = 0;
    let mut len = size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: the value and its length are valid for the call.
    let result = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            socket::SO_PASSRIGHTS,
            (&raw mut value).cast(),
            &raw mut len,
        )
    };
    result == 0
}

fn send_with_descriptor(socket: &OwnedFd, data: &[u8], file: i32) {
    try_with_descriptor(socket, data, file).unwrap();
}

fn try_with_descriptor(socket: &OwnedFd, data: &[u8], file: i32) -> std::io::Result<()> {
    #[repr(C)]
    struct Control {
        header: libc::cmsghdr,
        file: i32,
    }
    // SAFETY: this only calculates.
    let (space, len) = unsafe { (libc::CMSG_SPACE(4), libc::CMSG_LEN(4)) };
    let mut control = Control {
        header: libc::cmsghdr {
            cmsg_len: len as usize,
            cmsg_level: libc::SOL_SOCKET,
            cmsg_type: libc::SCM_RIGHTS,
        },
        file,
    };
    let mut part = libc::iovec {
        iov_base: data.as_ptr().cast_mut().cast(),
        iov_len: data.len(),
    };
    // SAFETY: all fields can be zero.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &raw mut part;
    message.msg_iovlen = 1;
    message.msg_control = (&raw mut control).cast();
    message.msg_controllen = space as usize;
    assert_eq!(space as usize, size_of::<Control>());
    // SAFETY: the message points to buffers with their lengths.
    let sent = unsafe { libc::sendmsg(socket.as_raw_fd(), &raw const message, 0) };
    if sent < 0 {
        return Err(std::io::Error::last_os_error());
    }
    assert_eq!(sent, data.len() as isize);
    Ok(())
}

#[test]
fn a_request_has_the_length_of_its_kind() {
    let wrong_length = invalid("a message has a length that its kind cannot have");
    let limits = [
        (Kind::Hello, 1, 4096),
        (Kind::Open, 1, 4096),
        (Kind::Load, 1, 1 << 20),
        (Kind::Prepare, 1, 4096),
        (Kind::Activate, 1, 4096),
        (Kind::Guest, 24, 65536),
        (Kind::Phase, 1, 4096),
        (Kind::Reset, 0, 0),
        (Kind::Save, 0, 0),
        (Kind::Finish, 0, 0),
    ];
    for ((kind, min, max), expected) in limits.into_iter().zip(Kind::ALL) {
        assert_eq!(kind, expected);
        assert!(kind.check_len(min).is_ok() && kind.check_len(max).is_ok());
        for len in [min.wrapping_sub(1), max + 1] {
            let Ok(len) = u32::try_from(len) else {
                continue;
            };
            // Only the first packet arrives, so nothing was read before the length was wrong.
            let content = vec![0; len.min(32768) as usize];
            let packet = Packet {
                kind: kind as u16,
                reserved: 0,
                total: len,
                number: number_of(kind),
                position: 0,
                len: content.len() as u32,
                content,
            };
            assert_eq!(refused_packets(kind, &[packet.to_bytes()]), wrong_length);
        }
    }
    // The device of the VMM has the same limits.
    assert!(GuestRequest::new(vec![0; 23]).is_none());
    assert!(GuestRequest::new(vec![0; 65537]).is_none());
    assert_eq!((MIN_REQUEST, MAX_REQUEST), (24, 65536));
}

#[test]
fn a_request_has_the_next_number() {
    for number in [0, 3, 4, 6, 5 | 1 << 32, u64::MAX] {
        let packet = Packet::new(8, number, &[]);
        let fault = refused_packets(Kind::Reset, &[packet.to_bytes()]);
        assert_eq!(fault, invalid("a request has the wrong number"));
    }
    let packet = Packet::new(1, 2, &hello_bytes());
    let fault = refused_packets(Kind::Hello, &[packet.to_bytes()]);
    assert_eq!(fault, invalid("a request has the wrong number"));
}

#[test]
fn a_request_has_a_known_kind() {
    for kind in [0, 11, 0x100, 0x8006, 0xc001] {
        let packet = Packet::new(kind, 5, &[]);
        let fault = refused_packets(Kind::Reset, &[packet.to_bytes()]);
        assert_eq!(fault, invalid("a request has an unknown kind"));
    }
}

#[test]
fn a_second_request_has_to_wait_for_the_reply() {
    let (ours, theirs) = pair();
    let raw = Raw::new(ours);
    let mut server = Server::new(theirs, false).unwrap();
    raw.send_message(1, 1, &hello_bytes()).unwrap();
    raw.send_message(2, 2, &Request::Open(recorded()).into_content().unwrap())
        .unwrap();
    assert_eq!(
        server.greet(),
        Err(invalid("a message comes at the wrong time"))
    );
    drop(server);
    raw.wait_for_end();
}

/// The content of a request, except those of the guest, which are not looked at here.
#[test]
fn wrong_contents_end_the_connection() {
    let value = |text| Fault::Invalid(Problem::Content(Error::Value(text)));
    let extra = Fault::Invalid(Problem::Content(Error::ExtraData));
    let truncated = Fault::Invalid(Problem::Content(Error::Truncated));
    let no_owner = [&[0; 8][..], &[0]].concat();
    let mut wrong_hash = generation_bytes(1);
    wrong_hash[36] = 2;
    let mut short_hash = generation_bytes(1);
    short_hash[32] = 32;
    short_hash.pop();
    let bad_hash = "the hash of a generation is not that of variables";
    let open = |generation: &[u8]| [&[1, 0, 0, 0, 0, 0, 0, 0, 1][..], generation].concat();
    let load = |phase| [&generation_bytes(1)[..], &[phase, 0, 0, 0, 0]].concat();
    let load_wrong_hash = [&wrong_hash[..], &[0; 5]].concat();
    let cases = [
        (Kind::Open, no_owner, value("an owner without a number")),
        (Kind::Open, open(&wrong_hash), value(bad_hash)),
        (Kind::Open, open(&short_hash), value(bad_hash)),
        (Kind::Load, load(4), value("a phase")),
        (Kind::Load, load_wrong_hash, value(bad_hash)),
        (Kind::Load, [&load(0)[..], &[0]].concat(), extra),
        (
            Kind::Prepare,
            vec![2],
            value("a flag that is neither 0 nor 1"),
        ),
        (Kind::Prepare, vec![1, 0], extra),
        (Kind::Activate, wrong_hash, value(bad_hash)),
        (Kind::Activate, vec![1], truncated),
        (Kind::Phase, vec![4], value("a phase")),
        (Kind::Phase, vec![1, 0], extra),
    ];
    for (kind, content, expected) in cases {
        let packet = Packet::new(kind as u16, number_of(kind), &content);
        let (raw, service) = server_before(kind);
        raw.send(&packet.to_bytes()).unwrap();
        assert_eq!(raw.receive(), None);
        assert_eq!(service.end().0, expected, "{kind:?} {content:x?}");
    }
}

// 3.4, second row

/// The rules of 07-variable-interface.md are not known here. Whatever the guest has written arrives,
/// and the connection goes on.
#[test]
fn a_wrong_request_of_the_guest_is_no_error_of_the_connection() {
    let (ours, theirs) = pair();
    let service = Service::usual(theirs, false);
    let mut client = Client::new(ours, TIMEOUTS).unwrap();
    for request in before(Kind::Guest) {
        client.call(request, None).unwrap();
    }
    for len in [24, 25, 32768, 32769, 65535, 65536] {
        for byte in [0, 0xff] {
            let request = GuestRequest::new(vec![byte; len]).unwrap();
            let reply = client.call(Request::Guest(request), None);
            assert_eq!(reply, Ok(Reply::Guest(vec![byte; len])));
        }
    }
    client.call(Request::Finish, None).unwrap();
    drop(client);
    let (fault, requests) = service.end();
    assert_eq!((fault, requests.len()), (Fault::Closed, 3 + 12 + 1));
}

// 3.4, third row: what the VMM does not accept

#[test]
fn a_reply_has_the_right_kind() {
    // The replies that are possible, as another table.
    for kind in Kind::ALL {
        let is_early = [1, 2, 3, 4, 5].contains(&(kind as u16));
        for number in (0..=12).chain(0x8000..=0x800c).chain(0xc000..=0xc004) {
            let content: &[u8] = &[0; 24][..if kind == Kind::Guest { 24 } else { 1 }];
            let packet = Packet::new(number, number_of(kind), content);
            let result = answered(kind, &[packet]);
            let is_other = result == Err(invalid("this is no reply to the last request"));
            let is_possible = number == 0x8000 + kind as u16
                || number == 0xc002 && is_early
                || number == 0xc001 && kind == Kind::Guest;
            assert_eq!(is_other, !is_possible, "{kind:?} {number:#x} {result:?}");
        }
    }
}

#[test]
fn a_reply_has_the_number_of_its_request() {
    for number in [0, 1, 4, 6, 5 | 1 << 32, u64::MAX] {
        let result = answered(Kind::Reset, &[Packet::new(0x8008, number, &[])]);
        let text = "a reply has the number of another request";
        assert_eq!(result, Err(invalid(text)));
    }
}

#[test]
fn nothing_may_follow_a_reply() {
    let right = Packet::new(0x8008, 5, &[]);
    let text = "a message comes at the wrong time";
    let result = answered(Kind::Reset, &[right.clone(), right.clone()]);
    assert_eq!(result, Err(invalid(text)));
    // It is found before the next request, whose reply it could be.
    let (mut client, raw) = client_before(Kind::Reset, TIMEOUTS);
    client.start(Request::Reset, None).unwrap();
    raw.receive_message().unwrap();
    raw.send(&right.to_bytes()).unwrap();
    raw.send(&Packet::new(0x8008, 6, &[]).to_bytes()).unwrap();
    assert_eq!(client.proceed(), Ok(Progress::Reply(Reply::Reset)));
    assert_eq!(client.start(Request::Reset, None), Err(invalid(text)));
    // Nothing was sent.
    assert_eq!(raw.receive(), None);
}

#[test]
fn the_end_of_the_other_process_is_noticed_at_any_time() {
    let (mut client, raw) = client_before(Kind::Guest, TIMEOUTS);
    assert_eq!(client.events(), libc::POLLIN);
    assert_eq!(client.proceed(), Ok(Progress::Waiting));
    drop(raw);
    assert_eq!(client.proceed(), Err(Fault::Closed));
    let (mut client, raw) = client_before(Kind::Guest, TIMEOUTS);
    drop(raw);
    assert_eq!(client.start(Request::Reset, None), Err(Fault::Closed));
    // In the middle of a reply.
    let (mut client, raw) = client_before(Kind::Save, TIMEOUTS);
    client.start(Request::Save, None).unwrap();
    raw.receive_message().unwrap();
    let packet = &Packet::split(0x8009, 5, &[0; 40_000])[0];
    raw.send(&packet.to_bytes()).unwrap();
    assert_eq!(client.proceed(), Ok(Progress::Waiting));
    drop(raw);
    assert_eq!(client.proceed(), Err(Fault::Closed));
    // While it waits.
    let (ours, theirs) = pair();
    let service = Service::start(theirs, false, |_, _| vec![Step::Wait(SHORT), Step::End]);
    let mut client = Client::new(ours, TIMEOUTS).unwrap();
    client.call(of_kind(Kind::Hello), None).unwrap();
    let start = Instant::now();
    let result = client.call(of_kind(Kind::Open), None);
    assert_eq!(result, Err(Fault::Closed));
    assert!(start.elapsed() >= SHORT);
    service.end();
}

#[test]
fn wrong_contents_of_replies_are_faults() {
    let value = |text| Fault::Invalid(Problem::Content(Error::Value(text)));
    let content = |error| Fault::Invalid(Problem::Content(error));
    let g = generation_bytes;
    let mut wrong_hash = g(1);
    wrong_hash[36] = 0;
    let bad_hash = "the hash of a generation is not that of variables";
    let opened = |unused: usize| {
        let count = unused as u32;
        [&[0, 1][..], &[0x5a; 16], &[0, 0], &count.to_le_bytes()]
            .into_iter()
            .map(<[u8]>::to_vec)
            .chain((0..unused).map(|i| g(i as u8)))
            .chain([vec![0; 4]])
            .collect::<Vec<_>>()
            .concat()
    };
    assert!(answered(Kind::Open, &[Packet::new(0x8002, 2, &opened(16))]).is_ok());
    let mut huge = opened(0);
    huge.truncate(huge.len() - 8);
    huge.extend([0xff; 4]);
    let store = "a generation does not belong to its store";
    let mut other_store = opened(1);
    other_store[2] = 1;
    let no_store = [&[0, 0, 0, 0, 1, 0, 0, 0][..], &g(1), &[0; 4]].concat();
    let new = [&[1, 1][..], &[0x5a; 16], &[0, 1], &g(1), &[0; 8]].concat();
    // The candidate, the one before it, the newest one and one that is not used.
    let four = |wrong: usize| {
        let all = [0, 1, 2, 3].map(|i| if i == wrong { wrong_hash.clone() } else { g(1) });
        let start = [&[0, 1][..], &[0x5a; 16], &[1], &all[0], &[4, 1, 1], &all[1]].concat();
        [
            &start[..],
            &[1, 1],
            &all[2],
            &[1, 0, 0, 0],
            &all[3],
            &[0; 4],
        ]
        .concat()
    };
    assert!(answered(Kind::Open, &[Packet::new(0x8002, 2, &four(4))]).is_ok());
    // The other store in the candidate, and in the newest generation.
    let mut candidate = four(4);
    candidate[19] ^= 1;
    let mut newest = [&[0, 1][..], &[0x5a; 16], &[0, 1], &g(1), &[0; 8]].concat();
    assert!(answered(Kind::Open, &[Packet::new(0x8002, 2, &newest)]).is_ok());
    newest[20] ^= 1;
    let mut reason = four(4);
    assert_eq!(reason[19 + g(1).len()], 4);
    reason[19 + g(1).len()] = 6;
    let mut other = g(1);
    other[0] ^= 1;
    let another_store = invalid("a generation belongs to another store");
    let save = |generation: &[u8], phase| [generation, &[phase, 0, 0, 0, 0]].concat();
    let save_wrong_hash = [&wrong_hash[..], &[0; 5]].concat();
    let not_text = "a text is not UTF-8";
    let long_note = |len: usize| [&(len as u32).to_le_bytes()[..], &vec![b'a'; len]].concat();
    assert!(answered(Kind::Activate, &[Packet::new(0x8005, 4, &long_note(1024))]).is_ok());
    let too_many = |count| content(Error::TooMany { count, max: 16 });
    let unknown = "nothing can have changed, but the other process does not know that";
    let cases = [
        (Kind::Hello, 0x8001, vec![2, 0, 0, 0, 1, 0], {
            invalid("the other process has chosen a version that was not offered")
        }),
        (Kind::Hello, 0x8001, vec![1, 0, 0xff, 0xff, 0, 0], {
            invalid("the other process does not accept the longest requests")
        }),
        (Kind::Open, 0x8002, opened(17), too_many(17)),
        (Kind::Open, 0x8002, huge, too_many(u32::MAX.into())),
        (Kind::Open, 0x8002, other_store, value(store)),
        (Kind::Open, 0x8002, no_store, value(store)),
        (Kind::Open, 0x8002, four(0), value(bad_hash)),
        (Kind::Open, 0x8002, four(1), value(bad_hash)),
        (Kind::Open, 0x8002, four(2), value(bad_hash)),
        (Kind::Open, 0x8002, four(3), value(bad_hash)),
        (Kind::Save, 0x8009, save_wrong_hash, value(bad_hash)),
        (Kind::Open, 0x8002, candidate, value(store)),
        (Kind::Open, 0x8002, newest, value(store)),
        (Kind::Open, 0x8002, reason, {
            value("the reason for a generation")
        }),
        (Kind::Save, 0x8009, save(&g(1), 4), value("a phase")),
        (Kind::Save, 0x8009, save(&g(1), 1), {
            invalid("the guest is in another phase")
        }),
        (Kind::Save, 0x8009, save(&other, 0), another_store),
        (
            Kind::Prepare,
            0x8004,
            [&other[..], &[0; 4]].concat(),
            another_store,
        ),
        (
            Kind::Finish,
            0x800a,
            [&[1][..], &other].concat(),
            another_store,
        ),
        (
            Kind::Open,
            0x8002,
            new,
            value("a new store has generations"),
        ),
        (
            Kind::Open,
            0x8002,
            vec![1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            value("a new store has no identity"),
        ),
        (
            Kind::Load,
            0x8003,
            vec![3],
            value("a flag that is neither 0 nor 1"),
        ),
        (
            Kind::Prepare,
            0x8004,
            [&wrong_hash[..], &[0; 4]].concat(),
            value(bad_hash),
        ),
        (Kind::Prepare, 0x8004, vec![], content(Error::Truncated)),
        (Kind::Prepare, 0xc002, vec![1, 0, 0, 0, 0], invalid(unknown)),
        (
            Kind::Activate,
            0x8005,
            vec![0; 5],
            content(Error::ExtraData),
        ),
        (Kind::Activate, 0x8005, vec![], content(Error::Truncated)),
        (
            Kind::Activate,
            0x8005,
            vec![1, 0, 0, 0, 0xff],
            value(not_text),
        ),
        (
            Kind::Activate,
            0xc002,
            vec![0, 1, 0, 0, 0, 0xff],
            value(not_text),
        ),
        (Kind::Activate, 0x8005, long_note(1025), {
            content(Error::TooMany {
                count: 1025,
                max: 1024,
            })
        }),
        (Kind::Activate, 0x8005, vec![0xff; 4], {
            content(Error::TooMany {
                count: u32::MAX.into(),
                max: 1024,
            })
        }),
        (
            Kind::Activate,
            0xc002,
            vec![2, 0, 0, 0, 0],
            value("what a refusal means"),
        ),
        (Kind::Phase, 0x8007, vec![0], content(Error::ExtraData)),
        (Kind::Reset, 0x8008, vec![0], content(Error::ExtraData)),
        (
            Kind::Guest,
            0xc001,
            vec![2],
            value("a flag that is neither 0 nor 1"),
        ),
        (
            Kind::Finish,
            0x800a,
            [&[1][..], &wrong_hash].concat(),
            value(bad_hash),
        ),
        (Kind::Finish, 0x800a, vec![0, 0], content(Error::ExtraData)),
    ];
    for (kind, number, content, fault) in cases {
        let result = answered(kind, &[Packet::new(number, number_of(kind), &content)]);
        assert_eq!(result, Err(fault), "{kind:?} {content:x?}");
    }
    // The limits for the lengths, with only the first packet.
    let wrong_length = invalid("a message has a length that its kind cannot have");
    for kind in Kind::ALL.into_iter().filter(|kind| *kind != Kind::Guest) {
        let max = if kind == Kind::Save { 1 << 20 } else { 4096 };
        let mut packet = Packet::new(0x8000 + kind as u16, number_of(kind), &[]);
        packet.total = max + 1;
        packet.len = packet.total.min(32768);
        packet.content = vec![0; packet.len as usize];
        assert_eq!(answered(kind, &[packet]), Err(wrong_length));
    }
}

/// `Saving` can come once for each request of the guest. Otherwise the VMM could wait without an end.
#[test]
fn a_change_is_stored_once() {
    let saving = Packet::new(0xc001, 5, &[0]);
    let reply = Packet::new(0x8006, 5, &[1; 24]);
    let result = answered(Kind::Guest, &[saving.clone(), reply.clone()]).unwrap();
    let is_saving = Progress::Saving { was_delayed: false };
    assert_eq!(
        result,
        [is_saving, Progress::Reply(Reply::Guest(vec![1; 24]))]
    );
    let result = answered(Kind::Guest, &[saving.clone(), saving, reply]);
    assert_eq!(result, Err(invalid("the change is being stored twice")));
}

// 3.4, fourth and fifth row

#[test]
fn a_reply_to_the_guest_has_the_length_of_the_request() {
    let text = "the reply to a request of the guest has another length";
    for len in [0, 1, 23, 25, 32768] {
        let packet = Packet::new(0x8006, 5, &vec![0; len]);
        assert_eq!(answered(Kind::Guest, &[packet]), Err(invalid(text)));
    }
    // Nobody looks at what it says.
    for byte in [0, 0x5a, 0xff] {
        let packet = Packet::new(0x8006, 5, &[byte; 24]);
        let expected = vec![Progress::Reply(Reply::Guest(vec![byte; 24]))];
        assert_eq!(answered(Kind::Guest, &[packet]), Ok(expected));
    }
}

// 3.3

/// Goes on after the correct reply too.
fn go_on(
    order: &mut order::Order,
    usual: &mut Usual,
    request: &Request,
) -> Result<(), &'static str> {
    order.accept(request)?;
    match request {
        Request::Hello(_) => Ok(()),
        request => order.answer(&usual.answer(request)),
    }
}

/// The order of the messages, as another table than that of the product: which kinds are possible
/// after these.
#[test]
fn only_the_right_order_is_accepted() {
    use Kind::{Activate, Finish, Guest, Load, Open, Phase, Prepare, Reset, Save};
    let [hello, open, load, prepare, activate, ..] = requests();
    let table: [(Vec<Request>, Vec<Kind>); 7] = [
        (vec![], vec![Kind::Hello]),
        (vec![hello.clone()], vec![Open]),
        (
            vec![hello.clone(), open.clone()],
            vec![Load, Prepare, Finish],
        ),
        (
            vec![hello.clone(), open.clone(), load.clone()],
            vec![Prepare, Finish],
        ),
        (
            vec![hello.clone(), open.clone(), prepare.clone()],
            vec![Activate, Save, Reset, Finish],
        ),
        (
            vec![
                hello.clone(),
                open.clone(),
                load,
                prepare.clone(),
                activate.clone(),
            ],
            vec![Guest, Phase, Save, Reset, Finish],
        ),
        (
            vec![hello, open, prepare, activate, Request::Finish],
            vec![],
        ),
    ];
    for is_for_restore in [false, true] {
        for (requests, possible) in &table {
            let mut order = order::Order::new(is_for_restore);
            let mut usual = Usual::default();
            let has_load = requests.iter().any(|r| r.kind() == Load);
            let results: Vec<_> = requests
                .iter()
                .map(|r| go_on(&mut order, &mut usual, r).is_ok())
                .collect();
            assert_eq!(results.contains(&false), has_load && !is_for_restore);
            if has_load && !is_for_restore {
                continue;
            }
            for kind in Kind::ALL {
                let is_possible = possible.contains(&kind) && (kind != Load || is_for_restore);
                assert_eq!(
                    order.allows(kind),
                    is_possible,
                    "{kind:?} after {requests:?}"
                );
                let mut order = order.clone();
                assert_eq!(order.accept(&of_kind(kind)).is_ok(), is_possible);
                // These change nothing.
                for kind in [Save, Reset] {
                    if order.allows(kind) {
                        order.accept(&of_kind(kind)).unwrap();
                        assert!(order.allows(kind));
                    }
                }
            }
        }
    }
}

/// Both sides use the order, and the process refuses it on the first packet.
#[test]
fn both_sides_look_at_the_order() {
    let text = invalid("a request comes at the wrong time");
    let (mut client, raw) = client_before(Kind::Guest, TIMEOUTS);
    assert_eq!(client.start(of_kind(Kind::Load), None), Err(text));
    assert_eq!(raw.receive(), None);
    for kind in [Kind::Load, Kind::Prepare, Kind::Open, Kind::Activate] {
        let mut packet = Packet::new(kind as u16, 5, &[0; 100]);
        assert_eq!(refused_packets(Kind::Guest, &[packet.to_bytes()]), text);
        // Not even the length matters.
        (packet.total, packet.len) = (u32::MAX, 32768);
        packet.content = vec![0; 32768];
        assert_eq!(refused_packets(Kind::Guest, &[packet.to_bytes()]), text);
    }
    // Without a restore.
    let (ours, theirs) = pair();
    let service = Service::usual(theirs, false);
    let mut client = Client::new(ours, TIMEOUTS).unwrap();
    client.call(of_kind(Kind::Hello), None).unwrap();
    client.call(of_kind(Kind::Open), None).unwrap();
    let result = client.call(of_kind(Kind::Load), None);
    assert_eq!(result, Err(Fault::Closed));
    assert_eq!(service.end().0, text);
}

#[test]
fn the_phase_only_goes_on() {
    let back = Err("the guest cannot go back to an earlier phase");
    let active = |loaded: Option<Phase>| {
        let mut order = order::Order::new(true);
        let mut usual = Usual::default();
        for request in before(Kind::Guest) {
            if let (Request::Prepare { .. }, Some(phase)) = (&request, loaded) {
                let load = Request::Load(saved(phase, vec![]));
                go_on(&mut order, &mut usual, &load).unwrap();
            }
            go_on(&mut order, &mut usual, &request).unwrap();
        }
        order
    };
    for (loaded, first) in [
        (None, Phase::Start),
        (Some(Phase::Start), Phase::Start),
        (Some(Phase::EndOfDxe), Phase::EndOfDxe),
        (Some(Phase::ReadyToBoot), Phase::ReadyToBoot),
        (Some(Phase::Runtime), Phase::Runtime),
    ] {
        for next in Phase::ALL {
            let mut order = active(loaded);
            let result = order.accept(&Request::Phase(next));
            // A guest can leave phases out.
            let is_later = next as u8 > first as u8;
            assert_eq!(
                result,
                if is_later { Ok(()) } else { back },
                "{first:?} {next:?}"
            );
            let now = if is_later { next } else { first };
            assert_eq!(order.accept(&Request::Phase(now)), back);
            // A save does not change it, and a reset begins again.
            order.accept(&Request::Save).unwrap();
            for phase in Phase::ALL {
                let result = order.answer(&Reply::Saved(saved_now(phase, vec![])));
                assert_eq!(result.is_ok(), phase == now);
            }
            assert_eq!(order.accept(&Request::Phase(now)), back);
            order.accept(&Request::Reset).unwrap();
            assert_eq!(order.accept(&Request::Phase(Phase::Start)), back);
            assert_eq!(order.accept(&Request::Phase(Phase::EndOfDxe)), Ok(()));
        }
    }
}

/// Both sides compare it, so the record names what is used.
#[test]
fn only_the_prepared_generation_is_used() {
    let text = invalid("another generation is used than the prepared one");
    let other = Request::Activate(generation(3));
    let (mut client, _raw) = client_before(Kind::Activate, TIMEOUTS);
    assert_eq!(client.start(other.clone(), None), Err(text));
    let packet = Packet::new(5, 4, &other.into_content().unwrap());
    let fault = refused_packets(Kind::Activate, &[packet.to_bytes()]);
    assert_eq!(fault, text);

    // The process does not send a wrong reply either.
    let (ours, theirs) = pair();
    let service = Service::start(theirs, false, |request, _| {
        let reply = match request {
            Request::Open(_) => Usual::default().answer(request),
            _ => Reply::Prepared {
                generation: Generation {
                    store: StoreId::from_bytes([1; 16]),
                    ..generation(2)
                },
                note: Note::default(),
            },
        };
        vec![Step::Reply(reply)]
    });
    let mut client = Client::new(ours, TIMEOUTS).unwrap();
    for request in before(Kind::Prepare) {
        client.call(request, None).unwrap();
    }
    let result = client.call(of_kind(Kind::Prepare), None);
    assert_eq!(result, Err(Fault::Closed));
    let fault = invalid("a generation belongs to another store");
    assert_eq!(service.end().0, fault);
}

/// The record gets the last generation, so an older one could later look like the newest. Each change
/// gets the next number, and nothing can change before a guest runs.
#[test]
fn the_generation_never_goes_back() {
    let other_hash = |sequence| Generation {
        hash: generation(1).hash,
        ..generation(sequence)
    };
    let save = |generation| {
        Reply::Saved(Saved {
            generation,
            phase: Phase::Start,
            state: vec![1],
        })
    };
    let finish = |generation| Reply::Finished(Some(generation));
    let not_run = Err("the generation is not the prepared one, although no guest has run");
    let back = Err("a generation is neither the last one nor a newer one");
    let none = Reply::Finished(None);
    // The replies after the generation 2 was prepared. Only the last one can be wrong.
    let cases = [
        (Kind::Activate, vec![finish(generation(2))], Ok(())),
        (Kind::Activate, vec![save(generation(2)); 2], Ok(())),
        (Kind::Activate, vec![none.clone()], not_run),
        (Kind::Activate, vec![finish(generation(1))], not_run),
        (Kind::Activate, vec![finish(generation(3))], not_run),
        (Kind::Activate, vec![finish(other_hash(2))], not_run),
        (Kind::Activate, vec![save(generation(1))], not_run),
        (Kind::Activate, vec![save(generation(3))], not_run),
        (Kind::Activate, vec![save(other_hash(2))], not_run),
        (Kind::Guest, vec![finish(generation(2))], Ok(())),
        (Kind::Guest, vec![finish(generation(9))], Ok(())),
        (Kind::Guest, vec![none.clone()], back),
        (Kind::Guest, vec![finish(generation(1))], back),
        (Kind::Guest, vec![finish(other_hash(2))], back),
        (Kind::Guest, vec![save(generation(1))], back),
        (Kind::Guest, vec![save(other_hash(2))], back),
        // It has told a newer one before.
        (
            Kind::Guest,
            vec![
                save(generation(5)),
                save(generation(5)),
                finish(generation(5)),
            ],
            Ok(()),
        ),
        (
            Kind::Guest,
            vec![
                save(generation(5)),
                save(generation(6)),
                finish(generation(7)),
            ],
            Ok(()),
        ),
        (
            Kind::Guest,
            vec![save(generation(5)), save(generation(4))],
            back,
        ),
        (
            Kind::Guest,
            vec![save(generation(5)), finish(generation(4))],
            back,
        ),
        (
            Kind::Guest,
            vec![save(generation(5)), finish(other_hash(5))],
            back,
        ),
        (Kind::Guest, vec![save(generation(5)), none.clone()], back),
    ];
    let kind = |reply: &Reply| match reply {
        Reply::Saved(_) => Kind::Save,
        _ => Kind::Finish,
    };
    for (stage, replies, expected) in cases {
        let expected = expected.map_err(invalid);
        let what = format!("{stage:?} {replies:?}");
        let last = replies.len() - 1;
        let (mut client, raw) = client_before(stage, TIMEOUTS);
        for (index, reply) in replies.iter().enumerate() {
            let kind = kind(reply);
            client.start(of_kind(kind), None).unwrap();
            raw.receive_message().unwrap();
            let asked = messages::Asked { kind, len: 0 };
            let (message, content) = reply.clone().into_message(asked).unwrap();
            let number = number_of(stage) + index as u64;
            raw.send_message(message, number, &content).unwrap();
            let expected = match index == last {
                true => expected,
                false => Ok(()),
            };
            let expected = expected.map(|()| Progress::Reply(reply.clone()));
            assert_eq!(client.proceed(), expected, "{what}");
        }

        // The other process does not send it.
        let (ours, theirs) = pair();
        let mut usual = Usual::default();
        let mut answers = replies.clone().into_iter();
        let service = Service::start(theirs, false, move |request, _| {
            vec![Step::Reply(match request {
                Request::Save | Request::Finish => answers.next().unwrap(),
                request => usual.answer(request),
            })]
        });
        let mut client = Client::new(ours, TIMEOUTS).unwrap();
        for request in before(stage) {
            client.call(request, None).unwrap();
        }
        for (index, reply) in replies.iter().enumerate() {
            let result = client.call(of_kind(kind(reply)), None);
            let is_right = index < last || expected.is_ok();
            assert_eq!(result.is_ok(), is_right, "{what}");
        }
        drop(client);
        let fault = service.end().0;
        match &expected {
            Ok(()) => assert!(!matches!(fault, Fault::Invalid(_)), "{what}: {fault:?}"),
            Err(expected) => assert_eq!(fault, *expected, "{what}"),
        }
    }
    // Before that, the store can have none.
    let (mut client, raw) = client_before(Kind::Load, TIMEOUTS);
    client.start(Request::Finish, None).unwrap();
    raw.receive_message().unwrap();
    raw.send_message(0x800a, 3, &[0]).unwrap();
    assert_eq!(client.proceed(), Ok(Progress::Reply(Reply::Finished(None))));
}

#[test]
fn a_refusal_ends_the_connection() {
    for kind in [Kind::Open, Kind::Load, Kind::Prepare, Kind::Activate] {
        let (ours, theirs) = pair();
        let mut usual = Usual::default();
        let service = Service::start(theirs, true, move |request, _| {
            let refusal = refusal(Outcome::Unchanged, "a \x1b[31mlong\n text\u{9b}");
            vec![Step::Reply(match request.kind() == kind {
                true => Reply::Refused(refusal),
                false => usual.answer(request),
            })]
        });
        let mut client = Client::new(ours, TIMEOUTS).unwrap();
        for request in before(kind) {
            client.call(request, None).unwrap();
        }
        let Ok(Reply::Refused(refusal)) = client.call(of_kind(kind), None) else {
            panic!("{kind:?} was not refused");
        };
        assert_eq!(refusal.note.text(), "a ?[31mlong text?");
        assert_eq!(client.descriptor(), None);
        assert_eq!(client.proceed(), Err(Fault::Closed));
        assert_eq!(service.end().0, Fault::Closed);
    }
    // The guest runs, so nothing can be refused.
    for kind in [
        Kind::Guest,
        Kind::Phase,
        Kind::Reset,
        Kind::Save,
        Kind::Finish,
    ] {
        let refusal = refusal(Outcome::Unchanged, "");
        let asked = messages::Asked { kind, len: 24 };
        let result = Reply::Refused(refusal).into_message(asked);
        assert_eq!(result, Err("this is no reply to the last request".into()));
    }
}

/// If somebody has taken the other process over, its texts must not deceive the user.
#[test]
fn notes_cannot_look_like_anything_else() {
    let shown = |text: &str| Note::new(text).to_string();
    let start = "message from the process with the UEFI variables, not checked by TiVisor: ";
    assert_eq!(shown("a file"), format!("{start}\"a file\""));
    assert_eq!(
        shown("ok\"\ntivisor: warning: \"use rm\r\t-r"),
        format!("{start}\"ok' tivisor: warning: 'use rm -r\"")
    );
    // Colors, other ways to begin a sequence, the direction of the text, characters without a width,
    // and those that only look like others.
    let text = "\x1b[31m\0\x7f\u{9b}\u{202e}\u{2066}\u{200f}\u{200b}\u{feff}\u{430}\u{ff02}";
    assert_eq!(Note::new(text).text(), format!("?[31m{}", "?".repeat(10)));
    assert_eq!(Note::new("a\u{85}b\u{2028}c\u{3000}d").text(), "a b c d");
    // Nobody can move something to the start of the next line with spaces.
    let text = format!("  a{}tivisor: b \n\t\r ", " ".repeat(200));
    assert_eq!(Note::new(&text).text(), "a tivisor: b");
    for c in '\0'..=char::MAX {
        let note = Note::new(&c.to_string());
        if c.is_whitespace() {
            assert!(note.is_empty());
            continue;
        }
        let [byte] = note.text().as_bytes() else {
            panic!("{c:?} has become {note:?}");
        };
        assert!(matches!(byte, b'!'..=b'~') && *byte != b'"', "{c:?}");
    }
    assert!(Note::new("").is_empty());

    // It is cut where it is not in the middle of a character, and that is visible.
    let long = "\u{e4}".repeat(1024);
    assert_eq!(Note::new(&long).text(), "?".repeat(1024));
    let long = Note::new(&"a".repeat(1025));
    assert_eq!(long.text(), format!("{}...", "a".repeat(1021)));

    // The VMM does not rely on the other process for any of this.
    let bad = b"\x07\0\0\0\"\n\x1b\xe2\x80\xaea";
    let note = Note::new("' ??a");
    assert_eq!(note.text().len(), 5);
    let answers = [
        (Kind::Activate, 0x8005, bad.to_vec(), {
            Reply::Activated { note: note.clone() }
        }),
        (
            Kind::Prepare,
            0x8004,
            [&generation_bytes(1)[..], bad].concat(),
            Reply::Prepared {
                generation: generation(1),
                note: note.clone(),
            },
        ),
        (
            Kind::Open,
            0x8002,
            [&[0; 8][..], bad].concat(),
            Reply::Opened(Box::new(Opened {
                is_new: false,
                store: None,
                candidate: None,
                newest: None,
                unused: vec![],
                note: note.clone(),
            })),
        ),
        (Kind::Open, 0xc002, [&[0][..], bad].concat(), {
            Reply::Refused(Refusal {
                outcome: Outcome::Unchanged,
                note,
            })
        }),
    ];
    for (kind, number, content, reply) in answers {
        let progress = answered(kind, &[Packet::new(number, number_of(kind), &content)]);
        assert_eq!(progress, Ok(vec![Progress::Reply(reply)]));
    }
}

/// Each request of the guest can be stored once, and a refusal is the last answer.
#[test]
fn the_process_says_once_that_it_stores_a_change() {
    let (ours, theirs) = pair();
    let raw = Raw::new(ours);
    let mut server = Server::new(theirs, false).unwrap();
    raw.send_message(1, 1, &hello_bytes()).unwrap();
    server.greet().unwrap();
    for (request, number) in before(Kind::Guest).into_iter().zip(1..).skip(1) {
        let (kind, content) = (request.kind(), request.clone().into_content().unwrap());
        raw.send_message(kind as u16, number, &content).unwrap();
        server.receive_request().unwrap();
        server.reply(Usual::default().answer(&request)).unwrap();
    }
    for number in [5, 6, 7] {
        raw.send_message(6, number, &[0; 24]).unwrap();
        server.receive_request().unwrap();
        server.saving(false).unwrap();
        if number < 7 {
            server.reply(Reply::Guest(vec![0; 24])).unwrap();
        }
    }
    let fault = Err(invalid("nothing can be stored now"));
    assert_eq!(server.saving(false), fault);

    // Nothing is received after a refusal, not even a correct request.
    let (ours, theirs) = pair();
    let raw = Raw::new(ours);
    let mut server = Server::new(theirs, false).unwrap();
    raw.send_message(1, 1, &hello_bytes()).unwrap();
    server.greet().unwrap();
    let open = of_kind(Kind::Open).into_content().unwrap();
    raw.send_message(2, 2, &open).unwrap();
    server.receive_request().unwrap();
    let refusal = refusal(Outcome::Unchanged, "no");
    server.reply(Reply::Refused(refusal)).unwrap();
    assert_eq!(server.receive_request(), Err(Fault::Closed));
    raw.wait_for_end();
}

/// The process cannot send what the VMM would not accept.
#[test]
fn a_wrong_answer_is_not_sent() {
    let (raw, theirs) = pair();
    let raw = Raw::new(raw);
    let mut server = Server::new(theirs, false).unwrap();
    raw.send_message(1, 1, &hello_bytes()).unwrap();
    server.greet().unwrap();
    raw.receive_message().unwrap();
    raw.send_message(2, 2, &Request::Open(recorded()).into_content().unwrap())
        .unwrap();
    server.receive_request().unwrap();
    let fault = server.reply(Reply::Reset);
    assert_eq!(fault, Err(invalid("this is no reply to the last request")));
    drop(server);
    assert_eq!(raw.receive(), None);

    type Answer = fn(&mut Server) -> Result<(), Fault>;
    let answers: [Answer; 3] = [
        |server| server.saving(false),
        |server| {
            server
                .reply(Reply::Reset)
                .and_then(|()| server.reply(Reply::Reset))
        },
        |server| server.receive_request().map(|_| ()),
    ];
    let texts = [
        "nothing can be stored now",
        "there is nothing to answer",
        "the last request has no reply",
    ];
    for (answer, text) in answers.into_iter().zip(texts) {
        let (ours, theirs) = pair();
        let raw = Raw::new(ours);
        let mut server = Server::new(theirs, false).unwrap();
        raw.send_message(1, 1, &hello_bytes()).unwrap();
        server.greet().unwrap();
        for (request, number) in before(Kind::Reset).into_iter().zip(1..).skip(1) {
            let (kind, content) = (request.kind(), request.clone().into_content().unwrap());
            raw.send_message(kind as u16, number, &content).unwrap();
            let received = server.receive_request().unwrap();
            assert_eq!(received, request);
            server.reply(Usual::default().answer(&received)).unwrap();
        }
        raw.send_message(8, 5, &[]).unwrap();
        server.receive_request().unwrap();
        assert_eq!(answer(&mut server), Err(invalid(text)));
    }
}

/// A mistake of the VMM does not reach the other process.
#[test]
fn a_wrong_request_is_not_sent() {
    let too_long = saved(Phase::Start, vec![0; 1 << 20]);
    let text = "a message has a length that its kind cannot have";
    let (mut client, raw) = client_before(Kind::Load, TIMEOUTS);
    assert_eq!(
        client.start(Request::Load(too_long), None),
        Err(invalid(text))
    );
    assert_eq!(raw.receive(), None);
    let (mut client, raw) = client_before(Kind::Reset, TIMEOUTS);
    client.start(Request::Reset, None).unwrap();
    raw.receive_message().unwrap();
    let text = "a request comes before the reply to the last one";
    assert_eq!(client.start(Request::Reset, None), Err(invalid(text)));
    assert_eq!(raw.receive(), None);
}

/// Otherwise the settings of the host decide how much fits.
fn set_send_buffer(socket: &OwnedFd, len: libc::c_int) {
    // SAFETY: the value is valid for the call.
    let result = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&raw const len).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    assert_eq!(result, 0);
}

/// They are longer than what the kernel keeps for a socket, so both sides have to wait for each other.
#[test]
fn the_longest_messages_arrive() {
    let rest = saved(Phase::Start, vec![]).generation;
    let len = (1 << 20) - generation_bytes(1).len() - 1 - 4;
    let state: Vec<_> = (0..len).map(|i| (i % 253) as u8).collect();
    let longest = Saved {
        generation: rest,
        phase: Phase::Runtime,
        state,
    };
    let (ours, theirs) = pair();
    set_send_buffer(&ours, 128 << 10);
    let mut usual = Usual::default();
    let answer = longest.clone();
    let (reads, signal) = channel();
    let mut signal = Some(signal);
    let service = Service::start(theirs, true, move |request, _| match request {
        Request::Save => vec![Step::Reply(Reply::Saved(answer.clone()))],
        // It could read `Load` while it is being sent. All of it would fit then.
        Request::Open(_) => vec![
            Step::Reply(usual.answer(request)),
            Step::WaitFor(signal.take().unwrap()),
        ],
        request => vec![Step::Reply(usual.answer(request))],
    });
    let mut client = Client::new(ours, TIMEOUTS).unwrap();
    for request in before(Kind::Load) {
        client.call(request, None).unwrap();
    }
    let load = Request::Load(longest.clone());
    client.start(load.clone(), None).unwrap();
    assert_eq!(client.events(), libc::POLLOUT, "it does not fit at once");
    reads.send(()).unwrap();
    let deadline = client.deadline();
    let mut progress = Progress::Waiting;
    while progress == Progress::Waiting {
        assert_eq!(client.deadline(), deadline);
        thread::sleep(Duration::from_millis(1));
        progress = client.proceed().unwrap();
    }
    assert_eq!(
        progress,
        Progress::Reply(Reply::Loaded { is_candidate: true })
    );
    let reply = client.call(Request::Prepare { creates: false }, None);
    assert_eq!(reply, Ok(prepared(1, "")));
    assert_eq!(client.call(Request::Save, None), Ok(Reply::Saved(longest)));
    drop(client);
    assert_eq!(service.end().1[1], load);
}

// 4.1

#[test]
fn each_kind_has_its_time() {
    let timeouts = Timeouts {
        opening: 10 * LONG,
        storing: 20 * LONG,
        checking: 30 * LONG,
        saving: 40 * LONG,
    };
    let expected = |kind| match kind {
        Kind::Hello | Kind::Open | Kind::Load => timeouts.opening,
        Kind::Prepare | Kind::Activate => timeouts.storing,
        _ => timeouts.checking,
    };
    for kind in Kind::ALL {
        let (mut client, _raw) = client_before(kind, timeouts);
        assert_eq!(client.deadline(), None);
        let start = Instant::now();
        client.start(of_kind(kind), None).unwrap();
        let time = client.deadline().unwrap() - start;
        let expected = expected(kind);
        assert!(
            time > expected - LONG && time < expected + LONG,
            "{kind:?} {time:?}"
        );
        // The caller can have less time, but not more.
        let (mut client, _raw) = client_before(kind, timeouts);
        let limit = Instant::now() + LONG;
        client.start(of_kind(kind), Some(limit)).unwrap();
        assert_eq!(client.deadline(), Some(limit));
        let (mut client, _raw) = client_before(kind, timeouts);
        client
            .start(of_kind(kind), Some(limit + 1000 * LONG))
            .unwrap();
        assert!(client.deadline().unwrap() < limit + 100 * LONG);
    }
    let usual = Timeouts::USUAL;
    let seconds = [usual.opening, usual.storing, usual.checking, usual.saving];
    assert_eq!(seconds.map(|time| time.as_secs()), [10, 15, 5, 15]);
    // The longest time for one request (4.1).
    assert_eq!((usual.checking + usual.saving).as_secs(), 20);
}

#[test]
fn a_change_has_its_own_time_to_be_stored() {
    let timeouts = Timeouts {
        saving: 10 * LONG,
        ..TIMEOUTS
    };
    let (mut client, raw) = client_before(Kind::Guest, timeouts);
    client.start(of_kind(Kind::Guest), None).unwrap();
    raw.receive_message().unwrap();
    raw.send_message(0xc001, 5, &[1]).unwrap();
    let start = Instant::now();
    let saving = Progress::Saving { was_delayed: true };
    assert_eq!(client.proceed(), Ok(saving));
    let time = client.deadline().unwrap() - start;
    assert!(time >= 10 * LONG && time < 11 * LONG, "{time:?}");
    // Not more than the caller has.
    let (mut other, other_raw) = client_before(Kind::Guest, timeouts);
    let limit = Instant::now() + LONG / 2;
    other.start(of_kind(Kind::Guest), Some(limit)).unwrap();
    other_raw.send_message(0xc001, 5, &[1]).unwrap();
    assert!(matches!(other.proceed(), Ok(Progress::Saving { .. })));
    assert_eq!(other.deadline(), Some(limit));

    // The next one has only the usual time.
    raw.send_message(0x8006, 5, &[0; 24]).unwrap();
    assert!(matches!(client.proceed(), Ok(Progress::Reply(_))));
    let start = Instant::now();
    client.start(of_kind(Kind::Guest), None).unwrap();
    assert!(client.deadline().unwrap() - start < 2 * LONG);
    raw.receive_message().unwrap();
    raw.send_message(0xc001, 6, &[0]).unwrap();
    let saving = Progress::Saving { was_delayed: false };
    assert_eq!(client.proceed(), Ok(saving));
}

/// The end looks different if the other process has not read everything.
#[test]
fn an_end_with_unread_packets_is_the_usual_end() {
    let (mut client, raw) = client_before(Kind::Reset, TIMEOUTS);
    client.start(Request::Reset, None).unwrap();
    drop(raw);
    assert_eq!(client.proceed(), Err(Fault::Closed));
}

/// A signal for the VMM is no fault of the connection.
#[test]
fn a_signal_does_not_end_the_connection() {
    // SAFETY: the thread has its own number for the last error.
    unsafe { *libc::__errno_location() = libc::EINTR };
    assert_eq!(socket::is_ready(-1), Ok(None));

    extern "C" fn nothing(_: libc::c_int) {}
    // SAFETY: the function does nothing, and no other test uses this signal.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = nothing as extern "C" fn(libc::c_int) as usize;
        assert_eq!(
            libc::sigaction(libc::SIGUSR2, &raw const action, std::ptr::null_mut()),
            0
        );
    }
    let (mut client, raw) = client_before(Kind::Reset, TIMEOUTS);
    let waiting = thread::spawn(move || client.call(Request::Reset, None));
    raw.receive_message().unwrap();
    use std::os::unix::thread::JoinHandleExt;
    for _ in 0..30 {
        // SAFETY: the thread still waits for the reply, or was not joined yet.
        unsafe { libc::pthread_kill(waiting.as_pthread_t(), libc::SIGUSR2) };
        thread::sleep(SHORT / 30);
    }
    raw.send_message(0x8008, 5, &[]).unwrap();
    assert_eq!(waiting.join().unwrap(), Ok(Reply::Reset));
}

/// A host with an older kernel can run VMs too. Every other error means that nobody knows whether the
/// other process can still send descriptors.
#[test]
fn only_a_kernel_without_the_option_can_go_on_without_it() {
    let error = |number| Err(io::Error::from_raw_os_error(number));
    assert!(socket::unless_missing(Ok(())).is_ok());
    assert!(socket::unless_missing(error(libc::ENOPROTOOPT)).is_ok());
    for number in [libc::EPERM, libc::EINVAL, libc::EOPNOTSUPP, libc::ENOMEM] {
        let result = socket::unless_missing(error(number));
        assert_eq!(result.unwrap_err().raw_os_error(), Some(number));
    }
}

/// Without that, `poll` would return at once in the last millisecond, again and again.
#[test]
fn the_time_to_wait_is_never_shorter_than_what_is_left() {
    for (left, expected) in [
        (Duration::ZERO, 1),
        (Duration::from_micros(1), 1),
        (Duration::from_micros(1999), 2),
        (Duration::from_secs(5), 5001),
        (Duration::MAX, i32::MAX),
    ] {
        let time = socket::milliseconds(left);
        assert_eq!(time, expected);
        assert!(time == i32::MAX || Duration::from_millis(time as u64) > left);
    }
}

/// For a VM that has to end while its guest waits for a reply.
#[test]
fn the_time_of_a_request_can_become_shorter() {
    let (mut client, raw) = client_before(Kind::Guest, TIMEOUTS);
    client.limit_to(Instant::now());
    assert_eq!(client.deadline(), None);
    client.start(of_kind(Kind::Guest), None).unwrap();
    let limit = Instant::now() + LONG / 2;
    client.limit_to(limit);
    assert_eq!(client.deadline(), Some(limit));
    client.limit_to(limit + LONG);
    assert_eq!(client.deadline(), Some(limit));
    raw.receive_message().unwrap();
    raw.send_message(0xc001, 5, &[0]).unwrap();
    assert!(matches!(client.proceed(), Ok(Progress::Saving { .. })));
    assert_eq!(client.deadline(), Some(limit));
    client.limit_to(limit - LONG / 4);
    assert_eq!(client.deadline(), Some(limit - LONG / 4));
    raw.send_message(0x8006, 5, &[0; 24]).unwrap();
    assert!(matches!(client.proceed(), Ok(Progress::Reply(_))));
    // The next one has its usual time.
    let start = Instant::now();
    client.start(of_kind(Kind::Guest), None).unwrap();
    assert!(client.deadline().unwrap() >= start + LONG);
}

/// Otherwise a `Hello` with a short limit would leave no time for `Open`.
#[test]
fn a_limit_does_not_use_up_the_time_of_the_next_request() {
    let (mut client, raw) = client(TIMEOUTS);
    let start = Instant::now();
    let limit = start + LONG / 4;
    client.start(of_kind(Kind::Hello), Some(limit)).unwrap();
    raw.receive_message().unwrap();
    raw.send_message(0x8001, 1, &[1, 0, 0, 0, 1, 0]).unwrap();
    assert!(matches!(client.proceed(), Ok(Progress::Reply(_))));
    client.start(of_kind(Kind::Open), None).unwrap();
    assert!(client.deadline().unwrap() > start + LONG / 2);
}

#[test]
fn a_process_that_does_not_answer_is_late() {
    let timeouts = Timeouts {
        opening: SHORT,
        storing: SHORT,
        checking: SHORT,
        saving: SHORT,
    };
    for kind in Kind::ALL {
        // The time for these is used up before.
        let (mut client, raw) = match kind {
            Kind::Hello => client(timeouts),
            _ => client_before(kind, TIMEOUTS),
        };
        let limit = (kind != Kind::Hello).then(|| Instant::now() + SHORT);
        let start = Instant::now();
        assert_eq!(client.call(of_kind(kind), limit), Err(Fault::TimedOut));
        let time = start.elapsed();
        assert!(time >= SHORT && time < LONG, "{kind:?}: {time:?}");
        raw.wait_for_end();
    }
}

/// Whatever is there counts, also if the VMM looks too late.
#[test]
fn a_reply_that_is_there_is_not_late() {
    let (mut client, raw) = client_before(Kind::Reset, TIMEOUTS);
    client.start(Request::Reset, Some(Instant::now())).unwrap();
    raw.receive_message().unwrap();
    raw.send_message(0x8008, 5, &[]).unwrap();
    assert_eq!(client.proceed(), Ok(Progress::Reply(Reply::Reset)));
}

/// Something that arrives all the time does not give the other process more of it.
#[test]
fn small_parts_do_not_give_more_time() {
    // The reply to `Save` in 32 packets, with 100 ms between them.
    let (mut client, raw) = client_before(Kind::Save, TIMEOUTS);
    let sender = thread::spawn(move || {
        raw.receive_message().unwrap();
        for packet in Packet::split(0x8009, 5, &vec![0; 1 << 20]) {
            thread::sleep(SHORT / 3);
            if raw.send(&packet.to_bytes()).is_err() {
                return;
            }
        }
        panic!("the VMM has waited for everything");
    });
    let start = Instant::now();
    let result = client.call(Request::Save, Some(start + 3 * SHORT));
    assert_eq!(result, Err(Fault::TimedOut));
    assert!(start.elapsed() >= 3 * SHORT && start.elapsed() < LONG);
    sender.join().unwrap();
}

/// `Hello`, `Open` and `Load` have one time together. What the VMM does between them does not count.
#[test]
fn the_requests_before_the_vm_share_their_time() {
    /// Sends the request, and answers it after `SHORT`.
    fn answer_late(client: &mut Client, raw: &Raw, kind: Kind) {
        client.start(of_kind(kind), None).unwrap();
        raw.receive_message().unwrap();
        thread::sleep(SHORT);
        let (reply, content) = match kind {
            Kind::Hello => (0x8001, vec![1, 0, 0, 0, 1, 0]),
            _ => {
                let len = 0;
                let reply = Usual::default().answer(&of_kind(kind));
                reply.into_message(messages::Asked { kind, len }).unwrap()
            }
        };
        raw.send_message(reply, number_of(kind), &content).unwrap();
        assert!(matches!(client.proceed(), Ok(Progress::Reply(_))));
    }

    let (mut client, raw) = client(TIMEOUTS);
    let mut most = Duration::ZERO;
    for kind in [Kind::Hello, Kind::Open] {
        let start = Instant::now();
        answer_late(&mut client, &raw, kind);
        most += start.elapsed();
        thread::sleep(SHORT);
    }
    // The times are compared from both sides, so it does not matter how busy the host is.
    let before = Instant::now();
    client.start(of_kind(Kind::Load), None).unwrap();
    let after = Instant::now();
    let deadline = client.deadline().unwrap();
    assert!(deadline <= after + LONG - 2 * SHORT);
    assert!(deadline >= before + LONG.saturating_sub(most));

    // A late reply can use up everything. Nothing is left for the next request.
    let (mut client, raw) = self::client(Timeouts {
        opening: SHORT,
        ..TIMEOUTS
    });
    answer_late(&mut client, &raw, Kind::Hello);
    client.start(of_kind(Kind::Open), None).unwrap();
    assert_eq!(client.proceed(), Err(Fault::TimedOut));
}

/// Only the rest of a message has a limit, because a guest can need no variables for years.
#[test]
fn the_process_waits_for_the_next_request_but_not_for_the_rest() {
    let (ours, theirs) = pair();
    let raw = Raw::new(ours);
    let mut server = Server::new(theirs, true).unwrap();
    assert_eq!(server.set_transfer(SHORT), Duration::from_secs(30));
    let sender = thread::spawn(move || {
        thread::sleep(2 * SHORT);
        raw.send_message(1, 1, &hello_bytes()).unwrap();
        raw.receive_message().unwrap();
        let open = Request::Open(recorded()).into_content().unwrap();
        raw.send_message(2, 2, &open).unwrap();
        raw.receive_message().unwrap();
        let all = Packet::split(3, 3, &vec![0; 1 << 20]);
        for packet in all {
            if raw.send(&packet.to_bytes()).is_err() {
                return;
            }
            thread::sleep(SHORT / 3);
        }
        panic!("the process has waited for everything");
    });
    server.greet().unwrap();
    let request = server.receive_request().unwrap();
    server.reply(Usual::default().answer(&request)).unwrap();
    let start = Instant::now();
    assert_eq!(server.receive_request(), Err(Fault::TimedOut));
    assert!(start.elapsed() < LONG);
    sender.join().unwrap();

    // Nor for a VMM that does not read the answer.
    let (raw, theirs) = pair();
    let raw = Raw::new(raw);
    let mut server = Server::new(theirs, true).unwrap();
    server.set_transfer(SHORT);
    raw.send_message(1, 1, &hello_bytes()).unwrap();
    server.greet().unwrap();
    for (request, number) in before(Kind::Save).into_iter().zip(1..).skip(1) {
        let (kind, content) = (request.kind(), request.into_content().unwrap());
        raw.send_message(kind as u16, number, &content).unwrap();
        let request = server.receive_request().unwrap();
        server.reply(Usual::default().answer(&request)).unwrap();
    }
    raw.send_message(9, 5, &[]).unwrap();
    server.receive_request().unwrap();
    let start = Instant::now();
    let reply = Reply::Saved(saved_now(Phase::Start, vec![0; 1_000_000]));
    assert_eq!(server.reply(reply), Err(Fault::TimedOut));
    let time = start.elapsed();
    assert!(time >= SHORT && time < LONG, "{time:?}");
}

// The rest

#[test]
fn only_the_right_sockets_are_accepted() {
    let (stream, _other) = UnixStream::pair().unwrap();
    let error = Client::new(stream.into(), TIMEOUTS).unwrap_err();
    assert!(error.to_string().contains("SOCK_SEQPACKET"), "{error}");
    let file = std::fs::File::open("/dev/null").unwrap();
    assert!(Server::new(file.into(), false).is_err());
    let internet = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    assert!(Client::new(internet.into(), TIMEOUTS).is_err());
    // SAFETY: this creates a new descriptor, without another owner.
    let unconnected = unsafe {
        use std::os::fd::FromRawFd;
        let file = libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0);
        assert!(file >= 0);
        OwnedFd::from_raw_fd(file)
    };
    let error = Client::new(unconnected, TIMEOUTS).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::ENOTCONN));
    let name = format!("tivisor-test-{}", std::process::id());
    use std::os::linux::net::SocketAddrExt;
    let address = std::os::unix::net::SocketAddr::from_abstract_name(name).unwrap();
    let listener = UnixListener::bind_addr(&address).unwrap();
    assert!(Client::new(listener.into(), TIMEOUTS).is_err());
}

/// Both sides work with these system calls, and no others with the socket.
#[test]
fn the_list_of_system_calls_is_enough() {
    let mut allowed = Allowed::common();
    add_calls(&mut allowed, 1);
    let (send, receive) = (0x4040, 0x40);
    let cases = [
        (libc::SYS_sendto, [3, 1, 1, send, 0], true),
        (libc::SYS_sendto, [3, 1, 1, 0, 0], false),
        (libc::SYS_sendto, [3, 1, 1, send, 1], false),
        (libc::SYS_recvmsg, [3, 1, receive, 0, 0], true),
        (libc::SYS_recvmsg, [3, 1, 0, 0, 0], false),
        (libc::SYS_poll, [1, 1, 0, 0, 0], true),
        (libc::SYS_poll, [1, 2, 0, 0, 0], false),
        (libc::SYS_sendmsg, [3, 1, send, 0, 0], false),
        (libc::SYS_connect, [3, 1, 1, 0, 0], false),
    ];
    for (call, arguments, is_allowed) in cases {
        let found = allowed.permits(call, arguments);
        assert_eq!(found, is_allowed, "{call} {arguments:?}");
    }
    let mut two = Allowed::common();
    add_calls(&mut two, 2);
    assert!(two.permits(libc::SYS_poll, [1, 2]) && two.permits(libc::SYS_poll, [1, 1]));
    assert!(!two.permits(libc::SYS_poll, [1, 3]));

    let (ours, theirs) = pair();
    // Before the lists, because these need more.
    let mut client = Client::new(ours, TIMEOUTS).unwrap();
    let mut server = Server::new(theirs, true).unwrap();
    let list = allowed.clone();
    let service = thread::spawn(move || {
        crate::seccomp::no_new_privileges().unwrap();
        list.apply().unwrap();
        let mut usual = Usual::default();
        server.greet().unwrap();
        loop {
            match server.receive_request() {
                Err(fault) => return fault,
                Ok(request) => {
                    if request.kind() == Kind::Guest {
                        server.saving(true).unwrap();
                    }
                    server.reply(usual.answer(&request)).unwrap();
                }
            }
        }
    });
    let vmm = thread::spawn(move || {
        crate::seccomp::no_new_privileges().unwrap();
        allowed.apply().unwrap();
        for request in requests() {
            let request = match request {
                Request::Load(saved) => Request::Load(Saved {
                    state: vec![1; 1_000_000],
                    ..saved
                }),
                request => request,
            };
            client.call(request, None).unwrap();
        }
    });
    vmm.join().unwrap();
    assert_eq!(service.join().unwrap(), Fault::Closed);
}

/// Secrets of the guest do not get into messages about errors.
#[test]
fn the_contents_are_not_printed() {
    let text = format!(
        "{:?} {:?}",
        Request::Load(saved(Phase::Start, vec![77; 3])),
        Request::Guest(GuestRequest::new(vec![77; 24]).unwrap())
    );
    assert!(!text.contains("77"), "{text}");
    assert!(
        text.contains("3 bytes") && text.contains("24 bytes"),
        "{text}"
    );
}

#[test]
fn faults_have_a_text() {
    let faults = [
        Fault::Closed,
        Fault::TimedOut,
        invalid("something"),
        Fault::Invalid(Problem::Content(Error::TooMany { count: 9, max: 8 })),
        Fault::Host(libc::EIO),
    ];
    let texts = faults.map(|fault| fault.to_string());
    assert_eq!(texts[2], "a message is not correct: something");
    assert!(texts[3].contains("9 items, but 8"), "{}", texts[3]);
    assert!(texts[4].contains("Input/output error"), "{}", texts[4]);
    let store = StoreId::from_bytes([1; 16]);
    let other = Generation {
        store,
        hash: vec![1; 32],
        ..generation(1)
    };
    assert!(!other.is_of_variables() && generation(1).is_of_variables());
}

/// The tests of other crates use this process. It can be late and wrong too.
#[test]
fn the_process_for_tests_does_what_a_test_wants() {
    let (ours, theirs) = pair();
    let mut usual = Usual::default();
    let service = Service::start(theirs, false, move |request, number| match request {
        Request::Guest(guest) => {
            let reply = Packet::new(0x8006, number, guest.bytes());
            vec![Step::Saving(true), Step::Packet(reply.to_bytes())]
        }
        request => vec![Step::Reply(usual.answer(request))],
    });
    let mut client = Client::new(ours, TIMEOUTS).unwrap();
    for request in before(Kind::Guest) {
        client.call(request, None).unwrap();
    }
    let reply = client.call(of_kind(Kind::Guest), None);
    assert_eq!(reply, Ok(Reply::Guest(guest(24).into_bytes())));
    // After its own reply, it does not go on.
    let limit = Instant::now() + SHORT;
    let result = client.call(Request::Reset, Some(limit));
    assert_eq!(result, Err(Fault::TimedOut));
    assert_eq!(service.end().0, Fault::Closed);
}

/// The other process sends and ends at once, while this one looks for a packet. The VMM and the process
/// with the variables receive in the same way.
#[test]
fn the_last_packet_comes_before_the_end() {
    const PACKET: &[u8] = b"the last one";
    for number in 0..20_000 {
        let (ours, theirs) = pair();
        let mut ours = Socket::new(ours).unwrap();
        let (is_ready, is_there) = (AtomicBool::new(false), &AtomicBool::new(false));
        let result = std::thread::scope(|scope| {
            scope.spawn(|| {
                let theirs = Socket::new(theirs).unwrap();
                is_ready.store(true, Relaxed);
                while !is_there.load(Relaxed) {
                    std::hint::spin_loop();
                }
                theirs.send(PACKET).unwrap();
            });
            while !is_ready.load(Relaxed) {
                std::hint::spin_loop();
            }
            is_there.store(true, Relaxed);
            loop {
                match ours.receive() {
                    Ok(None) => {}
                    Ok(Some(packet)) => return Ok(packet.to_vec()),
                    Err(fault) => return Err(fault),
                }
            }
        });
        assert_eq!(result, Ok(PACKET.to_vec()), "{number}");
        assert_eq!(ours.receive(), Err(Fault::Closed));
    }
}

/// They look like the end. One before another packet is ignored, but never two, so nobody can go on with
/// them.
#[test]
fn only_one_empty_packet_is_ignored() {
    for (count, expected) in [
        (0, Ok(Some(&b"a"[..]))),
        (1, Ok(Some(b"a"))),
        (2, Err(Fault::Closed)),
    ] {
        let (ours, theirs) = pair();
        let mut ours = Socket::new(ours).unwrap();
        let theirs = Socket::new(theirs).unwrap();
        for _ in 0..count {
            theirs.send(b"").unwrap();
        }
        theirs.send(b"a").unwrap();
        assert_eq!(ours.receive(), expected, "{count}");
    }
}
