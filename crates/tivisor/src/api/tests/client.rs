//! The client of `tivisor`, with servers that send anything.

use std::path::Path;

use super::vm::{running, status};
use super::*;
use crate::api::Vm;
use crate::api::client::{
    self, After, ClientError, Format, Identity, Operation, call as call_with_timeout,
};
use crate::api::request::{Question, VM, answer_question};
use crate::devices::Health;
use crate::machine::{Activity, MachineStatus, PauseReasons, ResetStatistics, VmState};

/// The next connection, if there is one in time.
fn accept(listener: &UnixListener, timeout: Duration) -> io::Result<UnixStream> {
    listener.set_nonblocking(true)?;
    let start = Instant::now();
    loop {
        match listener.accept() {
            // The connection waits again, also if the listener does not.
            Ok((socket, _)) => return Ok(socket),
            Err(e) if e.kind() == ErrorKind::WouldBlock && start.elapsed() < timeout => {
                thread::sleep(Duration::from_millis(1));
            }
            Err(e) => return Err(e),
        }
    }
}

#[test]
fn a_test_does_not_wait_forever_for_its_client() {
    let directory = Directory::for_sockets();
    let listener = UnixListener::bind(directory.0.join("api")).unwrap();
    let error = accept(&listener, Duration::from_millis(20)).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::WouldBlock);
}

/// Gives one client this reply, and then closes the connection. Returns what the client does.
fn receive<T>(reply: Vec<u8>, client: impl FnOnce(&Path) -> T) -> T {
    let expected = r#"{"method":"io.github.tjst-t.tivisor.vm0.GetStatus"}"#;
    receive_for(expected, reply, client)
}

/// As `receive`, for a client that sends this request.
fn receive_for<T>(expected: &str, reply: Vec<u8>, client: impl FnOnce(&Path) -> T) -> T {
    let directory = Directory::for_sockets();
    let path = directory.0.join("api");
    let listener = UnixListener::bind(&path).unwrap();
    thread::scope(|scope| {
        scope.spawn(move || {
            // If the client never comes, the test fails and does not wait forever.
            let mut socket = accept(&listener, TIMEOUT).unwrap();
            socket.set_read_timeout(Some(TIMEOUT)).unwrap();
            let mut request = [0; 1024];
            let length = read(&socket, &mut request).unwrap();
            assert_eq!(request[..length], terminated(expected));
            // The client may have seen enough.
            let _ = socket.write_all(&reply);
        });
        client(&path)
    })
}

fn receive_status(reply: &[u8], format: Format) -> Result<String, ClientError> {
    receive(reply.into(), |path| client::status(path, format))
}

#[test]
fn a_human_can_read_the_status() {
    let mut status = status(Vm::Created(MachineStatus {
        state: VmState::Paused,
        activity: Some(Activity::Saving),
        pause_reasons: PauseReasons::OPERATOR,
        boot: 2,
        devices: vec![(
            1.into(),
            Health::Failed("a\u{1b}[2J\nState: b\u{9b}\u{202e}".into()),
        )],
        variables: Some(Health::Failed("b\u{1b}[2J\nState: c".into())),
        resets: ResetStatistics {
            count: 2,
            last: Some(crate::control::ResetReason::TripleFault),
            last_triple_fault: Some("vCPU 0".into()),
        },
        error: Some("no more".into()),
        ..running()
    }));
    let reply = answer_question(Question::Status, "00ff", &status).unwrap();
    let text = receive_status(&reply, Format::Text).unwrap();
    // The control characters of the guest are gone.
    let expected = "\
State:          paused
Activity:       saving
Paused by:      operator
Error:          no more
Resets:         2, the last one: triple_fault
Triple fault:   vCPU 0
RAM:            64 MiB
vCPUs:          1
vCPU threads:   0=77
Device:         rng/rng0 (slot 1): failed, a\u{fffd}[2J\u{fffd}State: b\u{fffd}\u{fffd}
UEFI variables: failed, b\u{fffd}[2J\u{fffd}State: c
Isolation:      on, seccomp: all, Landlock: active
Instance:       00ff
Boot:           2
Last event:     5
";
    assert_eq!(text, expected);
    let Vm::Created(vm) = &mut status.vm else {
        unreachable!("it is above");
    };
    vm.variables_can_restart = true;
    let reply = answer_question(Question::Status, "00ff", &status).unwrap();
    let text = receive_status(&reply, Format::Text).unwrap();
    let line = "UEFI variables: failed, but a reset can start their process again: b";
    assert!(text.contains(line), "{text}");
    // Somebody has done that already.
    let Vm::Created(vm) = &mut status.vm else {
        unreachable!("it is above");
    };
    vm.activity = Some(Activity::Resetting);
    let reply = answer_question(Question::Status, "00ff", &status).unwrap();
    let text = receive_status(&reply, Format::Text).unwrap();
    let line = text
        .lines()
        .find(|line| line.starts_with("UEFI variables:"));
    assert!(
        line.unwrap().starts_with("UEFI variables: failed, b"),
        "{text}"
    );
    assert!(!text.contains("but a reset"), "{text}");

    // All that is there without a VM.
    status.vm = Vm::Creating;
    status.isolation.files = crate::isolation::Files::Unsupported("old".into());
    let reply = answer_question(Question::Status, "00ff", &status).unwrap();
    let text = receive_status(&reply, Format::Text).unwrap();
    let expected = "\
State:          creating
Resets:         0
RAM:            64 MiB
vCPUs:          0
Isolation:      on, seccomp: all, Landlock: unsupported (old)
Instance:       00ff
Boot:           0
Last event:     5
";
    assert_eq!(text, expected);
}

/// It can have more than this version knows, and is not changed.
#[test]
fn programs_get_the_whole_reply() {
    let reply = answer_question(Question::Status, "00ff", &status(Vm::Creating)).unwrap();
    let reply = String::from_utf8(reply).unwrap();
    let newer = reply.replacen('{', "{\"new\":[1],\n", 1).replacen(
        "\"state\"",
        "\"later\":\"\u{7f}\u{9b}\u{61c}\u{200b}\u{2028}\u{202e}\u{2066}\u{feff}é\",\"state\"",
        1,
    );
    assert!(receive_status(newer.as_bytes(), Format::Text).is_ok());
    let text = receive_status(newer.as_bytes(), Format::Json).unwrap();
    let expected = newer
        .replace(",\n", ", ")
        .replace(
            "\u{7f}\u{9b}\u{61c}\u{200b}\u{2028}\u{202e}\u{2066}\u{feff}",
            r"\u007f\u009b\u061c\u200b\u2028\u202e\u2066\ufeff",
        )
        .replace('\0', "\n");
    assert_eq!(text, expected);
}

#[test]
fn an_error_of_the_server_is_shown() {
    for (reply, expected) in [
        (
            r#"{"error":"a.Busy","parameters":{"message":"a\u001bb","summary":{}}}"#,
            "a.Busy: a\u{fffd}b",
        ),
        (
            r#"{"error":"a.InvalidParameter","parameters":{"parameter":"b"}}"#,
            "a.InvalidParameter: b",
        ),
        (r#"{"error":"a.B"}"#, "a.B"),
    ] {
        for format in [Format::Text, Format::Json] {
            match receive_status(&terminated(reply), format) {
                Err(ClientError::Refused(text)) => assert_eq!(text, expected),
                result => panic!("{result:?}"),
            }
        }
    }
}

/// "Refused" would mean that the VM is as before.
#[test]
fn an_error_after_the_vm_has_changed_is_shown_as_such() {
    for name in ["ResumedLate", "ResumeInterrupted", "StartFailed"] {
        let reply = format!(r#"{{"error":"a.{name}","parameters":{{"message":"b"}}}}"#);
        let error = receive_status(&terminated(&reply), Format::Text).unwrap_err();
        assert!(matches!(error, ClientError::Incomplete(_)), "{error:?}");
        let expected = format!("the VM has begun with the request, but: a.{name}: b");
        assert_eq!(error.to_string(), expected);
    }
}

/// The request was sent, so it could have had an effect.
#[test]
fn a_reply_that_is_wrong_or_missing_leaves_the_result_unknown() {
    let reply = answer_question(Question::Status, "00ff", &status(Vm::Creating)).unwrap();
    let text = String::from_utf8(reply.clone()).unwrap();
    for (name, reply) in [
        ("none", vec![]),
        ("a part", reply[..reply.len() - 1].to_vec()),
        ("no JSON", b"{\0".to_vec()),
        ("without a status", b"{}\0".to_vec()),
        ("another type", text.replace("\"creating\"", "1").into()),
        ("missing", text.replace("\"ram_bytes\"", "\"ram\"").into()),
        ("error of another type", b"{\"error\":1}\0".to_vec()),
    ] {
        match receive_status(&reply, Format::Json) {
            Err(ClientError::Unknown(_)) => {}
            result => panic!("{name}: {result:?}"),
        }
    }
}

/// Otherwise a server could make the client use more and more memory.
#[test]
fn a_reply_that_is_too_large_is_not_read_to_its_end() {
    for reply in [
        vec![b' '; MESSAGE_SIZE + 1],
        [vec![b' '; MESSAGE_SIZE], vec![0]].concat(),
    ] {
        // Long enough for a busy host: the reason must not be the time.
        let timeout = Duration::from_secs(600);
        match receive(reply, |path| {
            call_with_timeout(path, "GetStatus", |_| {}, timeout)
        }) {
            Err(ClientError::Unknown(text)) => assert!(text.contains("it is too large"), "{text}"),
            result => panic!("{result:?}"),
        }
    }
}

#[test]
fn a_client_does_not_wait_forever() {
    let directory = Directory::for_sockets();
    let path = directory.0.join("api");
    let listener = UnixListener::bind(&path).unwrap();
    let mut timeout = Duration::from_millis(50);
    // The kernel accepts it, and nobody answers.
    loop {
        match call_with_timeout(&path, "GetStatus", |_| {}, timeout) {
            Err(ClientError::Unknown(_)) => break,
            // On a busy host, the time can be over before that.
            Err(ClientError::NotSent(e)) if e.kind() == ErrorKind::TimedOut => timeout *= 2,
            result => panic!("{result:?}"),
        }
    }
    // Nobody accepts any more.
    // SAFETY: the call has no memory operand.
    assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
    match call_with_timeout(&path, "GetStatus", |_| {}, timeout) {
        Err(ClientError::NotSent(e)) => assert_eq!(e.kind(), ErrorKind::TimedOut),
        result => panic!("{result:?}"),
    }
}

#[test]
fn without_a_server_nothing_is_sent() {
    let directory = Directory::for_sockets();
    let path = directory.0.join("api");
    let kind = |path: &Path| match client::status(path, Format::Text) {
        Err(ClientError::NotSent(e)) => e.kind(),
        result => panic!("{result:?}"),
    };
    assert_eq!(kind(&path), ErrorKind::NotFound);
    drop(UnixListener::bind(&path).unwrap());
    assert_eq!(kind(&path), ErrorKind::ConnectionRefused);
    assert_eq!(
        kind(&directory.0.join("a".repeat(200))),
        ErrorKind::InvalidInput
    );
}

const TERMINATE: Question = Question::Terminate {
    unchanged_since: None,
};

/// The VM was saved in any case, and nothing else may hide that.
#[test]
fn the_client_only_takes_an_id_of_saved_data_that_it_can_show() {
    let id = "00ff".repeat(8);
    let is_shown = |value: &str| format!(r#","saved_id":{value}"#);
    for (member, expected) in [
        (is_shown(&format!("\"{id}\"")), Some(&id)),
        (is_shown("null"), None),
        // From an older VMM.
        (String::new(), None),
        (is_shown("7"), None),
        (is_shown("[]"), None),
        (is_shown("\"\""), None),
        (is_shown(&format!("\"{}\"", &id[1..])), None),
        (is_shown(&format!("\"{id}0\"")), None),
        (is_shown(&format!("\"{}\"", id.to_uppercase())), None),
        (is_shown(&format!("\"{}\\n\"", &id[1..])), None),
    ] {
        let reply = format!(
            r#"{{"parameters":{{"job":{{"id":"job-7","state":"succeeded","done_bytes":1,"total_bytes":1,"boot":2,"disks_not_flushed":[]{member}}}}}}}"#
        ) + "\0";
        let files = [0; 2].map(|_| std::fs::File::open("/dev/null").unwrap());
        let [state, ram] = files.each_ref().map(AsFd::as_fd);
        let identity = Identity {
            request_id: "x".into(),
            instance: "0f".into(),
        };
        let request = r#"{"method":"io.github.tjst-t.tivisor.vm0.Save","parameters":{"state_descriptor":0,"ram_descriptor":1,"timeout_ms":1000,"request_id":"x","instance":"0f"}}"#;
        let job = receive_for(request, reply.into_bytes(), |path| {
            client::save(path, &identity, state, ram, Duration::from_secs(1)).unwrap()
        });
        assert_eq!(job.state, client::JobState::Succeeded, "{member}");
        assert_eq!(job.saved_id.as_ref(), expected, "{member}");
    }
}

/// Only the VMM knows whether the VM is still the one that was saved.
#[test]
fn the_client_can_end_only_a_vm_that_has_not_continued() {
    let job = |unchanged: &str| {
        format!(
            r#"{{"parameters":{{"job":{{"id":"job-7","state":"succeeded","done_bytes":1,"total_bytes":1,"boot":2,"disks_not_flushed":[]{unchanged}}}}}}}"#
        ) + "\0"
    };
    for (member, expected) in [
        (r#","vm_unchanged":true"#, Some(true)),
        (r#","vm_unchanged":false"#, Some(false)),
        (r#","vm_unchanged":null"#, None),
        // From an older VMM.
        ("", None),
    ] {
        let files = [0; 2].map(|_| std::fs::File::open("/dev/null").unwrap());
        let [state, ram] = files.each_ref().map(AsFd::as_fd);
        let identity = Identity {
            request_id: "x".into(),
            instance: "0f".into(),
        };
        let request = r#"{"method":"io.github.tjst-t.tivisor.vm0.Save","parameters":{"state_descriptor":0,"ram_descriptor":1,"timeout_ms":1000,"request_id":"x","instance":"0f"}}"#;
        let job = receive_for(request, job(member).into_bytes(), |path| {
            client::save(path, &identity, state, ram, Duration::from_secs(1)).unwrap()
        });
        assert_eq!(job.vm_unchanged, expected, "{member}");

        let request = r#"{"method":"io.github.tjst-t.tivisor.vm0.Terminate","parameters":{"instance":"0f","unchanged_since":"job-7"}}"#;
        for (error, is_changed) in [("ChangedSinceSave", true), ("JobNotFound", false)] {
            let reply = format!(
                "{{\"error\":\"io.github.tjst-t.tivisor.vm0.{error}\",\"parameters\":{{\"message\":\"m\"}}}}\0"
            );
            let result = receive_for(request, reply.into_bytes(), |path| {
                client::terminate_saved(path, "0f", &job)
            });
            assert_eq!(result.unwrap_err().is_changed_since_save(), is_changed);
        }
    }
}

#[test]
fn the_client_can_end_the_vm() {
    let good = answer_question(TERMINATE, "00ff", &status(Vm::Creating)).unwrap();
    let request =
        r#"{"method":"io.github.tjst-t.tivisor.vm0.Terminate","parameters":{"instance":"a\"b"}}"#;
    let send = |reply: &[u8]| {
        receive_for(request, reply.into(), |path| {
            client::terminate(path, Some("a\"b"), None)
        })
    };
    assert!(send(&good).is_ok());
    for unknown in [&b""[..], b"{}\0", b"{\"parameters\":{\"summary\":{}}}\0"] {
        assert!(matches!(send(unknown), Err(ClientError::Unknown(_))));
    }
    let refused = send(b"{\"error\":\"a.OtherInstance\"}\0");
    assert!(matches!(refused, Err(ClientError::Refused(_))));
}

/// The request can wait until another process gets it, so it must not be without a name.
#[test]
fn the_client_first_asks_which_process_it_ends() {
    let directory = Directory::for_sockets();
    let path = directory.0.join("api");
    let listener = UnixListener::bind(&path).unwrap();
    let replies = [
        r#"{"parameters":{"instance":"0f"}}"#,
        r#"{"parameters":{"summary":{"state":"running"}}}"#,
        // The process that answers has a defect, or hangs.
        "{}",
    ];
    let server = thread::spawn(move || {
        replies.map(|reply| {
            let mut socket = accept(&listener, TIMEOUT).unwrap();
            socket.set_read_timeout(Some(TIMEOUT)).unwrap();
            let mut request = [0; 1024];
            let length = read(&socket, &mut request).unwrap();
            socket.write_all(&terminated(reply)).unwrap();
            String::from_utf8(request[..length].to_vec()).unwrap()
        })
    });
    client::terminate(&path, None, None).unwrap();
    // Nothing was changed.
    let error = client::terminate(&path, None, None).unwrap_err();
    assert!(matches!(error, ClientError::NotSent(_)), "{error}");
    let ask = "{\"method\":\"io.github.tjst-t.tivisor.vm0.GetCapabilities\"}\0";
    let end = "{\"method\":\"io.github.tjst-t.tivisor.vm0.Terminate\",\"parameters\":{\"instance\":\"0f\"}}\0";
    assert_eq!(server.join().unwrap(), [ask, end, ask]);
}

#[test]
fn a_request_can_be_repeated_with_its_identity() {
    let identity = Identity {
        request_id: "x-1".into(),
        instance: "0f".into(),
    };
    let summary = r#""summary":{"state":"running"}"#;
    for (operation, method) in [
        (Operation::RetryDisks, "Resume"),
        (Operation::Pause, "Pause"),
        (Operation::Resume, "Resume"),
        (Operation::PressPowerButton, "PressPowerButton"),
        (Operation::Reset, "Reset"),
    ] {
        let reasons = match operation {
            Operation::RetryDisks => r#","reasons":["disk_error"]"#,
            _ => "",
        };
        let request = format!(
            r#"{{"method":"{VM}.{method}","parameters":{{"request_id":"x-1","instance":"0f"{reasons}}}}}"#
        );
        let send = |reply: &str| {
            receive_for(&request, terminated(reply), |path| {
                client::operate(path, operation, &identity)
            })
        };
        let reply = format!(r#"{{"parameters":{{{summary},"boot":3}}}}"#);
        let boot = (operation == Operation::Reset).then_some(3);
        let after = |boot| After {
            boot,
            state: "running".into(),
            runs: true,
            is_paused_by_operator: false,
            is_paused_by_disk: false,
        };
        assert_eq!(send(&reply).unwrap(), after(boot));
        // Nobody knows which VM to wait for.
        let without = send(&format!(r#"{{"parameters":{{{summary}}}}}"#));
        match operation {
            Operation::Reset => assert!(matches!(without, Err(ClientError::Unknown(_)))),
            _ => assert_eq!(without.unwrap(), after(None)),
        }
        let nothing = send(r#"{"parameters":{"boot":3}}"#);
        assert!(matches!(nothing, Err(ClientError::Unknown(_))));
        let refused = send(r#"{"error":"a.Busy","parameters":{"message":"b"}}"#);
        match refused {
            Err(ClientError::Refused(text)) => assert_eq!(text, "a.Busy: b"),
            result => panic!("{result:?}"),
        }
        // The VM may have done it, or may do it later.
        for unknown in ["Internal", "RequestInProgress"] {
            let reply = format!(r#"{{"error":"{VM}.{unknown}","parameters":{{"message":"b"}}}}"#);
            match send(&reply) {
                Err(ClientError::Unknown(text)) => assert!(text.ends_with(": b"), "{text}"),
                result => panic!("{result:?}"),
            }
        }
    }
}

/// What the server says is part of a message with a command, and must not look like another one.
#[test]
fn the_name_of_the_process_comes_from_the_vmm() {
    let request = r#"{"method":"io.github.tjst-t.tivisor.vm0.GetCapabilities"}"#;
    let ask = |reply: &str| {
        receive_for(request, terminated(reply), |path| {
            Identity::new(path, None, None)
        })
    };
    let reply = |instance: &str| format!(r#"{{"parameters":{{"instance":"{instance}"}}}}"#);
    let first = ask(&reply("0f")).unwrap();
    let second = ask(&reply("0f")).unwrap();
    assert_eq!(first.instance, "0f");
    assert!(Identity::is_valid(&first.request_id));
    assert_ne!(first.request_id, second.request_id);
    // Nothing was changed yet.
    for wrong in [
        &*reply("a; b"),
        &reply(""),
        &reply(&"a".repeat(65)),
        "{}",
        r#"{"error":"a.B"}"#,
    ] {
        let result = ask(wrong);
        assert!(
            matches!(result, Err(ClientError::NotSent(_))),
            "{wrong}: {result:?}"
        );
    }
    // The VMM is not asked if both are given.
    let given = |id: &str, instance: &str| {
        Identity::new(Path::new("/none"), Some(id.into()), Some(instance.into()))
    };
    assert!(given("a", "b").is_ok());
    assert!(given("a b", "b").is_err());
}

/// Gives the client of the events this. Returns what it shows.
fn receive_events(reply: &str) -> (Vec<String>, Result<(), ClientError>) {
    let mut shown = Vec::new();
    let result = receive_for(super::events::SUBSCRIBE, terminated(reply), |path| {
        client::events(path, std::fs::File::open("/dev/null").unwrap(), |lines| {
            shown.push(lines.to_owned());
            shown.len() < 3
        })
    });
    (shown, result)
}

fn event(sequence: u64, time_ms: u64, rest: &str) -> String {
    format!(r#"{{"sequence":{sequence},"time_ms":{time_ms},"boot":1,{rest}}}"#)
}

fn events_reply(events: &[String], missed: bool, end: &str) -> String {
    let events = events.join(",");
    format!(r#"{{"parameters":{{"events":[{events}],"missed":{missed},"next":9}}{end}}}"#)
}

const CONTINUES: &str = r#","continues":true"#;

#[test]
fn a_human_can_read_the_events() {
    let first = [
        event(1, 0, r#""kind":"started","pause_reasons":[]"#),
        // A leap day, and the first day after one.
        event(2, 951_782_400_123, r#""kind":"reset","code":"guest""#),
        event(
            3,
            4_107_542_400_000,
            r#""kind":"paused","pause_reasons":["operator","disk"]"#,
        ),
    ];
    let failed =
        r#""kind":"device_failed","code":"new","device":"rng/rng0","message":"a\u001b\nb""#;
    let replies = [
        // Nothing has happened yet.
        events_reply(&[], false, CONTINUES),
        events_reply(&first, false, CONTINUES),
        events_reply(&[event(7, 4_107_542_399_999, failed)], true, CONTINUES),
        events_reply(
            &[event(
                8,
                1_798_268_546_007,
                r#""kind":"ended","code":"signal""#,
            )],
            false,
            "",
        ),
    ];
    // All at once.
    let (shown, result) = receive_events(&replies.join("\0"));
    result.unwrap();
    let expected = [
        "\
1970-01-01T00:00:00.000Z #1 boot 1: started
2000-02-29T00:00:00.123Z #2 boot 1: reset (guest)
2100-03-01T00:00:00.000Z #3 boot 1: paused, paused by operator, disk
",
        "\
(older events are lost; tivisor status shows the state)
2100-02-28T23:59:59.999Z #7 boot 1: device_failed (new) rng/rng0: a\u{fffd}\u{fffd}b
",
        "2026-12-26T07:02:26.007Z #8 boot 1: ended (signal)\n",
    ];
    assert_eq!(shown, expected);
}

#[test]
fn without_the_last_event_the_end_is_unknown() {
    let reply = events_reply(&[event(1, 0, r#""kind":"paused""#)], false, CONTINUES);
    let (shown, result) = receive_events(&reply);
    assert_eq!(shown.len(), 1);
    match result {
        Err(ClientError::Unknown(text)) => {
            assert!(text.contains("nobody knows how the VM continues or has ended"));
        }
        result => panic!("{result:?}"),
    }
    // Whoever shows them has seen enough.
    let (shown, result) = receive_events(&[&*reply; 5].join("\0"));
    assert_eq!(shown.len(), 3);
    assert!(result.is_ok());
    // Not even the first reply is one.
    let (shown, result) = receive_events(r#"{"parameters":{}}"#);
    assert!(shown.is_empty() && matches!(result, Err(ClientError::Unknown(_))));
    let (_, result) = receive_events(r#"{"error":"a.B"}"#);
    assert!(matches!(result, Err(ClientError::Refused(_))));
}
