//! Both sides, against packets that are written here again.

use std::thread;
use std::time::Duration;

use super::*;
use crate::variable_peer::{Raw, pair};
use crate::variables::socket::{SO_PASSRIGHTS, add_calls};
use crate::variables::{Client, Timeouts};

fn packet(kind: u16, number: u32, left: u32) -> Vec<u8> {
    let mut bytes = b"TiVkeep\0\x01\0".to_vec();
    bytes.extend(kind.to_le_bytes());
    bytes.extend(number.to_le_bytes());
    bytes.extend(left.to_le_bytes());
    bytes.extend([0; 4]);
    bytes
}

/// Sends a packet with these descriptors.
fn send_files(socket: &OwnedFd, bytes: &[u8], files: &[&OwnedFd]) -> io::Result<()> {
    let mut space = [0_u64; 16];
    let mut data = libc::iovec {
        iov_base: bytes.as_ptr().cast_mut().cast(),
        iov_len: bytes.len(),
    };
    // SAFETY: all fields can be zero. The space is aligned and large enough for the few descriptors.
    let sent = unsafe {
        let mut message: libc::msghdr = mem::zeroed();
        message.msg_iov = &raw mut data;
        message.msg_iovlen = 1;
        let len = size_of_val(files) as u32 / 2;
        message.msg_control = space.as_mut_ptr().cast();
        message.msg_controllen = libc::CMSG_SPACE(len) as usize;
        let header = libc::CMSG_FIRSTHDR(&raw const message);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(len) as usize;
        let place = libc::CMSG_DATA(header).cast::<RawFd>();
        for (index, file) in files.iter().enumerate() {
            place.add(index).write_unaligned(file.as_raw_fd());
        }
        libc::sendmsg(socket.as_raw_fd(), &raw const message, libc::MSG_NOSIGNAL)
    };
    match sent {
        -1 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

/// Whether nobody has the other end any more.
fn is_closed(socket: &OwnedFd) -> bool {
    let mut byte = 0_u8;
    let flags = libc::MSG_DONTWAIT;
    // SAFETY: there is room for one byte.
    unsafe { libc::recv(socket.as_raw_fd(), (&raw mut byte).cast(), 1, flags) == 0 }
}

fn soon() -> Instant {
    Instant::now() + Duration::from_secs(20)
}

fn sides() -> (RestartClient, RestartServer) {
    let (vmm, keep) = pair();
    (
        RestartClient::new(vmm).unwrap(),
        RestartServer::new(keep).unwrap(),
    )
}

#[test]
fn every_answer_arrives() {
    let (mut client, mut server) = sides();
    for number in 1..=3 {
        for kind in 2..=5 {
            assert!(!server.is_asked().unwrap());
            assert!(client.receive().unwrap().is_none());
            client.ask().unwrap();
            assert!(client.receive().unwrap().is_none());
            assert!(server.is_asked().unwrap());
            let (kept, sent) = pair();
            let left = number * 10 + u32::from(kind);
            let result = match kind {
                2 => Restart::Started(sent),
                3 => Restart::NoneLeft,
                4 => Restart::NotEnded,
                _ => Restart::NotStarted,
            };
            server.answer(Answer { result, left }).unwrap();
            let answer = client.wait(soon()).unwrap();
            assert_eq!(answer.left, left);
            assert_eq!(answer.result.kind(), kind);
            if let Restart::Started(socket) = answer.result {
                // The other process of this program is not started with it.
                // SAFETY: the call has no memory operand.
                let flags = unsafe { libc::fcntl(socket.as_raw_fd(), libc::F_GETFD) };
                assert_eq!(flags, libc::FD_CLOEXEC);
                assert!(!is_closed(&kept));
                drop(socket);
                assert!(is_closed(&kept));
            }
        }
    }
    server.close();
    assert_eq!(client.receive().unwrap_err(), Fault::Closed);
    assert_eq!(client.ask(), Err(Fault::Closed));
    assert_eq!((client.descriptor(), server.descriptor()), (None, None));
}

/// The VMM and `keep` can come from different installations only by mistake, but then it has to be noticed.
#[test]
fn the_packets_are_fixed() {
    let (vmm, keep) = pair();
    let mut client = RestartClient::new(vmm).unwrap();
    let raw = Raw::new(keep);
    for number in 1..=2 {
        client.ask().unwrap();
        assert_eq!(raw.receive().unwrap(), packet(1, number, 0));
        raw.send(&packet(3, number, 0x0102_0304)).unwrap();
        assert_eq!(client.wait(soon()).unwrap().left, 0x0102_0304);
    }

    let (vmm, keep) = pair();
    let mut server = RestartServer::new(keep).unwrap();
    let raw = Raw::new(vmm);
    for (index, result) in [Restart::NoneLeft, Restart::NotEnded, Restart::NotStarted]
        .into_iter()
        .enumerate()
    {
        let number = index as u32 + 1;
        raw.send(&packet(1, number, 0)).unwrap();
        assert!(server.is_asked().unwrap());
        server.answer(Answer { result, left: 7 }).unwrap();
        assert_eq!(raw.receive().unwrap(), packet(index as u16 + 3, number, 7));
    }
}

/// `keep` accepts nothing else than the next request.
#[test]
fn a_wrong_request_ends_the_connection() {
    let right = packet(1, 1, 0);
    let mut wrong: Vec<Vec<u8>> = vec![
        packet(1, 0, 0),
        packet(1, 2, 0),
        packet(1, 1, 1),
        packet(2, 1, 0),
        right[..23].to_vec(),
        [&right[..], &[0]].concat(),
        vec![0; 24],
        vec![0; 60_000],
    ];
    for at in 0..right.len() {
        for bit in 0..8 {
            let mut changed = right.clone();
            changed[at] ^= 1 << bit;
            wrong.push(changed);
        }
    }
    for wrong in wrong {
        let (vmm, keep) = pair();
        let mut server = RestartServer::new(keep).unwrap();
        // SAFETY: the bytes are valid for the call.
        let sent = unsafe {
            let (data, len) = (wrong.as_ptr().cast(), wrong.len());
            libc::send(vmm.as_raw_fd(), data, len, libc::MSG_NOSIGNAL)
        };
        assert_eq!(sent, wrong.len() as isize);
        let result = server.is_asked();
        assert!(matches!(result, Err(Fault::Invalid(_))), "{wrong:?}");
        assert_eq!(server.is_asked(), result);
        assert!(is_closed(&vmm));
    }
    // Two at once: the first one is answered only if nothing follows.
    let (vmm, keep) = pair();
    let mut server = RestartServer::new(keep).unwrap();
    let raw = Raw::new(vmm);
    raw.send(&right).unwrap();
    raw.send(&packet(1, 2, 0)).unwrap();
    assert!(server.is_asked().unwrap());
    let (kept, sent) = pair();
    let result = Restart::Started(sent);
    assert!(server.answer(Answer { result, left: 1 }).is_err());
    assert_eq!(raw.receive(), None);
    assert!(is_closed(&kept));

    // An answer without a request, and a second one.
    let (_client, mut server) = sides();
    let answer = || Answer {
        result: Restart::NoneLeft,
        left: 0,
    };
    assert!(server.answer(answer()).is_err());
    let (mut client, mut server) = sides();
    client.ask().unwrap();
    assert!(server.is_asked().unwrap());
    assert!(matches!(server.is_asked(), Err(Fault::Invalid(_))));
}

/// Whatever comes instead of an answer, the VMM keeps no descriptor of it.
#[test]
fn a_wrong_answer_ends_the_connection() {
    let mut wrong: Vec<(Vec<u8>, usize)> = vec![
        (packet(2, 1, 5), 0),
        (packet(2, 1, 5), 2),
        (packet(2, 1, 5), 3),
        (packet(1, 1, 5), 1),
        (packet(1, 1, 5), 0),
        (packet(3, 1, 5), 1),
        (packet(4, 1, 5), 1),
        (packet(5, 1, 5), 1),
        (packet(6, 1, 5), 0),
        (packet(6, 1, 5), 1),
        (packet(2, 0, 5), 1),
        (packet(2, 2, 5), 1),
        ([&packet(2, 1, 5)[..], &[0]].concat(), 1),
        (packet(2, 1, 5)[..20].to_vec(), 1),
    ];
    for at in (0..16).chain(20..24) {
        let mut changed = packet(2, 1, 5);
        changed[at] ^= 0x80;
        wrong.push((changed, 1));
    }
    for (wrong, count) in wrong {
        let (vmm, keep) = pair();
        let mut client = RestartClient::new(vmm).unwrap();
        client.ask().unwrap();
        let (kept, sent): (Vec<_>, Vec<_>) = (0..count).map(|_| pair()).unzip();
        match count {
            // SAFETY: the bytes are valid for the call.
            0 => unsafe {
                let (data, len) = (wrong.as_ptr().cast(), wrong.len());
                assert_eq!(libc::send(keep.as_raw_fd(), data, len, 0), len as isize);
            },
            _ => send_files(&keep, &wrong, &sent.iter().collect::<Vec<_>>()).unwrap(),
        }
        drop(sent);
        let fault = client.wait(soon()).unwrap_err();
        assert!(matches!(fault, Fault::Invalid(_)), "{wrong:?}: {fault}");
        assert_eq!(client.ask(), Err(fault));
        assert!(kept.iter().all(is_closed), "{wrong:?}");
    }

    // Before a request, everything is wrong.
    for is_asked_later in [false, true] {
        let (vmm, keep) = pair();
        let mut client = RestartClient::new(vmm).unwrap();
        Raw::new(keep).send(&packet(3, 1, 5)).unwrap();
        let result = match is_asked_later {
            true => client.ask(),
            false => client.receive().map(|_| ()),
        };
        assert!(matches!(result, Err(Fault::Invalid(_))));
    }
    let (mut client, _server) = sides();
    client.ask().unwrap();
    assert!(matches!(client.ask(), Err(Fault::Invalid(_))));
}

#[test]
fn the_vmm_waits_only_until_its_deadline() {
    let (mut client, server) = sides();
    client.ask().unwrap();
    let begin = Instant::now();
    let result = client.wait(begin + Duration::from_millis(100));
    assert_eq!(result.unwrap_err(), Fault::TimedOut);
    assert!(begin.elapsed() >= Duration::from_millis(100));
    drop(server);

    // An answer that was sent just before the end still counts.
    let (mut client, mut server) = sides();
    client.ask().unwrap();
    assert!(server.is_asked().unwrap());
    let (_kept, sent) = pair();
    let result = Restart::Started(sent);
    server.answer(Answer { result, left: 1 }).unwrap();
    drop(server);
    assert!(client.wait(soon()).is_ok());
    assert_eq!(client.receive().unwrap_err(), Fault::Closed);
}

#[test]
fn only_the_right_kind_of_socket_is_used() {
    let file = || OwnedFd::from(std::fs::File::open("/dev/null").unwrap());
    assert!(RestartClient::new(file()).is_err());
    assert!(RestartServer::new(file()).is_err());
    let stream = || OwnedFd::from(std::os::unix::net::UnixStream::pair().unwrap().0);
    assert!(RestartClient::new(stream()).is_err());
    assert!(RestartServer::new(stream()).is_err());
}

#[test]
fn only_the_right_kind_of_socket_is_taken_from_an_answer() {
    let file = OwnedFd::from(std::fs::File::open("/dev/null").unwrap());
    let stream = OwnedFd::from(std::os::unix::net::UnixStream::pair().unwrap().0);
    for wrong in [file, stream] {
        assert!(Client::for_received(wrong, Timeouts::USUAL).is_err());
    }
    // It is only noticed later that nobody is at the other end.
    let (ours, theirs) = pair();
    drop(theirs);
    let mut client = Client::for_received(ours, Timeouts::USUAL).unwrap();
    assert_eq!(client.proceed(), Err(Fault::Closed));
}

/// Closing a descriptor can take as long as whoever has sent it wants.
#[test]
fn nobody_can_send_descriptors_to_the_others() {
    let (vmm, keep) = pair();
    // SAFETY: the value is valid for the call.
    let has_option = unsafe {
        let value: libc::c_int = 1;
        let (value, len) = ((&raw const value).cast(), size_of::<libc::c_int>());
        let (level, option) = (libc::SOL_SOCKET, SO_PASSRIGHTS);
        libc::setsockopt(keep.as_raw_fd(), level, option, value, len as u32) == 0
    };
    let mut server = RestartServer::new(keep).unwrap();
    let (kept, sent) = pair();
    let result = send_files(&vmm, &packet(1, 1, 0), &[&sent]);
    drop(sent);
    if has_option {
        assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EPERM));
        assert!(!server.is_asked().unwrap());
    } else {
        println!("NOT TESTED: this kernel has no SO_PASSRIGHTS");
        assert!(server.is_asked().is_err());
    }
    assert!(is_closed(&kept));

    let (one, other) = connection().unwrap();
    let (_kept, sent) = pair();
    for (from, to) in [(&one, &other), (&other, &one)] {
        let result = send_files(from, b"x", &[&sent]);
        assert_eq!(result.is_err(), has_option);
        assert_eq!(send_files(to, b"x", &[&sent]).is_err(), has_option);
    }
}

/// With the lists of their threads. A call that is missing would end the whole process.
#[test]
fn both_sides_work_with_their_restrictions() {
    let (vmm, keep) = pair();
    let mut client = RestartClient::new(vmm).unwrap();
    let mut server = RestartServer::new(keep).unwrap();
    let (_kept, sent) = pair();
    let service = thread::spawn(move || {
        let mut allowed = Allowed::common();
        add_calls(&mut allowed, 1);
        add_server_calls(&mut allowed, server.descriptor().unwrap());
        allowed.apply().unwrap();
        while !server.is_asked().unwrap() {
            thread::sleep(Duration::from_millis(1));
        }
        let result = Restart::Started(sent);
        server.answer(Answer { result, left: 1 }).unwrap();
        assert_eq!(server.is_asked(), Ok(false));
    });
    let vmm = thread::spawn(move || {
        let mut allowed = Allowed::common();
        add_calls(&mut allowed, 1);
        add_client_calls(&mut allowed);
        allowed.apply().unwrap();
        client.ask().unwrap();
        let Restart::Started(socket) = client.wait(soon()).unwrap().result else {
            panic!("another answer");
        };
        Client::for_received(socket, Timeouts::USUAL).unwrap();
        client
    });
    // The other side would notice its end.
    let _client = vmm.join().unwrap();
    service.join().unwrap();
}
