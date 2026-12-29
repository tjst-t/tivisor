use super::*;
use crate::uefi_variables::request::AFTER_HEADER;

/// Every row of the table in 3.4, and which one wins if several apply.
#[test]
fn wrong_requests_change_only_the_status() {
    let unknown = [9; 16];
    let with_len = |guid: [u8; 16], len: u64, body: usize| {
        [&guid[..], &len.to_le_bytes(), &vec![5; body]].concat()
    };
    let policy = |len| message(POLICY, &vec![5; len]);
    // The address, the size and the content of the buffer.
    let cases: Vec<(u64, u32, Vec<u8>, u16)> = vec![
        (BUFFER, 0, vec![], WRONG_SIZE),
        (BUFFER, 23, variable(1, &[]), WRONG_SIZE),
        (BUFFER, 65_537, variable(1, &[]), WRONG_SIZE),
        (BUFFER, u32::MAX, variable(1, &[]), WRONG_SIZE),
        // The size comes before the address.
        (u64::MAX, 23, vec![], WRONG_SIZE),
        (u64::MAX - 10, 65_536, vec![], UNKNOWN_ERROR),
        (u64::MAX - 23, 24, vec![], UNKNOWN_ERROR),
        // The end of the RAM, a hole, and the device itself.
        (LOW_END - 23, 24, vec![], UNKNOWN_ERROR),
        (LOW_END, 24, vec![], UNKNOWN_ERROR),
        (HIGH - 1, 24, vec![], UNKNOWN_ERROR),
        (0xfef1_0000, 24, vec![], UNKNOWN_ERROR),
        // Only the unused end of the buffer is no RAM.
        (LOW_END - 64, 65, variable(1, &[]), UNKNOWN_ERROR),
        (BUFFER, 40, with_len(VARIABLE, 17, 17), WRONG_SIZE),
        (BUFFER, 40, with_len(VARIABLE, u64::MAX, 16), WRONG_SIZE),
        (BUFFER, 40, with_len(VARIABLE, 1 << 32, 16), WRONG_SIZE),
        (BUFFER, 24, with_len(VARIABLE, 1, 0), WRONG_SIZE),
        // The length comes before the GUID, and the GUID before what depends on it.
        (BUFFER, 40, with_len(unknown, 17, 17), WRONG_SIZE),
        (BUFFER, 40, with_len(END_OF_DXE, 17, 17), WRONG_SIZE),
        (BUFFER, 24, message(unknown, &[]), UNSUPPORTED),
        (BUFFER, 40, message(unknown, &[0; 16]), UNSUPPORTED),
        (BUFFER, 24, message(VARIABLE, &[]), WRONG_SIZE),
        (BUFFER, 39, message(VARIABLE, &[0; 15]), WRONG_SIZE),
        (BUFFER, 100, message(VARIABLE, &[0; 15]), WRONG_SIZE),
        (BUFFER, 43, policy(19), WRONG_SIZE),
        (BUFFER, 100, policy(19), WRONG_SIZE),
    ];
    let (setup, service) = Setup::usual();
    for (address, size, content, status) in cases {
        let around = BUFFER - 64;
        setup.memory.guest_write(around, &[0xaa; 256]);
        let place = if address == LOW_END - 64 {
            address
        } else {
            BUFFER
        };
        setup
            .memory
            .guest_write(place, &content[..content.len().min(64)]);
        let before = setup.ram(around, 256);
        setup.set_buffer(address, size);
        assert!(!command(&setup.device, 2), "{address:#x} {size}");
        assert_eq!(setup.status(), status, "{address:#x} {size} {content:x?}");
        assert_eq!(setup.ram(around, 256), before);
        assert!(!setup.device.was_used());
    }
    // It still works.
    assert_eq!(setup.send(&variable(1, &[])), Waited::Done);
    assert_eq!(setup.end(service).len(), 1);
}

/// The lengths that are just possible.
#[test]
fn a_request_is_sent_as_far_as_its_header_says() {
    let (setup, service) = Setup::new(Timeouts::USUAL, |request, _, _| {
        let Request::Guest(request) = request else {
            panic!("another request");
        };
        // Everything can change in the reply.
        let reply = request.bytes().iter().map(|byte| !byte).collect();
        vec![Step::Reply(Reply::Guest(reply))]
    });
    let content = |len: usize| -> Vec<u8> { (0..len).map(|i| i as u8).collect() };
    let mut expected = Vec::new();
    for (address, size, request) in [
        (BUFFER, 40, variable(1, &[])),
        (BUFFER, 44, message(POLICY, &[3; 20])),
        // The rest of the buffer does not belong to the request.
        (0x1003, 0x4000, variable(3, &content(777))),
        (0x2000, 0x1_0000, variable(3, &content(0x1_0000 - 40))),
        (LOW_END - 50, 50, variable(3, &content(10))),
        (HIGH, 0x1_0000, message(POLICY, &content(0x4000 - 24))),
        (HIGH_END - 40, 40, variable(1, &[])),
    ] {
        let after = address + request.len() as u64;
        let rest = 16.min((address + u64::from(size) - after) as usize);
        setup.memory.guest_write(address, &request);
        setup.memory.guest_write(after, &vec![0x77; rest]);
        setup.set_buffer(address, size);
        assert!(command(&setup.device, 2));
        assert_eq!(setup.device.wait(|| false), Waited::Done);
        assert_eq!(setup.status(), SUCCESS);
        let reply: Vec<_> = request.iter().map(|byte| !byte).collect();
        assert_eq!(setup.ram(address, request.len()), reply);
        assert_eq!(setup.ram(after, rest), vec![0x77; rest]);
        expected.push(request);
    }
    let requests = setup.end(service).into_iter();
    let sent: Vec<_> = requests
        .map(|request| match request {
            Request::Guest(request) => request.into_bytes(),
            _ => panic!("another request"),
        })
        .collect();
    assert_eq!(sent, expected);
}

/// The guest tells each phase in several ways, again and again, and in any order.
#[test]
fn a_phase_is_sent_once_and_never_goes_back() {
    let ways = [
        (message(END_OF_DXE, &[0]), Phase::EndOfDxe),
        (message(READY_TO_BOOT, &[0]), Phase::ReadyToBoot),
        (variable(5, &[]), Phase::ReadyToBoot),
        (message(EXIT_BOOT_SERVICES, &[0]), Phase::Runtime),
        (variable(6, &[]), Phase::Runtime),
    ];
    // All orders of three of them.
    for orders in 0..125 {
        let order = [orders % 5, orders / 5 % 5, orders / 25];
        let (setup, service) = Setup::usual();
        let mut now = Phase::Start;
        let mut expected = Vec::new();
        for (request, phase) in order.map(|i| &ways[i]) {
            // The status of the last command must not stay.
            assert!(!command(&setup.device, 3));
            assert_eq!(setup.begin(request), *phase > now);
            if *phase > now {
                now = *phase;
                expected.push(Request::Phase(now));
                assert_eq!(setup.device.wait(|| false), Waited::Done);
            }
            assert_eq!(setup.status(), SUCCESS);
            let mut reply = request.clone();
            if request[..16] == VARIABLE {
                reply[32..40].fill(0);
            }
            assert_eq!(setup.ram(BUFFER, request.len()), reply);
        }
        let is_variable = |i: &usize| ways[*i].0[..16] == VARIABLE;
        assert_eq!(setup.device.was_used(), order.iter().any(is_variable));
        assert_eq!(setup.end(service), expected, "{order:?}");
    }
}

/// The length does not matter, because a later phase only allows less.
#[test]
fn a_phase_needs_no_content() {
    for len in [0, 1, 1000] {
        let (setup, service) = Setup::usual();
        let request = message(END_OF_DXE, &vec![9; len]);
        assert_eq!(setup.send(&request), Waited::Done);
        // There is no place for a result.
        assert_eq!(setup.ram(BUFFER, request.len()), request);
        assert_eq!(setup.end(service), [Request::Phase(Phase::EndOfDxe)]);
    }
}

#[test]
fn the_debug_output_has_no_secrets() {
    let (setup, service) = Setup::new(Timeouts::USUAL, |_, _, _| vec![]);
    assert!(setup.begin(&variable(3, &[0xa7; 64])));
    let text = format!("{:?}", setup.device);
    assert!(!text.contains("167") && !text.contains("a7a7"), "{text}");
    drop(setup);
    service.end();
}

/// Another vCPU changes the header just after the device has copied it. What was checked is what is sent.
#[test]
fn a_header_that_changes_after_its_copy_does_not_matter() {
    let first = variable(3, &[1; 60]);
    for later in [
        variable(3, &[1; 5]),
        message(VARIABLE, &[1; 70]),
        message(VARIABLE, &[1; 3]),
        message(POLICY, &[1; 30]),
        message(END_OF_DXE, &[]),
        message([9; 16], &[1; 30]),
        [&VARIABLE[..], &[0xff; 8]].concat(),
    ] {
        let (setup, service) = Setup::usual();
        let (memory, header) = (Arc::clone(&setup.memory), later[..24].to_vec());
        AFTER_HEADER.set(Some(Box::new(move || memory.guest_write(BUFFER, &header))));
        assert!(setup.begin(&first));
        assert!(AFTER_HEADER.take().is_none(), "nothing has changed it");
        assert_eq!(setup.device.wait(|| false), Waited::Done);
        assert_eq!(setup.status(), SUCCESS);
        let requests = setup.end(service);
        let [Request::Guest(request)] = &requests[..] else {
            panic!("{requests:?}");
        };
        assert_eq!(request.bytes(), first);
    }
}

/// Another vCPU changes the header again and again while the device looks at it. What was checked is what
/// is sent. This proves nothing on a host with a single CPU, where the test above still does.
#[test]
fn the_guest_cannot_change_a_request_after_its_check() {
    const SIZE: u32 = 100;
    /// Of requests of each length.
    const ENOUGH: usize = 3000;
    // The type and the length of the last request that was sent.
    let headers = [
        variable(3, &[1; 60]),
        message(POLICY, &[1; 20]),
        message([9; 16], &[1; 30]),
        message(VARIABLE, &[1; 70]),
        message(POLICY, &[1; 5]),
    ];
    let headers = headers.map(|mut header| {
        header.truncate(24);
        header
    });
    let (setup, service) = Setup::new(Timeouts::USUAL, |request, _, reply| {
        let Request::Guest(request) = request else {
            panic!("another request");
        };
        let bytes = request.bytes();
        let len = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
        assert_eq!(bytes.len() as u64, 24 + len, "{bytes:x?}");
        let least = match <[u8; 16]>::try_from(&bytes[..16]).unwrap() {
            VARIABLE => 16,
            POLICY => 20,
            other => panic!("{other:x?}"),
        };
        assert!(len >= least, "{bytes:x?}");
        vec![Step::Reply(reply)]
    });
    setup.memory.guest_write(BUFFER, &[1; SIZE as usize]);
    let (is_over, is_ready) = (AtomicBool::new(false), Barrier::new(2));
    let mut sent = 0;
    thread::scope(|scope| {
        scope.spawn(|| {
            is_ready.wait();
            for header in headers.iter().cycle() {
                setup.memory.guest_write(BUFFER, header);
                if is_over.load(Ordering::SeqCst) {
                    break;
                }
            }
        });
        is_ready.wait();
        let start = Instant::now();
        while sent < ENOUGH && start.elapsed() < LONG {
            setup.set_buffer(BUFFER, SIZE);
            if command(&setup.device, 2) {
                // The reply also has a header, which the other thread writes again.
                if setup.device.wait(|| false) != Waited::Done {
                    break;
                }
                sent += 1;
            }
        }
        is_over.store(true, Ordering::SeqCst);
    });
    assert_eq!(setup.fault(), None);
    // Not less because of a slow host: that would prove nothing.
    assert_eq!(setup.end(service).len(), ENOUGH);
}

/// A vCPU that sees the success also sees the whole reply. This proves nothing on a host with a single
/// CPU, because nobody looks while the reply is written.
#[test]
fn the_reply_comes_before_the_success() {
    let (setup, service) = Setup::new(Timeouts::USUAL, |request, _, _| {
        let Request::Guest(request) = request else {
            panic!("another request");
        };
        let reply = request.bytes().iter().map(|byte| !byte).collect();
        vec![Step::Reply(Reply::Guest(reply))]
    });
    // Long, so that there is time to look before all of it is there.
    let request = variable(3, &vec![5; 0x1_0000 - 40]);
    let reply: Vec<_> = request.iter().map(|byte| !byte).collect();
    for _ in 0..200 {
        assert!(setup.begin(&request));
        let is_ready = Barrier::new(2);
        thread::scope(|scope| {
            let other = scope.spawn(|| {
                let mut end = [0; 8];
                is_ready.wait();
                while status(&setup.device) == BUSY {
                    std::hint::spin_loop();
                }
                // The end is written last.
                let at = BUFFER + request.len() as u64 - 8;
                setup.memory.read(at, &mut end).unwrap();
                let mut all = vec![0; request.len()];
                setup.memory.read(BUFFER, &mut all).unwrap();
                (end, all)
            });
            is_ready.wait();
            assert_eq!(setup.device.wait(|| false), Waited::Done);
            let (end, all) = other.join().unwrap();
            assert_eq!(end, reply[reply.len() - 8..]);
            assert!(all == reply);
        });
    }
    setup.end(service);
}
