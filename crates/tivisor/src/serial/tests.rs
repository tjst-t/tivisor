use std::io;
use std::sync::atomic::AtomicUsize;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use super::*;
use crate::address_map::{AddressMap, IOAPIC};
use crate::bus::{Bus, DeviceBus};
use crate::device_state::random_numbers;
use crate::host::Host;
use crate::seccomp::{self, Allowed};
use crate::topology::Topology;
use crate::vm::VmBuilder;

const TIMEOUT: Duration = Duration::from_secs(60);

struct Sink(mpsc::Sender<u8>);

impl Write for Sink {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        for &byte in data {
            self.0.send(byte).map_err(io::Error::other)?;
        }
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn serial() -> (Serial<Sink>, mpsc::Receiver<u8>) {
    let (sender, output) = mpsc::channel();
    (Serial::new(Sink(sender), None), output)
}

fn read(serial: &Serial<Sink>, register: u64) -> u8 {
    let mut data = [0xff];
    assert_eq!(serial.read(register, &mut data), None);
    data[0]
}

fn write(serial: &Serial<Sink>, register: u64, value: u8) {
    assert_eq!(serial.write(register, &[value]), None);
}

#[test]
fn sends_bytes_and_is_always_ready() {
    let (serial, output) = serial();
    for byte in *b"ok" {
        assert_eq!(read(&serial, 5) & 0x20, 0x20);
        write(&serial, 0, byte);
    }
    assert_eq!(output.try_iter().collect::<Vec<_>>(), b"ok");
    assert_eq!(read(&serial, 5), 0x60, "nothing is received");
}

#[test]
fn divisor_is_not_sent() {
    let (serial, output) = serial();
    write(&serial, 1, 0x05);
    write(&serial, 3, 0x83);
    write(&serial, 0, 0x01);
    write(&serial, 1, 0x02);
    assert_eq!((read(&serial, 0), read(&serial, 1)), (0x01, 0x02));
    write(&serial, 3, 0x03);
    assert_eq!(read(&serial, 1), 0x05, "the other register is unchanged");
    assert_eq!(output.try_iter().count(), 0);
}

#[test]
fn transmitter_event_is_reported_once_until_the_next_byte() {
    let (serial, _output) = serial();
    write(&serial, 0, b'a');
    assert_eq!(read(&serial, 2), 0x01, "not enabled");
    write(&serial, 1, 0x02);
    assert_eq!(read(&serial, 2), 0x02);
    assert_eq!(read(&serial, 2), 0x01, "acknowledged by the first read");
    write(&serial, 0, b'b');
    assert_eq!(read(&serial, 2), 0x02);
    // Enabling it again while the transmitter is empty reports it again.
    write(&serial, 1, 0);
    write(&serial, 1, 0x02);
    assert_eq!(read(&serial, 2), 0x02);
}

#[test]
fn drivers_can_identify_a_16550a() {
    let (serial, output) = serial();
    write(&serial, 1, 0xff);
    assert_eq!(read(&serial, 1), 0x0f, "the upper bits do not exist");
    write(&serial, 1, 0);
    write(&serial, 2, 0x01);
    assert_eq!(read(&serial, 2), 0xc1, "FIFOs work");
    write(&serial, 2, 0);
    assert_eq!(read(&serial, 2), 0x01);
    write(&serial, 7, 0x5a);
    assert_eq!(read(&serial, 7), 0x5a);

    assert_eq!(read(&serial, 6), 0xb0);
    for (control, status) in [(0x11, 0x20), (0x12, 0x10), (0x14, 0x40), (0x18, 0x80)] {
        write(&serial, 4, control);
        assert_eq!(read(&serial, 6), status);
    }
    write(&serial, 0, b'x');
    assert_eq!(output.try_iter().count(), 0, "loopback sends nothing");
}

#[test]
fn wide_accesses_and_a_failing_output_are_harmless() {
    let (serial, output) = serial();
    assert_eq!(serial.write(6, &[1, 2, 3, 4]), None);
    let mut data = [0; 4];
    assert_eq!(serial.read(6, &mut data), None);
    assert_eq!(data, [0xb0, 2, 0xff, 0xff]);
    drop(output);
    write(&serial, 0, b'a');
    assert_eq!(read(&serial, 5), 0x60);
}

/// An input without a limit of its speed.
fn fast_input() -> SerialInput {
    SerialInput::with_byte_time(Duration::ZERO)
}

/// Two UARTs of one VM, each with an interrupt input of its own.
fn connected() -> [(Serial<Sink>, mpsc::Receiver<u8>); 2] {
    let host = Host::open().unwrap();
    let map = AddressMap::direct_boot(2 << 20, host.guest_address_bits().unwrap()).unwrap();
    let vm = VmBuilder::new(&host, &map, Topology::one_package(1));
    let vm = vm.unwrap().build();
    [COM1_IRQ, 3].map(|input| {
        let (sender, output) = mpsc::channel();
        let line = vm.interrupts().line(input);
        assert!(line.is_some());
        (Serial::new(Sink(sender), line), output)
    })
}

fn irq_is_active(serial: &Serial<Sink>) -> bool {
    serial.lock().irq.as_ref().unwrap().is_active()
}

/// Accesses a register, and returns what was read.
fn random_access(serial: &Serial<Sink>, input: &SerialInput, bits: u64) -> Option<u8> {
    let register = bits & 7;
    if bits & 0x60 == 0 {
        let data = bits.to_le_bytes();
        return Some(input.send(&data[1..][..register as usize]) as u8);
    }
    if bits & 0x18 == 0 {
        return Some(read(serial, register));
    }
    // Often what a driver uses.
    let value = match bits >> 8 & 3 {
        0 => (bits >> 16) as u8,
        1 => 0x0b,
        // The FIFOs with a trigger level of 4.
        2 => 0x41,
        _ => 0x02,
    };
    write(serial, register, value);
    None
}

#[test]
fn a_restored_uart_behaves_like_the_saved_one() {
    let [(saved, saved_output), (restored, restored_output)] = connected();
    let inputs = [&saved, &restored].map(|serial| {
        let input = fast_input();
        serial.connect(&input);
        input
    });
    let mut active = 0;
    let (mut full, mut overruns) = (0, 0);
    for seed in 0..1000 {
        let mut random = random_numbers(seed);
        saved.set_state(&SerialState::default()).unwrap();
        for _ in 0..random() % 50 {
            random_access(&saved, &inputs[0], random());
        }
        let state = saved.state();
        assert_eq!(saved.state(), state, "taking it changes nothing");
        full += u32::from(state.received.len() == 16);
        overruns += u32::from(state.overrun);
        restored.set_state(&state).unwrap();
        assert_eq!(restored.state(), state);
        assert_eq!(
            restored_output.try_iter().count(),
            0,
            "nothing is sent again"
        );
        saved_output.try_iter().for_each(drop);
        active += u32::from(irq_is_active(&saved));
        for _ in 0..20 {
            assert_eq!(
                irq_is_active(&restored),
                irq_is_active(&saved),
                "{state:x?}"
            );
            let access = random();
            assert_eq!(
                random_access(&restored, &inputs[1], access),
                random_access(&saved, &inputs[0], access)
            );
        }
        for register in 0..8 {
            assert_eq!(read(&restored, register), read(&saved, register));
        }
        let sent: Vec<_> = saved_output.try_iter().collect();
        assert_eq!(restored_output.try_iter().collect::<Vec<_>>(), sent);
    }
    assert!((50..950).contains(&active), "{active}");
    assert!(full > 20 && overruns > 5, "{full} {overruns}");
}

#[test]
fn a_state_that_is_not_possible_is_refused() {
    let (serial, _output) = serial();
    let good = SerialState {
        divisor: [0xff; 2],
        interrupt_enable: 0x0f,
        fifo_enabled: true,
        trigger: 3,
        line_control: 0xff,
        modem_control: 0x1f,
        scratch: 0xff,
        transmitter_event: true,
        received: (0..16).collect(),
        overrun: true,
    };
    let without_fifos = SerialState {
        fifo_enabled: false,
        trigger: 0,
        received: vec![7],
        ..good.clone()
    };
    let refuse = |good: &SerialState, item, change: &dyn Fn(&mut SerialState)| {
        serial.set_state(good).unwrap();
        let mut wrong = good.clone();
        change(&mut wrong);
        let device = "serial port";
        assert_eq!(serial.set_state(&wrong), Err(InvalidState { device, item }));
        assert_eq!(serial.state(), *good, "unchanged");
    };
    for bit in (0..8).map(|bit| 1 << bit) {
        if bit > 0x0f {
            let item = "interrupt enable register";
            refuse(&good, item, &|s| s.interrupt_enable = bit);
        }
        if bit > 0x1f {
            refuse(&good, "modem control register", &|s| s.modem_control = bit);
        }
        if bit > 3 {
            refuse(&good, "trigger level", &|s| s.trigger = bit);
        }
        refuse(&without_fifos, "trigger level", &|s| s.trigger = bit);
    }
    let item = "number of received bytes";
    refuse(&good, item, &|s| s.received.push(0));
    refuse(&without_fifos, item, &|s| s.received.push(0));
}

/// A UART with an input, whose FIFOs are enabled with this value of the FCR.
fn receiver(fifos: u8) -> (Serial<Sink>, SerialInput, mpsc::Receiver<u8>) {
    let (serial, output) = serial();
    let input = fast_input();
    serial.connect(&input);
    write(&serial, 2, fifos);
    (serial, input, output)
}

/// Reads as long as the LSR says that there is something.
fn read_all(serial: &Serial<Sink>) -> Vec<u8> {
    std::iter::from_fn(|| (read(serial, 5) & 1 != 0).then(|| read(serial, 0))).collect()
}

#[test]
fn receives_bytes_in_order_up_to_the_size_of_the_fifo() {
    let (serial, input, _output) = receiver(0x01);
    let data: Vec<_> = (100..120).collect();
    assert_eq!(input.send(&data[..3]), 3);
    assert_eq!(input.send(&data[3..]), 13, "16 have a place");
    assert_eq!(input.send(&data[16..]), 0);
    assert_eq!(read(&serial, 5), 0x61, "no overrun");
    assert_eq!((read(&serial, 0), read(&serial, 0)), (100, 101));
    assert_eq!(input.send(&data[16..]), 2);
    assert_eq!(read_all(&serial), (102..118).collect::<Vec<_>>());
    assert_eq!(read(&serial, 5), 0x60);
    assert_eq!(read(&serial, 0), 0, "empty");
}

#[test]
fn receives_one_byte_at_a_time_without_fifos() {
    let (serial, input, _output) = receiver(0);
    write(&serial, 1, 0x01);
    assert_eq!(input.send(b"ab"), 1);
    assert_eq!(input.send(b"b"), 0);
    assert_eq!(read(&serial, 2), 0x04);
    assert_eq!(read_all(&serial), b"a");
    assert_eq!(read(&serial, 2), 0x01);
    assert_eq!(input.send(b"b"), 1);
    // The divisor is there instead, and reading it takes nothing.
    write(&serial, 3, 0x80);
    assert_eq!(read(&serial, 0), 0);
    write(&serial, 3, 0);
    assert_eq!(read_all(&serial), b"b");
}

#[test]
fn the_trigger_level_only_tells_a_timeout_from_enough_bytes() {
    for (bits, level) in [(0x00, 1), (0x40, 4), (0x80, 8), (0xc0, 14)] {
        let (serial, input, _output) = receiver(0x01 | bits);
        input.send(&[0; 16]);
        assert_eq!(read(&serial, 2), 0xc1, "not enabled");
        write(&serial, 1, 0x01);
        for left in (1..=16).rev() {
            let expected = if left >= level { 0xc4 } else { 0xcc };
            // Only reading the data acknowledges it.
            assert_eq!((read(&serial, 2), read(&serial, 2)), (expected, expected));
            read(&serial, 0);
        }
        assert_eq!(read(&serial, 2), 0xc1);
    }
}

#[test]
fn causes_are_reported_by_their_priority() {
    let (serial, input, output) = receiver(0x01);
    write(&serial, 1, 0x07);
    write(&serial, 0, b'x');
    input.send(b"r");
    // One byte more than there is place for.
    write(&serial, 4, 0x10);
    for byte in 0..16 {
        write(&serial, 0, byte);
    }
    assert_eq!(read(&serial, 2), 0xc6);
    assert_eq!(read(&serial, 5), 0x63);
    assert_eq!(read(&serial, 5), 0x61, "acknowledged");
    assert_eq!(read(&serial, 2), 0xc4);
    let expected: Vec<_> = b"r".iter().copied().chain(0..15).collect();
    assert_eq!(read_all(&serial), expected, "the last one is lost");
    assert_eq!(read(&serial, 2), 0xc2, "it was not lost behind the others");
    assert_eq!(read(&serial, 2), 0xc1);
    assert_eq!(output.try_iter().collect::<Vec<_>>(), b"x");
}

#[test]
fn an_overrun_without_fifos_replaces_the_byte() {
    let (serial, _input, _output) = receiver(0);
    write(&serial, 4, 0x10);
    write(&serial, 0, b'a');
    write(&serial, 0, b'b');
    assert_eq!(read(&serial, 5), 0x63);
    assert_eq!(read_all(&serial), b"b");
}

#[test]
fn the_guest_can_clear_the_receiver() {
    // The bits have no effect without the lowest one.
    for (before, value, is_cleared) in [
        (0x01, 0x03, true),
        (0x01, 0x05, false),
        (0x01, 0xc1, false),
        (0x01, 0x00, true),
        (0x01, 0x02, true),
        (0x00, 0x01, true),
        (0x00, 0x02, false),
        (0x00, 0x00, false),
    ] {
        let (serial, input, _output) = receiver(before);
        write(&serial, 1, 0x01);
        input.send(b"a");
        write(&serial, 2, value);
        let is_empty = read(&serial, 5) & 1 == 0;
        assert_eq!(is_empty, is_cleared, "{before:#x} {value:#x}");
        assert_eq!(read(&serial, 2) & 1 != 0, is_cleared);
    }
}

/// Whether the input waits until the guest does this, and not longer.
fn wakes(serial: &Serial<Sink>, input: &SerialInput, action: impl FnOnce()) {
    assert!(!input.wait(Duration::from_millis(20)));
    thread::scope(|scope| {
        serial.lock().input_waits = false;
        let waiter = scope.spawn(|| input.wait(TIMEOUT));
        // From then on, the other thread holds the lock of the input until it waits.
        while !serial.lock().input_waits {
            assert!(!waiter.is_finished());
            thread::yield_now();
        }
        let start = Instant::now();
        action();
        assert!(waiter.join().unwrap());
        assert!(start.elapsed() < TIMEOUT / 2);
    });
    assert!(input.wait(Duration::ZERO));
}

#[test]
fn the_input_waits_for_everything_that_makes_place() {
    let (serial, input, _output) = receiver(0x01);
    let fill = || while input.send(b"x") != 0 {};
    fill();
    wakes(&serial, &input, || _ = read(&serial, 0));
    fill();
    wakes(&serial, &input, || write(&serial, 2, 0x03));
    fill();
    wakes(&serial, &input, || write(&serial, 2, 0));
    // The loopback mode disconnects the line. Nothing is lost.
    write(&serial, 4, 0x10);
    assert_eq!(input.send(b"a"), 0);
    wakes(&serial, &input, || write(&serial, 4, 0x0b));
    let serial = Arc::new(serial);
    let stops = [serial.stop_input(), serial.stop_input()];
    assert_eq!(input.send(b"a"), 0);
    let [first, last] = stops;
    drop(first);
    assert_eq!(input.send(b"a"), 0);
    wakes(&serial, &input, || drop(last));
    assert_eq!(input.send(b"a"), 1);
}

#[test]
fn a_uart_of_a_vm_that_ends_accepts_nothing_more() {
    let (serial, input, _output) = receiver(0x01);
    let serial = Arc::new(serial);
    let stopped = serial.stop_input();
    stopped.abandon();
    drop(stopped);
    assert_eq!(input.send(b"a"), 0);
}

#[test]
fn the_input_goes_from_one_uart_to_the_next() {
    let input = fast_input();
    assert_eq!(input.send(b"a"), 0);
    assert!(!input.wait(Duration::from_millis(1)));
    let (first, _output) = serial();
    first.connect(&input);
    // Again has no effect.
    first.connect(&input);
    assert_eq!(input.send(b"a"), 1);
    drop(first);
    assert_eq!(input.send(b"b"), 0);

    // Also if the old one still exists.
    let (second, _output) = serial();
    let (third, _output) = serial();
    second.connect(&input);
    third.connect(&input);
    drop(second);
    assert_eq!(input.send(b"c"), 1);
    assert_eq!(read_all(&third), b"c");

    // A UART has only one.
    let other = fast_input();
    third.connect(&other);
    assert_eq!((input.send(b"d"), other.send(b"e")), (0, 1));
    assert_eq!(read_all(&third), b"e");

    // The UART of the next VM wakes who waits.
    thread::scope(|scope| {
        let waiter = scope.spawn(|| input.wait(TIMEOUT));
        thread::sleep(Duration::from_millis(5));
        let (last, _output) = serial();
        let start = Instant::now();
        last.connect(&input);
        assert!(waiter.join().unwrap());
        assert!(start.elapsed() < TIMEOUT / 2);
    });
}

#[test]
fn an_overrun_is_only_a_cause_if_it_is_enabled() {
    let (serial, _output) = serial();
    write(&serial, 4, 0x10);
    for byte in *b"ab" {
        write(&serial, 0, byte);
    }
    write(&serial, 1, 0x01);
    assert_eq!(read(&serial, 2), 0x04, "only the byte");
    write(&serial, 1, 0);
    assert_eq!(read(&serial, 2), 0x01);
    write(&serial, 1, 0x04);
    assert_eq!(read(&serial, 2), 0x06);
    assert_eq!(read(&serial, 5) & 0x03, 0x03);
    assert_eq!(read(&serial, 2), 0x01, "acknowledged");
}

/// The IOAPIC only sees edges, so there must be one for each new reason.
#[test]
fn the_line_is_active_while_there_is_a_cause() {
    let [(serial, _output), _] = connected();
    let input = fast_input();
    serial.connect(&input);
    write(&serial, 2, 0xc1);
    input.send(b"a");
    assert!(!irq_is_active(&serial));
    write(&serial, 1, 0x01);
    assert!(!irq_is_active(&serial), "OUT2 is not set");
    write(&serial, 4, 0x08);
    assert!(irq_is_active(&serial));
    read(&serial, 2);
    assert!(irq_is_active(&serial), "not acknowledged");
    read(&serial, 0);
    assert!(!irq_is_active(&serial));
    input.send(b"b");
    assert!(irq_is_active(&serial), "by the host alone");
    write(&serial, 2, 0x03);
    assert!(!irq_is_active(&serial));
}

/// Each new reason needs an edge, although the last one was not acknowledged.
#[test]
fn each_reason_has_an_edge() {
    let [(serial, _output), _] = connected();
    let input = fast_input();
    serial.connect(&input);
    let edges = |action: &dyn Fn()| {
        let count = || serial.lock().irq.as_ref().unwrap().edges();
        let before = count();
        action();
        count() - before
    };
    write(&serial, 2, 0x01);
    write(&serial, 4, 0x08);
    assert_eq!(edges(&|| write(&serial, 1, 0x02)), 1);
    assert_eq!(edges(&|| write(&serial, 0, b'a')), 1);
    assert_eq!(edges(&|| write(&serial, 0, b'b')), 1);
    // One access to the transmitter and the interrupt enable register.
    assert_eq!(edges(&|| _ = serial.write(0, b"c\x02")), 1);
    assert_eq!(edges(&|| _ = serial.write(0, b"d\x00")), 1);
    assert_eq!(edges(&|| _ = serial.write(0, b"e\x02")), 1);
    // Bytes that are waiting are one reason.
    write(&serial, 1, 0x01);
    assert_eq!(edges(&|| _ = input.send(b"ab")), 1);
    assert_eq!(edges(&|| _ = input.send(b"c")), 0);
    // Each interrupt stands for one of them.
    assert_eq!(edges(&|| _ = read(&serial, 0)), 1);
    assert_eq!(edges(&|| write(&serial, 4, 0x18)), 0);
    assert_eq!(edges(&|| write(&serial, 4, 0x08)), 1);
    assert_eq!(edges(&|| _ = read_all(&serial)), 1, "none for the last one");
    assert_eq!(edges(&|| _ = input.send(b"de")), 1);
    // Reading is no reason if the interrupt is about something else.
    write(&serial, 1, 0x02);
    assert_eq!(edges(&|| _ = read(&serial, 0)), 0);
    assert!(irq_is_active(&serial));
    // Nor is anything that leaves the cause as it is. Drivers do this in every interrupt.
    assert_eq!(edges(&|| write(&serial, 1, 0x03)), 1, "the byte is first");
    for (register, value) in [(1, 0x01), (1, 0x07), (2, 0xc1), (4, 0x0b), (0, b'a')] {
        assert_eq!(edges(&|| write(&serial, register, value)), 0, "{register}");
    }
    for register in 1..8 {
        assert_eq!(edges(&|| _ = read(&serial, register)), 0, "{register}");
    }
}

/// A driver that looks at the IIR only once in each interrupt, and takes what that promises. The
/// LAPIC remembers one edge that comes meanwhile.
#[test]
fn an_interrupt_follows_for_the_bytes_that_the_last_one_does_not_stand_for() {
    let [(serial, _output), _] = connected();
    let input = fast_input();
    serial.connect(&input);
    let edges = || serial.lock().irq.as_ref().unwrap().edges();
    let levels = [(0x00, 1), (0x40, 4), (0x80, 8), (0xc0, 14)];
    // Without and with the interrupts of the transmitter.
    let drivers = [0x01, 0x03].map(|enabled| levels.map(|(bits, level)| (enabled, bits, level)));
    for (enabled, bits, level) in drivers.into_iter().flatten() {
        for seed in 0..200 {
            let mut random = random_numbers(seed);
            let data: Vec<_> = (0..100).collect();
            let (mut sent, mut received) = (0, Vec::new());
            let mut send = |random: &mut dyn FnMut() -> u64| {
                let len = random() as usize % 17;
                sent += input.send(&data[sent..data.len().min(sent + len)]);
                sent
            };
            write(&serial, 1, 0);
            write(&serial, 2, 0x03 | bits);
            write(&serial, 4, 0x08);
            let mut handled = edges();
            write(&serial, 1, enabled);
            while received.len() < data.len() {
                if random().is_multiple_of(4) {
                    write(&serial, 0, b'x');
                }
                let sent = send(&mut random);
                let now = edges();
                if now == handled {
                    let context = format!("enabled {enabled}, level {level}, seed {seed}");
                    assert_eq!(received.len(), sent, "{context}");
                    assert!(!irq_is_active(&serial), "{context}");
                    continue;
                }
                handled = now;
                if random().is_multiple_of(4) {
                    send(&mut random);
                }
                let count = match read(&serial, 2) {
                    0xc4 => level,
                    0xcc => 1,
                    0xc2 if enabled == 0x03 => 0,
                    // The edge came while the handler has read the last byte.
                    iir => {
                        assert_eq!(iir, 0xc1);
                        0
                    }
                };
                for _ in 0..count {
                    received.push(read(&serial, 0));
                    if random().is_multiple_of(8) {
                        send(&mut random);
                    }
                }
            }
            assert_eq!(received, data);
        }
    }
}

/// The byte hides the event of the transmitter, whose edge the driver has already used.
#[test]
fn an_interrupt_follows_for_the_transmitter_after_the_last_byte() {
    let [(serial, _output), _] = connected();
    let input = fast_input();
    serial.connect(&input);
    let edges = || serial.lock().irq.as_ref().unwrap().edges();
    write(&serial, 2, 0x01);
    write(&serial, 4, 0x08);
    write(&serial, 1, 0x03);
    assert_eq!(read(&serial, 2), 0xc2);
    write(&serial, 0, b'x');
    assert_eq!(input.send(b"a"), 1);
    let handled = edges();
    assert_eq!((read(&serial, 2), read(&serial, 0)), (0xc4, b'a'));
    assert_eq!(edges(), handled + 1);
    assert_eq!(read(&serial, 2), 0xc2);
    assert_eq!(input.send(b"b"), 1);
    assert_eq!(edges(), handled + 2);
}

/// The bytes that fill the FIFO again come after any number of reads, so the number of bytes that are
/// left may never fall below the trigger level, nor be a certain one.
#[test]
fn bytes_that_come_during_an_interrupt_do_not_hide_the_next_one() {
    let [(serial, _output), _] = connected();
    let input = fast_input();
    serial.connect(&input);
    let edges = || serial.lock().irq.as_ref().unwrap().edges();
    for (bits, level) in [(0x00, 1), (0x40, 4), (0x80, 8), (0xc0, 14)] {
        for first in 1..=16 {
            let count = if first < level { 1 } else { level };
            // Before the first read, or after any of them.
            for place in 0..=count {
                for more in 1..=16 {
                    write(&serial, 2, 0x03 | bits);
                    write(&serial, 1, 0x01);
                    write(&serial, 4, 0x08);
                    assert_eq!(input.send(&[0; 16][..first]), first);
                    let handled = edges();
                    let cause = if first < level { 0xcc } else { 0xc4 };
                    assert_eq!(read(&serial, 2), cause);
                    for reads in 0..=count {
                        if reads == place {
                            input.send(&[0; 16][..more]);
                        }
                        if reads < count {
                            read(&serial, 0);
                        }
                    }
                    let left = serial.state().received.len();
                    assert!(
                        left == 0 || edges() > handled,
                        "level {level}, {first} bytes, {more} more after {place}: {left} are left"
                    );
                }
            }
        }
    }
}

/// The host sends while the guest does anything with the registers, and nothing hangs.
#[test]
fn a_guest_cannot_block_the_input() {
    let (serial, input, output) = receiver(0x01);
    let is_done = AtomicBool::new(false);
    let sent = AtomicUsize::new(0);
    thread::scope(|scope| {
        scope.spawn(|| {
            while !is_done.load(Ordering::Relaxed) {
                sent.fetch_add(input.send(&[b'h'; 5]), Ordering::Relaxed);
                assert!(input.wait(TIMEOUT));
            }
        });
        let mut random = random_numbers(1);
        let mut last = (0, Instant::now());
        while last.0 < 10_000 && last.1.elapsed() < TIMEOUT {
            let now = sent.load(Ordering::Relaxed);
            if now != last.0 {
                last = (now, Instant::now());
            }
            let bits = random();
            if bits & 0x100 == 0 {
                read(&serial, bits & 7);
            } else {
                write(&serial, bits & 7, (bits >> 16) as u8);
            }
        }
        is_done.store(true, Ordering::Relaxed);
        // Ends the loopback mode and makes place.
        write(&serial, 4, 0);
        write(&serial, 2, 0);
        write(&serial, 2, 1);
    });
    assert!(sent.into_inner() >= 10_000);
    assert!(serial.state().received.len() <= 16);
    output.try_iter().for_each(drop);
}

#[test]
fn the_input_is_as_slow_as_a_line() {
    let (serial, _output) = serial();
    let input = SerialInput::new();
    serial.connect(&input);
    write(&serial, 2, 0x01);
    let start = Instant::now();
    let mut sent = 0;
    while sent < 1152 {
        assert!(input.wait(TIMEOUT));
        sent += input.send(&[0; 100]);
        assert_eq!(read_all(&serial).len(), 16, "all that have a place at once");
    }
    // The first bytes need no time. The upper limit depends on the load of the host.
    let expected = Duration::from_micros((1152 - 16) * 86);
    assert!(start.elapsed() >= expected, "{:?}", start.elapsed());
    // The line is busy, but the UART has a place.
    assert_eq!(serial.state().received.len(), 0);
    let slow = SerialInput::with_byte_time(TIMEOUT * 2);
    serial.connect(&slow);
    assert_eq!(slow.send(b"a"), 1);
    assert_eq!(slow.send(b"b"), 0);
    assert!(!slow.wait(Duration::from_millis(20)));
}

/// A thread with only these system calls can send, which changes a route and sends an interrupt.
#[test]
fn the_allowed_system_calls_are_enough_for_the_input() {
    let [(serial, _output), _] = connected();
    // Without this, the IOAPIC would send nothing.
    let map = AddressMap::direct_boot(2 << 20, 46).unwrap();
    let (bus, mut editor) = DeviceBus::new(map);
    let interrupts = serial.lock().irq.as_ref().unwrap().interrupts().clone();
    interrupts.attach(&mut editor).unwrap();
    for (register, value) in [(0x10 + 2 * COM1_IRQ, 0x30_u32), (0x11 + 2 * COM1_IRQ, 0)] {
        let _ = bus.mmio_write(IOAPIC.start(), &[register, 0, 0, 0]);
        let _ = bus.mmio_write(IOAPIC.start() + 0x10, &value.to_le_bytes());
    }
    let input = SerialInput::new();
    serial.connect(&input);
    write(&serial, 1, 0x01);
    write(&serial, 4, 0x08);
    let mut allowed = Allowed::common();
    allowed.add_serial_input();
    let thread = seccomp::spawn("serial-input", allowed, move || {
        // One has to wait for the line.
        (input.send(b"a"), input.wait(TIMEOUT), input.send(b"b"))
    });
    let start = Instant::now();
    while serial.state().received.is_empty() {
        assert!(start.elapsed() < TIMEOUT);
        thread::yield_now();
    }
    assert!(irq_is_active(&serial));
    read(&serial, 0);
    assert_eq!(thread.unwrap().join().unwrap(), (1, true, 1));
}

/// What a driver, or the host, can do before, while and after a driver handles an interrupt.
#[derive(Debug, Clone, Copy)]
enum Step {
    Read(u64),
    Write(u64, u8),
    Send(usize),
}

impl Step {
    fn all() -> Vec<Self> {
        let reads = [0, 2, 5].map(Self::Read);
        let interrupts = (0..=0x0f).map(|value| Self::Write(1, value));
        let fifos = [0x00, 0x01, 0x03, 0x41, 0x43].map(|value| Self::Write(2, value));
        // Without the interrupts, and to the loopback mode and back.
        let modem = [0x00, 0x08, 0x18].map(|value| Self::Write(4, value));
        // The divisor instead of the first two registers, and back.
        let divisor = [0x80, 0x00].map(|value| Self::Write(3, value));
        let bytes = [Self::Write(0, b'x'), Self::Send(1), Self::Send(16)];
        let others = fifos.into_iter().chain(modem).chain(divisor).chain(bytes);
        reads.into_iter().chain(interrupts).chain(others).collect()
    }

    fn take(self, serial: &Serial<Sink>, input: &SerialInput) {
        match self {
            Self::Read(register) => _ = read(serial, register),
            Self::Write(register, value) => write(serial, register, value),
            Self::Send(len) => _ = input.send(&[b'h'; 16][..len]),
        }
    }
}

/// All ways in which a driver can handle what the IIR has shown.
fn ways_to_handle(serial: &Serial<Sink>, iir: u8) -> Vec<Vec<Step>> {
    let state = serial.state();
    let disable = |bit: u8| vec![Step::Write(1, state.interrupt_enable & !bit)];
    match iir & 0x0f {
        0x06 => vec![vec![Step::Read(5)], disable(0x04)],
        cause @ (0x04 | 0x0c) => {
            let level = [1, 4, 8, 14][usize::from(state.trigger)];
            let count = if cause == 0x04 { level } else { 1 };
            let clear = Step::Write(2, state.trigger << 6 | u8::from(state.fifo_enabled) | 0x02);
            // Without FIFOs, there is nothing that clears them, but this changes the mode.
            let clear = match state.fifo_enabled {
                true => clear,
                false => Step::Write(2, 0x01),
            };
            vec![vec![Step::Read(0); count], vec![clear], disable(0x01)]
        }
        // Reading the IIR was enough.
        0x02 => vec![vec![], vec![Step::Write(0, b'x')], disable(0x02)],
        cause => {
            assert_eq!(cause, 0x01);
            vec![vec![]]
        }
    }
}

/// All combinations of causes and enabled interrupts.
fn states_with_causes() -> Vec<SerialState> {
    let mut states = Vec::new();
    for (fifo_enabled, trigger, lengths) in [
        (false, 0, &[0, 1][..]),
        (true, 0, &[0, 1, 2, 16]),
        (true, 1, &[0, 1, 4, 5, 16]),
    ] {
        for (&len, flags) in lengths
            .iter()
            .flat_map(|len| (0..64).map(move |f| (len, f)))
        {
            states.push(SerialState {
                interrupt_enable: flags & 0x0f,
                fifo_enabled,
                trigger,
                modem_control: 0x08,
                transmitter_event: flags & 0x10 != 0,
                overrun: flags & 0x20 != 0,
                received: vec![b'r'; len],
                ..SerialState::default()
            });
        }
    }
    states
}

/// Handles one interrupt with a driver that looks at the IIR once. `choose` gets the number of the
/// [`ways_to_handle`] it, and returns the index of one. There can be other steps before the driver
/// looks, before or after its first access, and at the end. Returns `None` if there is no such way,
/// and otherwise whether a cause is left.
///
/// If the line is still active after that, there must have been an edge since the driver has read
/// the IIR. Otherwise, no interrupt ever comes again.
fn handle_one_cause(
    serial: &Serial<Sink>,
    input: &SerialInput,
    state: &SerialState,
    choose: impl FnOnce(usize) -> usize,
    others: [&[Step]; 4],
) -> Option<bool> {
    let take = |steps: &[Step]| steps.iter().for_each(|step| step.take(serial, input));
    let edges = || serial.lock().irq.as_ref().unwrap().edges();
    serial.set_state(state).unwrap();
    take(others[0]);
    let handled = edges();
    let iir = read(serial, 2);
    let ways = ways_to_handle(serial, iir);
    let actions = ways.get(choose(ways.len()))?;
    take(others[1]);
    // Otherwise, the driver would not reach the registers that it wants.
    write(serial, 3, 0);
    take(&actions[..actions.len().min(1)]);
    take(others[2]);
    take(actions.get(1..).unwrap_or_default());
    take(others[3]);
    let is_active = irq_is_active(serial);
    assert!(
        !is_active || edges() > handled,
        "{state:x?}, IIR {iir:#x}, then {actions:x?}, with {others:x?}"
    );
    Some(is_active)
}

#[test]
fn an_interrupt_follows_for_every_cause_that_is_left() {
    let [(serial, output), _] = connected();
    let input = fast_input();
    serial.connect(&input);
    let steps = Step::all();
    let mut left = 0;
    for state in states_with_causes() {
        let one = steps.iter().map(std::slice::from_ref);
        let places = one.flat_map(|step| (0..4).map(move |place| (place, step)));
        for (place, step) in places.chain([(0, &[][..])]) {
            let mut others = [&[][..]; 4];
            others[place] = step;
            let ways =
                (0..).map_while(|way| handle_one_cause(&serial, &input, &state, |_| way, others));
            left += ways.filter(|is_left| *is_left).count();
        }
        output.try_iter().for_each(drop);
    }
    assert!(left > 50_000, "{left}");
}

/// The same with many other steps.
#[test]
fn an_interrupt_follows_after_any_order_of_accesses() {
    let [(serial, output), _] = connected();
    let input = fast_input();
    serial.connect(&input);
    let (all, states) = (Step::all(), states_with_causes());
    let (mut checked, mut left) = (0, 0);
    for seed in 0..100_000 {
        let mut random = random_numbers(seed);
        let mut below = |limit: usize| (random() >> 16) as usize % limit;
        let mut steps = || -> Vec<_> { (0..below(4)).map(|_| all[below(all.len())]).collect() };
        let others = [steps(), steps(), steps(), steps()];
        let others = others.each_ref().map(|steps| &steps[..]);
        let state = &states[below(states.len())];
        let is_left = handle_one_cause(&serial, &input, state, below, others);
        checked += usize::from(is_left.is_some());
        left += usize::from(is_left == Some(true));
        output.try_iter().for_each(drop);
    }
    assert_eq!(checked, 100_000);
    assert!(left > 10_000, "{left}");
}

/// The orders that were found first. The driver has seen the received bytes in the IIR, and the
/// transmitter is empty too.
#[test]
fn bytes_make_an_interrupt_after_the_driver_has_turned_to_another_cause() {
    let (read_all, disable, enable) = ([Step::Read(0); 2], Step::Write(1, 2), Step::Write(1, 3));
    for steps in [
        &[disable, read_all[0], read_all[1], enable][..],
        &[disable, enable],
        &[Step::Write(2, 0x03)],
    ] {
        let [(serial, _output), _] = connected();
        let input = fast_input();
        serial.connect(&input);
        let edges = || serial.lock().irq.as_ref().unwrap().edges();
        write(&serial, 2, 0x01);
        write(&serial, 4, 0x08);
        write(&serial, 1, 0x03);
        input.send(b"ab");
        let handled = edges();
        assert_eq!(read(&serial, 2), 0xc4);
        steps.iter().for_each(|step| step.take(&serial, &input));
        input.send(&[b'c'; 16]);
        assert!(edges() > handled, "{steps:x?}");
    }
}

/// The LSR only ends the overrun, which only the loopback mode causes.
#[test]
fn bytes_make_an_interrupt_after_an_overrun() {
    let [(serial, _output), _] = connected();
    let input = fast_input();
    serial.connect(&input);
    let edges = || serial.lock().irq.as_ref().unwrap().edges();
    write(&serial, 1, 0x05);
    write(&serial, 4, 0x18);
    for byte in *b"ab" {
        write(&serial, 0, byte);
    }
    write(&serial, 4, 0x08);
    let handled = edges();
    assert_eq!(read(&serial, 2), 0x06);
    assert_eq!(read(&serial, 5), 0x63);
    assert_eq!(edges(), handled + 1);
    assert_eq!(read(&serial, 2), 0x04);
}
