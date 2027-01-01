//! `Subscribe`, with events that only the test has caused.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;

use tivisor_common::variables::Note;

use super::vm::{VM, asked, at, check, decide, fields, read as read_reply, running, status, text};
use super::*;
use crate::api::control::Reply;
use crate::api::descriptors::{Closer, MAX_KEPT};
use crate::api::events::{MAX_EVENTS, MAX_SIZE};
use crate::api::request::{Asked, Question};
use crate::api::server::MAX_LASTING;
use crate::api::{EndReason, Vm, warning_text};
use crate::bars::BarId;
use crate::clock::{ClockStatus, LONG_STOP};
use crate::config_space::{Bar, BarKind};
use crate::control::{Event, ResetReason, WaitCause};
use crate::device_names::DeviceId;
use crate::machine::PauseReasons;
use crate::pci::PciSlot;
use crate::vm::RamStatus;
use crate::vmgenid::GenerationId;

pub(super) const SUBSCRIBE: &str =
    r#"{"method":"io.github.tjst-t.tivisor.vm0.Subscribe","more":true}"#;

/// `SUBSCRIBE` with these parameters.
fn subscribe(parameters: &str) -> String {
    SUBSCRIBE.replace('}', &format!(",\"parameters\":{parameters}}}"))
}

/// One reply as a client sees it.
#[derive(Debug, PartialEq, Eq)]
struct Received {
    sequences: Vec<i64>,
    missed: bool,
    next: i64,
    continues: bool,
}

fn received(sequences: impl IntoIterator<Item = i64>, next: i64) -> Received {
    Received {
        sequences: sequences.into_iter().collect(),
        missed: false,
        next,
        continues: true,
    }
}

/// Checks a reply against the definition. Also returns its parameters.
fn take_apart(reply: &[u8]) -> (Received, Value) {
    let (&nul, message) = reply.split_last().unwrap();
    assert_eq!(nul, 0);
    assert!(reply.len() <= MESSAGE_SIZE, "{}", reply.len());
    let object = read_message(message, json::Limits::RESPONSE).unwrap();
    let continues = object.read_known(|members| members.optional::<bool>("continues"));
    let (error, parameters) = read_reply(reply);
    assert_eq!(error, None);
    check(fields("method", "Subscribe"), Some(&parameters));
    let (Some(Value::Array(events)), Some(&Value::Boolean(missed)), Some(&Value::Integer(next))) = (
        at(&parameters, "events"),
        at(&parameters, "missed"),
        at(&parameters, "next"),
    ) else {
        panic!("{parameters:?}");
    };
    let sequences = events.iter().map(|event| match at(event, "sequence") {
        Some(Value::Integer(sequence)) => *sequence,
        other => panic!("{other:?}"),
    });
    let received = Received {
        sequences: sequences.collect(),
        missed,
        next,
        continues: continues.unwrap() == Some(true),
    };
    (received, parameters)
}

/// All replies in the data, which ends with one.
fn replies(data: &[u8]) -> Vec<Received> {
    let messages = data.split_inclusive(|&byte| byte == 0);
    messages.map(|message| take_apart(message).0).collect()
}

/// The parameters of the first reply after this event.
fn after(events: &Events, position: u64) -> Value {
    take_apart(&events.after(position).write().unwrap().message).1
}

fn names() -> Vec<(PciSlot, DeviceId)> {
    vec![
        (1.into(), "rng/rng0".into()),
        (2.into(), "disks/disk0".into()),
    ]
}

/// A text that needs six bytes for each of its own.
fn long_text() -> String {
    "\u{1}".repeat(10_000)
}

/// Each event has the name and the details that the documentation tells.
#[test]
fn every_event_of_the_vm_has_a_name() {
    let error = || "no\n  more".to_owned();
    let bar = |slot| BarId { slot, bar: 4 };
    let clock = ClockStatus {
        same_tsc_offset: false,
        kvm_has_one_clock: false,
    };
    let cases = [
        (
            Event::Started {
                threads: Vec::new(),
                paused: false,
            },
            ("started", None, None, Some(vec![]), None),
        ),
        (
            Event::Started {
                threads: Vec::new(),
                paused: true,
            },
            ("started", None, None, Some(vec!["operator"]), None),
        ),
        (
            Event::Paused,
            ("paused", None, None, Some(vec!["operator"]), None),
        ),
        (
            Event::PausedForDisk,
            ("paused", None, None, Some(vec!["disk_error"]), None),
        ),
        (
            Event::PauseReasonsChanged(PauseReasons {
                operator: true,
                disk_error: true,
            }),
            (
                "pause_reasons_changed",
                None,
                None,
                Some(vec!["operator", "disk_error"]),
                None,
            ),
        ),
        (Event::Resumed, ("resumed", None, None, Some(vec![]), None)),
        (
            Event::Reset(ResetReason::Guest),
            ("reset", Some("guest"), None, None, None),
        ),
        (
            Event::Reset(ResetReason::TripleFault),
            ("reset", Some("triple_fault"), None, None, None),
        ),
        (
            Event::Reset(ResetReason::Operator),
            ("reset", Some("operator"), None, None, None),
        ),
        (
            Event::Failed { error: error() },
            ("failed", None, None, None, Some("no more")),
        ),
        (
            Event::DeviceFailed {
                slot: 1.into(),
                error: error(),
            },
            (
                "device_failed",
                None,
                Some("rng/rng0"),
                None,
                Some("no more"),
            ),
        ),
        (
            Event::VariablesFailed { error: error() },
            (
                "device_failed",
                Some("uefi_variables"),
                None,
                None,
                Some("no more"),
            ),
        ),
        (
            Event::DiskError {
                slot: 2.into(),
                error: error(),
            },
            (
                "disk_error",
                None,
                Some("disks/disk0"),
                None,
                Some("no more"),
            ),
        ),
        (
            Event::DiskWaits {
                slot: 2.into(),
                cause: WaitCause::NoSpace,
                error: error(),
            },
            (
                "disk_waits",
                None,
                Some("disks/disk0"),
                None,
                Some("no more"),
            ),
        ),
        (
            Event::IoNotFinished { slot: 2.into() },
            ("io_not_finished", None, Some("disks/disk0"), None, None),
        ),
    ];
    let memory = |size| Bar {
        kind: BarKind::Memory32,
        size,
    };
    let ports = Bar {
        kind: BarKind::Ports,
        size: 0x20,
    };
    let warnings = [
        (
            Event::SaveNotFinished,
            "save_not_finished",
            None,
            "the reset waits",
        ),
        (
            Event::BarHidden(bar(2.into())),
            "bar_hidden",
            Some("disks/disk0"),
            "BAR 4 of PCI slot 2 does not respond",
        ),
        (
            Event::BarsNotAssigned {
                bars: vec![
                    (bar(2.into()), memory(1 << 31)),
                    (
                        BarId {
                            slot: 2.into(),
                            bar: 0,
                        },
                        ports,
                    ),
                ],
            },
            "bars_not_assigned",
            Some("disks/disk0"),
            "the firmware found no usable addresses for some BARs, so the guest cannot use their \
             devices unless its operating system finds some, and may not start; one BAR that is \
             too large can be the reason for all of them: BAR 4 of PCI slot 2 (0x80000000 bytes of 32-bit memory), BAR 0 of PCI slot 2 \
             (0x20 I/O ports)",
        ),
        (
            // About several devices.
            Event::BarsNotAssigned {
                bars: vec![
                    (bar(1.into()), memory(1 << 20)),
                    (bar(2.into()), memory(1 << 12)),
                ],
            },
            "bars_not_assigned",
            None,
            "the firmware found no usable addresses",
        ),
        (
            Event::BarFailed {
                bar: bar(1.into()),
                error: error(),
            },
            "bar_failed",
            Some("rng/rng0"),
            "the host refused to register BAR 4 of PCI slot 1: no more",
        ),
        (
            // A device of the platform has no name.
            Event::BarNotRemoved {
                bar: bar(31.into()),
                error: error(),
            },
            "bar_not_removed",
            None,
            "the host refused to remove BAR 4 of PCI slot 31: no more",
        ),
        (
            Event::VariablesDelayed,
            "uefi_variables_delayed",
            None,
            "the guest changes its UEFI variables too often, so it has to wait",
        ),
        (
            Event::VariablesNotRenewable,
            "uefi_variables_not_renewable",
            None,
            "no other process can be started for the UEFI variables any more. The VM goes on, but if \
             they fail, it ends, and a reset is not possible",
        ),
        (
            Event::VariablesNote(Note::new("a file is broken")),
            "uefi_variables_note",
            None,
            "message from the process with the UEFI variables, not checked by TiVisor: \
             \"a file is broken\"",
        ),
        (
            Event::HugePagesMissing(RamStatus {
                checked: 1,
                ..RamStatus::default()
            }),
            "huge_pages_missing",
            None,
            "the host gave no 2 MiB page",
        ),
        (
            Event::HugePagesUnknown(RamStatus::default()),
            "huge_pages_unknown",
            None,
            "cannot check whether the host gave 2 MiB pages",
        ),
        (
            Event::SleepIgnored { sleep_type: 5 },
            "sleep_ignored",
            None,
            "ignored a request of the guest for sleep type 5",
        ),
        (
            Event::SignalNotSent { error: error() },
            "signal_not_sent",
            None,
            "the host refused to send the signal that stops a vCPU: no more; ",
        ),
        (
            Event::PauseNotAnnounced { error: error() },
            "pause_not_announced",
            None,
            "the host refused to tell the guest about a pause: no more; ",
        ),
        (
            Event::ClockNotShared(clock),
            "clock_not_shared",
            None,
            "the vCPUs do not share one clock",
        ),
        (
            Event::MsrsNotSaved {
                msrs: vec![(0, 0x10), (1, 0xc000_0080)],
            },
            "msrs_not_saved",
            None,
            "the saved state has no values for some MSRs, which have their initial ones now: \
             0x10 of vCPU 0, 0xc0000080 of vCPU 1",
        ),
        (
            Event::MsrsLeftOut {
                msrs: vec![(3, 0x11)],
            },
            "msrs_left_out",
            None,
            "the saved state has values for some MSRs that this host does not have, and the guest \
             does not notice that: 0x11 of vCPU 3",
        ),
        (
            Event::RealTimeWentBack {
                by: Duration::from_nanos(1_500_234_567),
            },
            "real_time_went_back",
            None,
            "the clock of this host is 1.500 s behind the time at which the VM was saved, so the VM \
             continues with the time of the save",
        ),
        (
            Event::LongStop {
                stopped: LONG_STOP + Duration::from_nanos(1),
            },
            "long_stop",
            None,
            "the guest was stopped for 601 s, so programs in it can read wrong times for a moment \
             now",
        ),
        (
            Event::LongStop {
                stopped: LONG_STOP + Duration::from_secs(1),
            },
            "long_stop",
            None,
            "the guest was stopped for 601 s, so programs in it can read wrong times for a moment \
             now",
        ),
    ];
    let events = Events::default();
    for (i, (event, expected)) in (1..).zip(&cases) {
        assert_eq!(warning_text(event), None);
        events.add(7, event, &names());
        let reply = after(&events, i - 1);
        let (kind, code, device, reasons, message) = expected;
        let member = |name: &str| at(&reply, &format!("events.0.{name}"));
        assert_eq!(member("sequence"), Some(&Value::Integer(i as i64)));
        assert_eq!(member("boot"), Some(&Value::Integer(7)));
        assert_eq!(member("kind"), Some(&text(kind)));
        assert_eq!(member("code"), code.map(text).as_ref(), "{kind}");
        assert_eq!(member("device"), device.map(text).as_ref(), "{kind}");
        let reasons = reasons.as_ref();
        let reasons =
            reasons.map(|reasons| Value::Array(reasons.iter().map(|r| text(r)).collect()));
        assert_eq!(member("pause_reasons"), reasons.as_ref(), "{kind}");
        assert_eq!(member("message"), message.map(text).as_ref(), "{kind}");
    }
    let start = cases.len() as u64;
    for (i, (event, code, device, message)) in (start..).zip(warnings) {
        assert!(warning_text(&event).is_some());
        events.add(7, &event, &names());
        let reply = after(&events, i);
        let member = |name: &str| at(&reply, &format!("events.0.{name}"));
        assert_eq!(member("kind"), Some(&text("warning")));
        assert_eq!(member("code"), Some(&text(code)));
        assert_eq!(member("device"), device.map(text).as_ref(), "{code}");
        assert_eq!(member("pause_reasons"), None);
        let Some(Value::String(text)) = member("message") else {
            panic!("{code}");
        };
        assert!(text.starts_with(message), "{text}");
    }
}

/// Clients cannot learn of these yet, so they must not find a gap in the numbers either.
#[test]
fn an_event_without_a_name_is_not_counted() {
    let events = Events::default();
    events.add(0, &Event::Paused, &[]);
    let id = GenerationId::from_bytes([1; 16]);
    events.add(0, &Event::NewGenerationId(id), &[]);
    assert_eq!(events.last(), 1);
    events.add(0, &Event::Resumed, &[]);
    let (received_now, reply) = take_apart(&events.after(1).write().unwrap().message);
    assert_eq!(received_now, received([2], 2));
    assert_eq!(at(&reply, "events.0.kind"), Some(&text("resumed")));
}

/// The time is that of the event, and not that of the reply.
#[test]
fn an_event_has_its_time() {
    let now = || {
        let time = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        time.unwrap().as_millis() as i64
    };
    let events = Events::default();
    let before = now();
    events.add(0, &Event::Paused, &[]);
    let after_it = now();
    thread::sleep(5 * MS);
    let reply = after(&events, 0);
    let Some(&Value::Integer(time)) = at(&reply, "events.0.time_ms") else {
        panic!("{reply:?}");
    };
    assert!(
        (before..=after_it).contains(&time),
        "{before} {time} {after_it}"
    );
}

#[test]
fn the_end_is_the_last_event_and_has_a_reason() {
    for (reason, code) in [
        (EndReason::PoweredOff, "powered_off"),
        (EndReason::Terminated, "terminated"),
        (EndReason::Signal, "signal"),
        (EndReason::Error, "error"),
    ] {
        let events = Events::default();
        events.add_shutting_down(3, "sigterm");
        assert!(!events.is_over());
        events.add_end(3, reason, Some("why".into()));
        assert!(events.is_over());
        // Nothing is counted any more.
        events.add(3, &Event::Paused, &[]);
        events.add_shutting_down(3, "sigint");
        events.add_end(4, EndReason::Error, None);
        assert_eq!(events.last(), 2);
        let message = events.after(0).write().unwrap();
        assert!(message.is_last);
        let (received, reply) = take_apart(&message.message);
        assert_eq!(
            received,
            Received {
                sequences: vec![1, 2],
                missed: false,
                next: 2,
                continues: false
            }
        );
        for (path, expected) in [
            ("0.kind", "shutting_down"),
            ("0.code", "sigterm"),
            ("1.kind", "ended"),
            ("1.code", code),
            ("1.message", "why"),
        ] {
            assert_eq!(at(&reply, &format!("events.{path}")), Some(&text(expected)));
        }
        assert_eq!(at(&reply, "events.1.boot"), Some(&Value::Integer(3)));
    }
}

/// The limits of the documentation (7). The memory does not depend on the text of the guest either.
#[test]
fn a_text_is_shortened() {
    let events = Events::default();
    let error = || long_text();
    events.add(0, &Event::Failed { error: error() }, &[]);
    events.add(
        0,
        &Event::DeviceFailed {
            slot: 1.into(),
            error: error(),
        },
        &names(),
    );
    events.add_end(0, EndReason::Error, Some(error()));
    let reply = after(&events, 0);
    for (i, limit) in [4096, 1024, 4096].into_iter().enumerate() {
        let Some(Value::String(message)) = at(&reply, &format!("events.{i}.message")) else {
            panic!("{i}");
        };
        let message = message.strip_suffix('…').unwrap();
        // Each is "\u0001" in the message, and the ellipsis has three bytes.
        assert_eq!(message.len(), (limit - 3) / 6, "{i}");
    }
    let events = Events::default();
    events.add_end(0, EndReason::Signal, Some("é".repeat(512)));
    let whole = after(&events, 0);
    assert_eq!(
        at(&whole, "events.0.message"),
        Some(&text(&"é".repeat(512)))
    );
}

#[test]
fn the_oldest_events_are_lost() {
    let events = Events::default();
    for _ in 0..MAX_EVENTS {
        events.add(0, &Event::Paused, &[]);
    }
    let all = |events: &Events, position| {
        let mut position = position;
        let mut all = Vec::new();
        while !events.after(position).is_empty() {
            let reply = events.after(position).write().unwrap();
            position = reply.position;
            all.extend(replies(&reply.message));
        }
        all
    };
    let result = all(&events, 0);
    assert!(result.iter().all(|reply| !reply.missed));
    let sequences: Vec<_> = result.into_iter().flat_map(|r| r.sequences).collect();
    assert_eq!(sequences, (1..=256).collect::<Vec<_>>());
    // One more, so the first one is gone.
    events.add(0, &Event::Resumed, &[]);
    for (position, missed) in [(0, true), (1, false), (2, false), (256, false)] {
        let result = all(&events, position);
        assert_eq!(result[0].missed, missed, "{position}");
        assert!(result[1..].iter().all(|reply| !reply.missed));
        let sequences: Vec<_> = result.into_iter().flat_map(|r| r.sequences).collect();
        let first = position.max(1) as i64 + 1;
        assert_eq!(sequences, (first..=257).collect::<Vec<_>>());
    }

    // Large ones also have a limit together, so there are fewer of them.
    let failed = Event::Failed {
        error: "x".repeat(10_000),
    };
    for _ in 0..MAX_EVENTS {
        events.add(0, &failed, &[]);
    }
    let result = all(&events, 257);
    assert!(result[0].missed);
    // Not all of them fit into one reply.
    assert!(result.len() > 1);
    assert!(result[1..].iter().all(|reply| !reply.missed));
    let sequences: Vec<_> = result.into_iter().flat_map(|r| r.sequences).collect();
    let count = sequences.len();
    assert!(
        (MAX_SIZE / 4500..=MAX_SIZE / 4096).contains(&count),
        "{count}"
    );
    let last = 257 + MAX_EVENTS as i64;
    assert_eq!(
        sequences,
        (last + 1 - count as i64..=last).collect::<Vec<_>>()
    );
}

/// The last event does not fit into the first reply, so that is not the last one.
#[test]
fn only_the_reply_with_the_last_event_is_the_last_one() {
    let events = Events::default();
    let error = || "x".repeat(4000);
    for _ in 0..40 {
        events.add(0, &Event::Failed { error: error() }, &[]);
    }
    events.add_end(0, EndReason::Error, None);
    let mut position = 0;
    let mut replies = 0;
    loop {
        let reply = events.after(position).write().unwrap();
        let received = take_apart(&reply.message).0;
        replies += 1;
        position = reply.position;
        assert_eq!(reply.is_last, position == 41);
        assert_eq!(received.continues, position != 41);
        if reply.is_last {
            break;
        }
    }
    assert!(replies > 1);
}

#[test]
fn a_new_subscriber_can_choose_where_it_begins() {
    let events = Events::default();
    assert_eq!(events.begin(None), Some(0));
    assert_eq!(events.begin(Some(0)), Some(0));
    assert_eq!(events.begin(Some(1)), None);
    events.add(0, &Event::Paused, &[]);
    events.add(0, &Event::Resumed, &[]);
    assert_eq!(events.begin(None), Some(2));
    assert_eq!(events.begin(Some(1)), Some(1));
    assert_eq!(events.begin(Some(3)), None);
    // Whoever comes too late still learns how the VM has ended. But who knows it gets it only once.
    events.add_end(0, EndReason::PoweredOff, None);
    assert_eq!(events.begin(None), Some(2));
    assert_eq!(events.begin(Some(3)), Some(3));
    let last = events.after(3).write().unwrap();
    let expected = Received {
        continues: false,
        ..received([], 3)
    };
    assert_eq!(take_apart(&last.message).0, expected);
}

#[test]
fn a_subscription_is_checked_before_it_begins() {
    let ask = |request: &str, descriptors| answer(request.as_bytes(), descriptors);
    let question = |after| asked(Question::Subscribe { after });
    assert_eq!(ask(SUBSCRIBE, 0), Answer::Ask(question(None)));
    let request = subscribe(r#"{"after":7,"instance":"00ff"}"#);
    let expected = Asked {
        instance: Some("00ff".into()),
        descriptors: 1,
        ..question(Some(7))
    };
    assert_eq!(ask(&request, 1), Answer::Ask(expected));

    let error = |name: &str| Some(format!("org.varlink.service.{name}"));
    for more in [
        "",
        r#","more":false"#,
        r#","more":null"#,
        r#","more":false,"parameters":1"#,
    ] {
        let request = SUBSCRIBE.replace(r#","more":true"#, more);
        let Answer::Reply(reply) = ask(&request, 0) else {
            panic!("{request}");
        };
        assert_eq!(parse(&reply), (error("ExpectedMore"), vec![]));
        let oneway = request.replacen('{', r#"{"oneway":true,"#, 1);
        assert_eq!(ask(&oneway, 0), Answer::Nothing);
    }
    for (parameters, name) in [
        (r#"{"after":-1}"#, "after"),
        (r#"{"after":"1"}"#, "after"),
        (r#"{"instance":1}"#, "instance"),
        (r#"{"before":1}"#, "before"),
    ] {
        let Answer::Reply(reply) = ask(&subscribe(parameters), 0) else {
            panic!("{parameters}");
        };
        let expected = vec![("parameter".into(), text(name))];
        assert_eq!(parse(&reply), (error("InvalidParameter"), expected));
    }
    // Nobody would get the events.
    let oneway = SUBSCRIBE.replacen('{', r#"{"oneway":true,"#, 1);
    assert_eq!(ask(&oneway, 0), Answer::Nothing);

    for (instance, after, has_room, descriptors, expected) in [
        (None, None, true, 0, None),
        (Some("00ff"), Some(0), true, 0, None),
        // The order of 6.4. The numbers of another process mean nothing here.
        (Some("00fe"), Some(1), false, 1, Some("OtherInstance")),
        (Some("00ff"), Some(1), false, 1, Some("InvalidParameter")),
        (None, Some(0), false, 1, Some("TooManyConnections")),
        (None, Some(0), true, 1, Some("DescriptorRejected")),
    ] {
        let asked = Asked {
            instance: instance.map(str::to_owned),
            has_room,
            descriptors,
            ..question(after)
        };
        let reply = decide(Fake::new(|| status(Vm::Creating)), &asked);
        match (reply, expected) {
            (Reply::Subscribe(0), None) => {}
            (Reply::Send(reply), Some("InvalidParameter")) => {
                let expected = vec![("parameter".into(), text("after"))];
                assert_eq!(parse(&reply), (error("InvalidParameter"), expected));
            }
            (Reply::Send(reply), Some(expected)) => {
                assert_eq!(read_reply(&reply).0, Some(format!("{VM}.{expected}")));
            }
            _ => panic!("{asked:?}"),
        }
    }
}

/// A connection that has subscribed. Its first reply is taken.
fn subscribed() -> Pair {
    let mut pair = Pair::new();
    pair.connection.subscribe(0);
    assert_eq!(pair.work(), Ok(Next::Event));
    // At once, so that the client knows that it will not miss anything from now on.
    assert_eq!(replies(&pair.received()), [received([], 0)]);
    pair
}

#[test]
fn a_subscriber_gets_each_event_once() {
    let mut pair = subscribed();
    let events = pair.shared.events.clone();
    // There is no limit for the time without an event, and nothing is sent.
    assert_eq!(pair.at(3_600_000 * MS).work(), Ok(Next::Event));
    assert!(pair.received().is_empty());
    events.add(0, &Event::Paused, &[]);
    assert_eq!(pair.work(), Ok(Next::Event));
    assert_eq!(replies(&pair.received()), [received([1], 1)]);
    events.add(0, &Event::Resumed, &[]);
    events.add(0, &Event::Paused, &[]);
    assert_eq!(pair.work(), Ok(Next::Event));
    assert_eq!(replies(&pair.received()), [received([2, 3], 3)]);
    // Further requests are not answered.
    pair.send(&terminated(INFO));
    assert_eq!(pair.work(), Ok(Next::Event));
    assert!(pair.received().is_empty());
    events.add_end(0, EndReason::PoweredOff, None);
    assert_eq!(pair.work(), Err(Closed));
    let expected = Received {
        continues: false,
        ..received([4], 4)
    };
    assert_eq!(replies(&pair.received()), [expected]);
}

/// It keeps one message for the client, and not all events.
#[test]
fn a_subscriber_that_is_too_slow_loses_events_and_learns_that() {
    let mut pair = subscribed();
    pair.shrink_buffer();
    let events = pair.shared.events.clone();
    let add = |count: usize| (0..count).for_each(|_| events.add(0, &Event::Paused, &[]));
    add(200);
    let deadline = |pair: &Pair| Ok(Next::Writable(pair.now + 60_000 * MS));
    assert_eq!(pair.work(), deadline(&pair));
    // Those of the message are gone from the buffer, and some more.
    add(1000);
    let mut data = Vec::new();
    while pair.work() != Ok(Next::Event) {
        data.extend(pair.received());
    }
    data.extend(pair.received());
    let result = replies(&data);
    let missed: Vec<_> = result.iter().map(|reply| reply.missed).collect();
    assert_eq!(missed[..2], [false, true]);
    assert!(!missed[2..].contains(&true), "{missed:?}");
    assert_eq!(result[0].sequences[0], 1);
    assert_eq!(result[1].sequences[0], 1200 - 255);
    assert_eq!(result.last().unwrap().next, 1200);
    let sequences = result[1..].iter().flat_map(|reply| &reply.sequences);
    assert!(sequences.copied().eq(1200 - 255..=1200));
}

#[test]
fn a_subscriber_has_to_take_something_in_60_seconds() {
    let mut pair = subscribed();
    pair.shrink_buffer();
    let events = pair.shared.events.clone();
    (0..256).for_each(|_| events.add(0, &Event::Paused, &[]));
    let deadline = pair.now + 60_000 * MS;
    assert_eq!(pair.work(), Ok(Next::Writable(deadline)));
    assert_eq!(pair.at(59_999 * MS).work(), Ok(Next::Writable(deadline)));
    // Unlike the reply of another method, this can take as long as it wants if it continues.
    assert!(!pair.received().is_empty());
    let deadline = pair.now + 60_000 * MS;
    assert_eq!(pair.work(), Ok(Next::Writable(deadline)));
    // Taken at the last moment, and this side is late.
    assert!(!pair.received().is_empty());
    assert!(pair.at(60_000 * MS).work().is_ok());
    assert_eq!(pair.at(60_000 * MS).work(), Err(Closed));
}

/// `is_answering` tells for whom the end of the process waits.
#[test]
fn only_what_a_subscriber_gets_soon_is_waited_for() {
    let events = Events::default();
    let mut pair = Pair::new();
    pair.shared.events = events.clone();
    pair.connection.subscribe(0);
    assert!(pair.connection.is_answering(&events));
    pair.work().unwrap();
    // Nobody knows when the next event comes.
    assert!(!pair.connection.is_answering(&events));
    pair.shrink_buffer();
    (0..256).for_each(|_| events.add(0, &Event::Paused, &[]));
    pair.work().unwrap();
    assert!(pair.connection.is_answering(&events));
    while pair.work() != Ok(Next::Event) {
        pair.received();
    }
    assert!(!pair.connection.is_answering(&events));
    events.add_end(0, EndReason::PoweredOff, None);
    assert!(pair.connection.is_answering(&events));
}

/// A server whose VM has these events. The time for a subscriber that takes nothing is longer than
/// usual, because the host can be busy.
fn serve(events: &Events) -> Running {
    serve_with(events, Closer::new().unwrap())
}

fn serve_with(events: &Events, closer: Closer) -> Running {
    let events = events.clone();
    let sequence = events.clone();
    let mut operator = Fake::new(move || crate::api::Status {
        sequence: sequence.last(),
        ..status(Vm::Created(running()))
    });
    operator.events = events;
    let limits = Limits {
        events: TIMEOUT,
        ..Limits::DEFAULT
    };
    Running::with_closer(0, limits, answer, operator, closer)
}

/// The next reply of a subscriber.
fn next(client: &mut UnixStream) -> Received {
    let reply = receive_reply(client).unwrap().expect("a reply");
    take_apart(&reply).0
}

/// Subscribes, and takes the first reply.
fn follow(server: &Running) -> UnixStream {
    let mut client = server.connect();
    client.write_all(&terminated(SUBSCRIBE)).unwrap();
    let first = next(&mut client);
    assert!(first.sequences.is_empty() && !first.missed && first.continues);
    client
}

#[test]
fn an_event_wakes_all_subscribers_and_the_others_can_still_ask() {
    let events = Events::default();
    events.add(0, &Event::Paused, &[]);
    let server = serve(&events);
    let mut clients = [0; 3].map(|_| follow(&server));
    for i in 2..20 {
        events.add(0, &Event::Paused, &[]);
        for client in &mut clients {
            assert_eq!(next(client), received([i], i));
        }
        let info = call(&mut server.connect(), INFO).unwrap();
        assert_eq!(info, Some(reply(INFO)));
    }
    // From an earlier event on.
    let mut client = server.connect();
    client
        .write_all(&terminated(&subscribe(r#"{"after":17,"instance":"00ff"}"#)))
        .unwrap();
    assert_eq!(next(&mut client), received([18, 19], 19));
    events.add_end(0, EndReason::Terminated, None);
    for client in clients.iter_mut().chain([&mut client]) {
        let expected = Received {
            continues: false,
            ..received([20], 20)
        };
        assert_eq!(next(client), expected);
        assert!(is_closed(client));
    }
    // One that comes too late.
    let mut client = server.connect();
    client.write_all(&terminated(SUBSCRIBE)).unwrap();
    assert_eq!(next(&mut client).sequences, [20]);
    assert!(is_closed(&mut client));
}

#[test]
fn a_refused_subscription_leaves_the_connection_usable() {
    let events = Events::default();
    let server = serve(&events);
    let mut client = server.connect();
    for (parameters, error) in [
        (r#"{"after":1}"#, "org.varlink.service.InvalidParameter"),
        (
            r#"{"after":1,"instance":"00fe"}"#,
            "io.github.tjst-t.tivisor.vm0.OtherInstance",
        ),
    ] {
        let reply = call(&mut client, &subscribe(parameters)).unwrap().unwrap();
        assert_eq!(read_reply(&reply).0.as_deref(), Some(error));
    }
    let request = terminated(SUBSCRIBE);
    let null = fs::File::open("/dev/null").unwrap();
    send_descriptors(&client, &request, &[null.as_raw_fd()]).unwrap();
    let reply = receive_reply(&mut client).unwrap().unwrap();
    let error = format!("{VM}.DescriptorRejected");
    assert_eq!(read_reply(&reply).0, Some(error));
    client.write_all(&request).unwrap();
    assert_eq!(next(&mut client), received([], 0));
}

/// Ends the connection. A close alone would not do that at once if another test has just started a
/// process, because that one can still have the connection.
fn leave(client: &UnixStream) {
    client.shutdown(std::net::Shutdown::Both).unwrap();
}

/// There is no event, so only the end of the connection can tell it. Otherwise clients that come and
/// go would use up all connections.
#[test]
fn a_subscriber_that_is_gone_makes_room_for_others() {
    let events = Events::default();
    let server = serve(&events);
    for _ in 0..3 {
        let clients = [0; MAX_LASTING].map(|_| follow(&server));
        for mut client in clients {
            // Also with something that the server has not read.
            client.write_all(b"more").unwrap();
            leave(&client);
        }
    }
}

/// Such a connection can wait for as long as other files need to be closed. The others do not.
#[test]
fn a_subscriber_that_waits_for_its_end_makes_room_for_others() {
    let (closer, files) = Closer::stuck();
    let events = Events::default();
    let server = serve_with(&events, closer.clone());
    let mut other = server.connect();
    assert_eq!(call(&mut other, INFO).unwrap(), Some(reply(INFO)));
    let clients = [0; MAX_LASTING].map(|_| follow(&server));
    let file = std::fs::File::open("/dev/null").unwrap();
    let kept = [(); MAX_KEPT].map(|()| closer.keep(file.try_clone().unwrap().into()));
    // The connection has a file that nobody has taken, so there is no room for its end.
    send_descriptors(&clients[0], b"more", &[file.as_raw_fd()]).unwrap();
    leave(&clients[0]);
    let first = call(&mut other, SUBSCRIBE).unwrap().unwrap();
    assert_eq!(take_apart(&first).0, received([], 0));
    // It really waits.
    assert_eq!(files.try_iter().count(), 0);
    drop(kept);
}

/// However many follow the events, an operator can still ask for something else.
#[test]
fn some_connections_are_left_for_short_requests() {
    let events = Events::default();
    let server = serve(&events);
    let mut others = [0; 4].map(|_| server.connect());
    for client in &mut others {
        // There is no such event, so these are no subscribers either.
        let refused = call(client, &subscribe(r#"{"after":1}"#)).unwrap().unwrap();
        let error = "org.varlink.service.InvalidParameter";
        assert_eq!(read_reply(&refused).0.as_deref(), Some(error));
    }
    let mut clients = [0; MAX_LASTING].map(|_| follow(&server));
    for client in &mut others {
        for _ in 0..2 {
            let refused = call(client, SUBSCRIBE).unwrap().unwrap();
            let (error, parameters) = read_reply(&refused);
            assert_eq!(error, Some(format!("{VM}.TooManyConnections")));
            check(fields("error", "TooManyConnections"), Some(&parameters));
            // It is no subscriber, so it can go on.
            assert_eq!(call(client, INFO).unwrap(), Some(reply(INFO)));
        }
    }
    // One place is free now, because those that were refused do not count.
    let (gone, clients) = clients.split_first_mut().unwrap();
    leave(gone);
    let first = call(&mut others[0], SUBSCRIBE).unwrap().unwrap();
    assert_eq!(take_apart(&first).0, received([], 0));
    let refused = call(&mut others[1], SUBSCRIBE).unwrap().unwrap();
    let error = format!("{VM}.TooManyConnections");
    assert_eq!(read_reply(&refused).0, Some(error));
    events.add(0, &Event::Paused, &[]);
    for client in clients.iter_mut().chain(&mut others[..1]) {
        assert_eq!(next(client), received([1], 1));
    }
}

static IS_BUSY: AtomicBool = AtomicBool::new(false);

/// The server does nothing else from this request until the test changes `IS_BUSY` back.
const WAIT: &str = "wait";

fn answer_or_wait(message: &[u8], descriptors: usize) -> Answer {
    if message != WAIT.as_bytes() {
        return answer(message, descriptors);
    }
    IS_BUSY.store(true, Ordering::SeqCst);
    while IS_BUSY.load(Ordering::SeqCst) {
        thread::park_timeout(MS);
    }
    Answer::Nothing
}

/// Until the server does nothing else because of [`WAIT`].
fn wait_until_busy() {
    let start = Instant::now();
    while !IS_BUSY.load(Ordering::SeqCst) {
        assert!(start.elapsed() < TIMEOUT);
        thread::sleep(MS);
    }
}

/// The server can learn both at the same time.
#[test]
fn a_request_after_the_end_of_a_subscriber_has_room() {
    let operator = Fake::new(|| status(Vm::Creating));
    let events = operator.events.clone();
    let server = Running::with_operator(0, Limits::DEFAULT, answer_or_wait, operator);
    // The first one has the first place.
    let mut client = server.connect();
    assert_eq!(call(&mut client, INFO).unwrap(), Some(reply(INFO)));
    let mut clients = [0; MAX_LASTING].map(|_| follow(&server));
    let mut other = server.connect();
    other.write_all(&terminated(WAIT)).unwrap();
    wait_until_busy();
    leave(clients.last().unwrap());
    client.write_all(&terminated(SUBSCRIBE)).unwrap();
    IS_BUSY.store(false, Ordering::SeqCst);
    assert_eq!(next(&mut client), received([], 0));

    // The server sends an event to the subscribers, and then does this request before it looks at
    // the subscribers again.
    let mut last = server.connect();
    other.write_all(&terminated(WAIT)).unwrap();
    wait_until_busy();
    events.add(0, &Event::Paused, &[]);
    last.write_all(&terminated(WAIT)).unwrap();
    IS_BUSY.store(false, Ordering::SeqCst);
    wait_until_busy();
    assert_eq!(next(&mut clients[0]), received([1], 1));
    leave(&clients[0]);
    let mut client = other;
    client.write_all(&terminated(SUBSCRIBE)).unwrap();
    IS_BUSY.store(false, Ordering::SeqCst);
    assert_eq!(next(&mut client), received([], 1));

    // The same, but nobody has gone. One subscriber has only begun to read again.
    let failed = Event::DeviceFailed {
        slot: 1.into(),
        error: "x".repeat(1000),
    };
    // More than the sockets can hold.
    (0..2_000).for_each(|_| events.add(0, &failed, &names()));
    while next(&mut client).next < 2_001 {}
    let mut other = server.connect();
    assert_eq!(call(&mut other, INFO).unwrap(), Some(reply(INFO)));
    last.write_all(&terminated(WAIT)).unwrap();
    wait_until_busy();
    other.write_all(&terminated(WAIT)).unwrap();
    IS_BUSY.store(false, Ordering::SeqCst);
    wait_until_busy();
    let slow = &mut clients[1];
    slow.set_nonblocking(true).unwrap();
    let end = slow.read_to_end(&mut Vec::new()).unwrap_err();
    assert_eq!(end.kind(), ErrorKind::WouldBlock);
    last.write_all(&terminated(SUBSCRIBE)).unwrap();
    IS_BUSY.store(false, Ordering::SeqCst);
    let refused = receive_reply(&mut last).unwrap().unwrap();
    let error = format!("{VM}.TooManyConnections");
    assert_eq!(read_reply(&refused).0, Some(error));
}

/// Until it is known whether a request is refused, it counts. Otherwise too many could be accepted.
#[test]
fn requests_without_an_answer_need_room_too() {
    let (sender, asked) = channel();
    let gate = Arc::new(Mutex::new(()));
    let for_status = Arc::clone(&gate);
    let operator = Fake::new(move || {
        let _ = sender.send(());
        drop(for_status.lock());
        status(Vm::Creating)
    });
    let server = Running::with_operator(0, Limits::DEFAULT, answer, operator);
    let _clients = [0; MAX_LASTING - 1].map(|_| follow(&server));
    let closed = gate.lock().unwrap();
    // The thread that decides about the subscribers waits for the test.
    let mut busy = server.connect();
    busy.write_all(&terminated(&format!(r#"{{"method":"{VM}.GetStatus"}}"#)))
        .unwrap();
    asked.recv_timeout(TIMEOUT).unwrap();
    let mut others = [0; 2].map(|_| server.connect());
    for client in &mut others {
        client.write_all(&terminated(SUBSCRIBE)).unwrap();
    }
    // The other thread replies to this. It has seen the requests before the second one.
    let mut info = server.connect();
    for _ in 0..2 {
        assert_eq!(call(&mut info, INFO).unwrap(), Some(reply(INFO)));
    }
    drop(closed);
    let replies = others.map(|mut client| {
        let reply = receive_reply(&mut client).unwrap().unwrap();
        read_reply(&reply).0
    });
    let accepted = replies.iter().filter(|error| error.is_none()).count();
    assert_eq!(accepted, 1, "{replies:?}");
}

#[test]
fn a_subscriber_that_only_receives_still_gets_events() {
    let events = Events::default();
    let server = serve(&events);
    let mut client = follow(&server);
    client.shutdown(std::net::Shutdown::Write).unwrap();
    for i in 1..4 {
        thread::sleep(5 * MS);
        events.add(0, &Event::Paused, &[]);
        assert_eq!(next(&mut client), received([i], i));
    }
}

/// Most subscribers read nothing. Nobody who adds an event waits, also at the end.
#[test]
fn subscribers_that_read_nothing_stop_nobody() {
    let events = Events::default();
    let server = serve(&events);
    let mut stuck: Vec<_> = (1..MAX_LASTING).map(|_| follow(&server)).collect();
    let mut reader = follow(&server);
    let mut other = server.connect();
    let failed = Event::DeviceFailed {
        slot: 1.into(),
        error: "x".repeat(1000),
    };
    let mut position = 0;
    // More than the sockets can hold.
    for _ in 0..2_000 {
        events.add(0, &failed, &names());
    }
    let start = Instant::now();
    while position < 2_000 {
        assert!(start.elapsed() < TIMEOUT);
        position = next(&mut reader).next;
    }
    assert_eq!(call(&mut other, INFO).unwrap(), Some(reply(INFO)));

    events.add_end(0, EndReason::PoweredOff, None);
    let replies = server.server.as_ref().unwrap().replies();
    let before = Instant::now();
    replies.finish(20 * MS);
    assert!(before.elapsed() >= 20 * MS);
    let end = next(&mut reader);
    assert_eq!((end.sequences, end.continues), (vec![2001], false));
    // They only have what the sockets have, and then the last events.
    let client = &mut stuck[0];
    let mut missed = 0;
    loop {
        let reply = next(client);
        missed += usize::from(reply.missed);
        if !reply.continues {
            assert_eq!(reply.next, 2001);
            break;
        }
    }
    // More than once if the events came faster than the server could write them.
    assert!(missed >= 1);
    // Now that all have the end, nobody is waited for.
    for client in &mut stuck[1..] {
        while next(client).continues {}
    }
    replies.finish(TIMEOUT);
    assert!(before.elapsed() < TIMEOUT);
}

/// The process ends after that, so this would be lost.
#[test]
fn the_end_waits_until_the_subscribers_have_the_last_event() {
    let events = Events::default();
    let server = serve(&events);
    let replies = server.server.as_ref().unwrap().replies();
    let start = Instant::now();
    let mut client = follow(&server);
    // Without the last event, there is nothing to wait for.
    replies.finish(TIMEOUT);
    (0..100).for_each(|_| events.add(0, &Event::Paused, &[]));
    events.add_end(0, EndReason::PoweredOff, None);
    replies.finish(TIMEOUT);
    assert!(start.elapsed() < TIMEOUT);
    // It is in the socket already.
    client.set_nonblocking(true).unwrap();
    let mut next_event = 1;
    loop {
        let reply = next(&mut client);
        for sequence in reply.sequences {
            assert_eq!(sequence, next_event);
            next_event += 1;
        }
        if !reply.continues {
            break;
        }
    }
    assert_eq!(next_event, 102);
}

/// Many threads add events at the same time as the state is read.
#[test]
fn the_numbers_have_no_gap_and_no_order_but_one() {
    let events = Events::default();
    let server = serve(&events);
    let mut client = follow(&server);
    thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| (0..50).for_each(|_| events.add(0, &Event::Paused, &[])));
        }
        let mut position = 0;
        while position < 200 {
            let reply = next(&mut client);
            assert!(!reply.missed);
            for sequence in reply.sequences {
                position += 1;
                assert_eq!(sequence, position);
            }
            assert!(events.last() >= position as u64);
        }
    });
    assert_eq!(events.last(), 200);
}
