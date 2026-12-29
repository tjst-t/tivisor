use super::*;

#[test]
fn every_register_can_be_read_with_its_own_length_only() {
    let (setup, service) = Setup::usual();
    setup.set_buffer(0x1122_3344_5566_7788, 0x99aa_bbcc);
    for offset in 0..VariableDevice::LEN {
        for len in 1..=(VariableDevice::LEN - offset).min(8) as usize {
            let value: Option<u64> = match (offset, len) {
                (0x00, 2) => Some(0x0ef1),
                (0x02, 2) => Some(SUCCESS.into()),
                (0x04, 4) => Some(0x99aa_bbcc),
                (0x08, 4) => Some(0x5566_7788),
                (0x0c, 4) => Some(0x1122_3344),
                (0x10, 1 | 2 | 4 | 8) | (0x18, 4) | (0x1c, 4) => Some(0),
                _ => None,
            };
            let expected = value.unwrap_or(u64::MAX).to_le_bytes();
            let mut data = [0xff; 8];
            setup.device.read(offset, &mut data[..len]);
            assert_eq!(data[..len], expected[..len], "{offset:#x} {len}");
        }
    }
    // Each half can be written alone, in any order.
    write_u32(&setup.device, 0x08, 0x1111_1111);
    write_u32(&setup.device, 0x0c, 0x2222_2222);
    write_u32(&setup.device, 0x08, 0x3333_3333);
    for (offset, expected) in [(0x08, 0x3333_3333), (0x0c, 0x2222_2222_u32)] {
        let mut data = [0; 4];
        setup.device.read(offset, &mut data);
        assert_eq!(u32::from_le_bytes(data), expected);
    }
    assert!(setup.end(service).is_empty());
}

#[test]
fn other_writes_change_nothing() {
    let (setup, service) = Setup::usual();
    // A correct request, so that a wrong command would have an effect.
    setup.memory.guest_write(BUFFER, &variable(1, &[0; 36]));
    setup.set_buffer(BUFFER, 24 + 16 + 36);
    let registers = || {
        [0x00, 0x04, 0x08, 0x0c, 0x18, 0x1c].map(|offset| {
            let mut data = [0xff; 4];
            setup.device.read(offset, &mut data);
            data
        })
    };
    let before = registers();
    for offset in 0..VariableDevice::LEN {
        for len in 1..=(VariableDevice::LEN - offset).min(8) as usize {
            if !matches!((offset, len), (0x02, 2) | (0x04 | 0x08 | 0x0c, 4)) {
                // Contains the command for a request at every place.
                for data in [[2, 0, 2, 0, 2, 0, 2, 0], [1, 0, 1, 0, 1, 0, 1, 0]] {
                    assert!(!setup.device.write(offset, &data[..len]));
                }
                assert_eq!((registers(), setup.status()), (before, SUCCESS));
            }
        }
    }
    assert!(!setup.device.was_used());
    assert!(setup.end(service).is_empty());
}

#[test]
fn unknown_commands_only_change_the_status() {
    let (setup, service) = Setup::usual();
    setup.set_buffer(0x1_0000_2000, 0x3000);
    for value in [0, 3, 4, 5, 0x0102, 0x0201, 0xffff] {
        assert!(!command(&setup.device, 0x01));
        setup.set_buffer(0x1_0000_2000, 0x3000);
        assert!(!command(&setup.device, value));
        assert_eq!(setup.status(), UNSUPPORTED, "{value:#x}");
        let mut size = [0; 4];
        setup.device.read(0x04, &mut size);
        assert_eq!(u32::from_le_bytes(size), 0x3000);
    }
    assert!(setup.end(service).is_empty());
}

/// Only a reset of the VM begins again, which creates another device.
#[test]
fn the_command_for_a_reset_only_clears_the_registers() {
    let (setup, service) = Setup::usual();
    assert_eq!(setup.send(&message(END_OF_DXE, &[0])), Waited::Done);
    assert!(!setup.device.was_used());
    assert_eq!(setup.send(&variable(11, &[0; 8])), Waited::Done);
    assert!(!command(&setup.device, 3));
    assert!(!command(&setup.device, 1));
    assert_eq!(setup.status(), SUCCESS);
    for offset in [0x04, 0x08, 0x0c] {
        let mut data = [0xff; 4];
        setup.device.read(offset, &mut data);
        assert_eq!(data, [0; 4]);
    }
    assert!(setup.device.was_used());
    // The phase is still the same, so this is not sent.
    assert_eq!(setup.send(&message(END_OF_DXE, &[0])), Waited::Done);
    let requests = setup.end(service);
    assert!(matches!(
        requests[..],
        [Request::Phase(Phase::EndOfDxe), Request::Guest(_)]
    ));
}

/// The other vCPUs do not wait, and cannot disturb the one that does.
#[test]
fn nothing_can_be_written_during_a_request() {
    let (release, wait) = channel::<()>();
    let (setup, service) = Setup::new(Timeouts::USUAL, move |_, _, reply| {
        wait.recv().unwrap();
        vec![Step::Reply(reply)]
    });
    let request = variable(1, &[7; 100]);
    assert!(setup.begin(&request));
    assert_eq!(setup.status(), BUSY);
    for value in [1, 2, 3] {
        assert!(!command(&setup.device, value));
        assert_eq!(setup.status(), BUSY);
    }
    setup.set_buffer(0x2000, 99);
    // The guest can also change the RAM, for example to another length.
    setup.memory.guest_write(BUFFER, &[0xff; 200]);
    release.send(()).unwrap();
    assert_eq!(setup.device.wait(|| false), Waited::Done);
    assert_eq!(setup.status(), SUCCESS);
    assert_eq!(setup.ram(BUFFER, request.len()), request);
    // Nothing beyond the request.
    assert_eq!(setup.ram(BUFFER + request.len() as u64, 60), [0xff; 60]);
    assert_eq!(setup.ram(0x2000, 100), [0; 100]);
    let mut size = [0; 4];
    setup.device.read(0x04, &mut size);
    assert_eq!(u32::from_le_bytes(size), request.len() as u32);
    assert_eq!(setup.end(service).len(), 1);
}

/// All vCPUs that a VM can have begin at the same time. One waits, and all others return.
#[test]
fn many_vcpus_need_no_longer_than_one() {
    const COUNT: usize = 255;
    const SLOW: Duration = Duration::from_millis(300);
    let (setup, service) = Setup::new(Timeouts::USUAL, |_, _, reply| {
        vec![Step::Saving(false), Step::Wait(SLOW), Step::Reply(reply)]
    });
    setup.memory.guest_write(BUFFER, &variable(3, &[1; 40]));
    setup.set_buffer(BUFFER, 24 + 16 + 40);
    let barrier = Barrier::new(COUNT);
    let waits = AtomicUsize::new(0);
    let longest = Mutex::new(Duration::ZERO);
    thread::scope(|scope| {
        for _ in 0..COUNT {
            scope.spawn(|| {
                barrier.wait();
                let start = Instant::now();
                if command(&setup.device, 2) {
                    assert_eq!(setup.device.wait(|| false), Waited::Done);
                    waits.fetch_add(1, Ordering::Relaxed);
                }
                let mut longest = longest.lock().unwrap();
                *longest = (*longest).max(start.elapsed());
            });
        }
    });
    let requests = setup.end(service).len();
    // On a busy host, some can come after the first reply.
    assert_eq!(waits.into_inner(), requests);
    assert!((1..COUNT / 4).contains(&requests), "{requests}");
    let longest = longest.into_inner().unwrap();
    assert!(longest >= SLOW && longest < SLOW * 10, "{longest:?}");
}
