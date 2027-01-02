//! The same requests to the real server, from many clients at once that also go away at any moment.
//! No model can know the order, so this checks what always has to be true: whoever asks gets one
//! reply of the right form, nobody waits for ever, and nothing is left behind.

use std::net::Shutdown;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::*;

/// A VM that does everything by itself, after a short time.
struct Busy {
    vm: Mutex<Vm>,
    events: Events,
    names: DeviceNames,
    console: Console,
    jobs: Jobs,
    random: Mutex<Random>,
}

impl Busy {
    fn vm(&self) -> MutexGuard<'_, Vm> {
        self.vm.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn random(&self, end: u64) -> u64 {
        self.random.lock().unwrap().within(0..end)
    }

    fn work(&self, work: Work) {
        self.vm().work = Some(work);
        thread::sleep(Duration::from_micros(self.random(800)));
    }

    fn tell(&self, event: &Event) {
        let boot = self.vm().boot;
        self.events.add(boot, event, &self.names.all());
    }
}

impl Operator for Busy {
    fn instance(&self) -> &str {
        INSTANCE
    }
    fn requires_instance(&self) -> bool {
        false
    }
    fn status(&self) -> Status {
        let sequence = self.events.last();
        self.vm().status(sequence, &self.names)
    }
    fn events(&self) -> &Events {
        &self.events
    }
    fn names(&self) -> DeviceNames {
        self.names.clone()
    }
    fn console(&self) -> &Console {
        &self.console
    }
    fn pause(&self, _: Duration) -> Result<(), OperationError> {
        self.work(Work::Pause);
        let mut vm = self.vm();
        vm.work = None;
        vm.operator = true;
        vm.update();
        drop(vm);
        self.tell(&Event::Paused);
        Ok(())
    }
    fn resume(&self, reasons: PauseReasons, _: Duration) -> Result<(), OperationError> {
        self.work(Work::Resume);
        let mut vm = self.vm();
        vm.work = None;
        vm.operator &= !reasons.operator;
        vm.update();
        drop(vm);
        self.tell(&Event::Resumed);
        Ok(())
    }
    fn jobs(&self) -> &Jobs {
        &self.jobs
    }
    fn save(
        &self,
        files: &SaveFiles<'_>,
        _: Duration,
        canceled: &dyn Fn() -> bool,
        progress: &Progress,
    ) -> Result<Saved, SaveError> {
        let boot = self.vm().boot;
        self.work(Work::Save);
        for file in [files.state, files.ram] {
            // A file that the client has changed since it was checked is not the fault of the server.
            let _ = std::os::unix::fs::FileExt::write_at(file, b"saved", 0);
        }
        progress.set(64 << 20);
        let mut vm = self.vm();
        vm.work = None;
        if canceled() {
            return Err(SaveError::Canceled);
        }
        if vm.boot != boot {
            return Err(SaveError::Reset);
        }
        if vm.kept.is_none() {
            vm.stops += 1;
            let stop = vm.stops;
            vm.kept = Some(SavedMoment { boot, stop });
        }
        vm.operator = true;
        vm.update();
        Ok(Saved {
            moment: vm.kept.unwrap(),
            ..saved()
        })
    }
    fn press_power_button(&self) -> Result<(), PowerButtonError> {
        match self.random(2) {
            0 => Ok(()),
            _ => Err(PowerButtonError::NotEnabled),
        }
    }
    fn reset(&self) -> Result<u64, OperationError> {
        let mut vm = self.vm();
        vm.boot += 1;
        vm.kept = None;
        let boot = vm.boot;
        drop(vm);
        self.tell(&Event::Reset(ResetReason::TripleFault));
        Ok(boot)
    }
    fn is_unchanged_since(&self, moment: SavedMoment) -> bool {
        self.vm().kept == Some(moment)
    }
    /// It does not end, so that the others still have something to do.
    fn terminate(&self, unchanged_since: Option<SavedMoment>) -> Result<(), ChangedSinceSave> {
        match unchanged_since {
            Some(moment) if !self.is_unchanged_since(moment) => Err(ChangedSinceSave),
            _ => Ok(()),
        }
    }
}

/// Everything that the clients of a case share.
struct Visit<'a> {
    case: &'a Case,
    paths: &'a Paths,
    path: PathBuf,
    /// When the other end of it is closed everywhere, no descriptor is left.
    pipe: &'a OwnedFd,
    /// The files that were sent to save the VM.
    files: Mutex<Vec<u64>>,
    fresh: AtomicU64,
}

const PATHS: [(&str, u64); 12] = [
    ("a connection", 3000),
    ("the server closes it", 100),
    ("a reply", 3000),
    ("an error", 800),
    ("descriptors", 500),
    ("the client goes away in a request", 200),
    ("the client goes away before the reply", 300),
    ("the client only receives", 200),
    ("events", 200),
    ("the console", 50),
    ("a job", 100),
    ("text that is no request", 100),
];

/// A request for one method with parameters that are mostly possible.
fn request(visit: &Visit<'_>, random: &mut Random) -> String {
    let id = match random.one_in(5) {
        true => random.within(0..20),
        false => visit.fresh.fetch_add(1, Ordering::Relaxed),
    };
    let text = random.pick(&[
        r#""GetStatus""#,
        r#""GetStatus""#,
        r#""GetCapabilities""#,
        r#""Pause","parameters":{"request_id":"ID"}"#,
        r#""Pause","parameters":{"timeout_ms":1}"#,
        r#""Resume","parameters":{"request_id":"ID"}"#,
        r#""Resume","parameters":{}"#,
        r#""PressPowerButton","parameters":{"request_id":"ID"}"#,
        r#""Reset","parameters":{"request_id":"ID"}"#,
        r#""Reset","parameters":{"instance":"other"}"#,
        r#""Terminate","parameters":{"unchanged_since":"job-NUMBER"}"#,
        r#""GetJob","parameters":{"id":"job-NUMBER"}"#,
        r#""CancelJob","parameters":{"id":"job-NUMBER"}"#,
        r#""ListJobs""#,
        r#""Save","parameters":{"request_id":"ID","state_descriptor":0,"ram_descriptor":1}"#,
        r#""Save","parameters":{"request_id":"ID","state_descriptor":0,"ram_descriptor":1}"#,
        r#""Save","parameters":{"request_id":"ID","state_descriptor":1,"ram_descriptor":2}"#,
        r#""Unknown""#,
        r#""Pause","parameters":{"a":null}"#,
    ]);
    let text = text.replace("ID", &format!("id-{id}"));
    let text = text.replace("NUMBER", &random.within(1..30).to_string());
    format!(
        "{{\"method\":{}}}",
        text.replacen('"', &format!("\"{VM}."), 1)
    )
}

impl Visit<'_> {
    fn connect(&self) -> UnixStream {
        self.paths.count("a connection");
        let client = UnixStream::connect(&self.path).unwrap();
        client.set_read_timeout(Some(TIMEOUT)).unwrap();
        client.set_write_timeout(Some(TIMEOUT)).unwrap();
        client
    }

    /// Sends it, perhaps with descriptors, in one or two parts. Fails if the server has closed the
    /// connection.
    fn send(&self, client: &UnixStream, request: &str, random: &mut Random) -> io::Result<()> {
        let bytes = terminated(request);
        let mut files = Vec::new();
        if request.contains(".Save") && !random.one_in(10) {
            files = [0, 1].map(|number| file(9, number).0).into();
        } else if random.one_in(10) {
            let count = random.within(1..6) as usize;
            let of_pipe = || File::from(self.pipe.try_clone().unwrap());
            files = (0..count).map(|_| of_pipe()).collect();
        }
        if !files.is_empty() {
            self.paths.count("descriptors");
            let identities = files.iter().map(|file| file.metadata().unwrap().ino());
            // The pipe has its own check.
            let is_saved = request.contains(".Save") && files.len() == 2;
            self.files
                .lock()
                .unwrap()
                .extend(identities.filter(|_| is_saved));
        }
        let end = match random.one_in(4) {
            true => 1 + random.within(0..bytes.len() as u64) as usize,
            false => bytes.len(),
        };
        let numbers: Vec<_> = files.iter().map(|file| file.as_raw_fd()).collect();
        let sent = send_descriptors(client, &bytes[..end], &numbers)?;
        drop(files);
        let mut client = client;
        client.write_all(&bytes[sent..])
    }

    /// The next reply, if the server does not close the connection.
    fn receive(&self, client: &mut UnixStream) -> Option<(Option<String>, Value)> {
        match receive_reply(client) {
            Ok(Some(reply)) => {
                let (error, parameters) = super::read(&reply);
                self.paths.count(if error.is_some() {
                    "an error"
                } else {
                    "a reply"
                });
                if at(&parameters, "job").is_some() {
                    self.paths.count("a job");
                }
                Some((error, parameters))
            }
            result => {
                let kind = result.err().map(|error| error.kind());
                let is_closed = matches!(
                    kind,
                    None | Some(ErrorKind::ConnectionReset | ErrorKind::BrokenPipe)
                );
                assert!(is_closed, "{kind:?}");
                self.paths.count("the server closes it");
                None
            }
        }
    }

    /// One connection. Every path ends, because each wait of the client has an end of its own.
    fn visit(&self, random: &mut Random) {
        let mut client = self.connect();
        let kind = random.within(0..100);
        match kind {
            0..50 => {
                for _ in 0..random.within(1..6) {
                    let request = request(self, random);
                    self.case.note(|| request.clone());
                    if self.send(&client, &request, random).is_err() {
                        return;
                    }
                    if random.one_in(6) {
                        self.paths.count("the client goes away before the reply");
                        return;
                    }
                    if self.receive(&mut client).is_none() {
                        return;
                    }
                }
            }
            50..60 => {
                let request = request(self, random);
                let end = random.within(1..request.len() as u64) as usize;
                let _ = client.write_all(&request.as_bytes()[..end]);
                self.paths.count("the client goes away in a request");
            }
            60..66 => {
                let length = random.pick(&[1, 100, 5_000, 70_000]);
                let mut text: Vec<_> = (0..length).map(|_| random.next() as u8 | 1).collect();
                text.push(0);
                self.paths.count("text that is no request");
                // The server closes it without a reply, perhaps before it has everything.
                let _ = client.write_all(&text);
                assert!(self.receive(&mut client).is_none());
            }
            66..76 => {
                // All that was sent before the end has to have its reply.
                let requests: Vec<_> = (0..random.within(1..5))
                    .map(|_| request(self, random))
                    .filter(|request| !request.contains(".Save"))
                    .collect();
                let bytes: Vec<u8> = requests.iter().flat_map(|r| terminated(r)).collect();
                if client.write_all(&bytes).is_err() || client.shutdown(Shutdown::Write).is_err() {
                    return;
                }
                let mut count = 0;
                while self.receive(&mut client).is_some() {
                    count += 1;
                }
                // None at all if there were too many connections.
                assert!(
                    count == requests.len() || count == 0,
                    "{count} of {requests:?}"
                );
                self.paths.count("the client only receives");
            }
            76..88 => {
                let after = random.pick(&["", r#""after":0"#, r#""after":3"#]);
                let request = format!(
                    r#"{{"method":"{VM}.Subscribe","more":true,"parameters":{{{after}}}}}"#
                );
                if self.send(&client, &request, random).is_err() {
                    return;
                }
                // The others can have changed enough that nothing new comes. So this only waits for
                // the first ones, which are there at once.
                let Some((error, parameters)) = self.receive(&mut client) else {
                    return;
                };
                if error.is_none() {
                    self.paths.count("events");
                    check(fields("method", "Subscribe"), Some(&parameters));
                }
            }
            _ => {
                let take_over = random.one_in(2);
                let request = format!(
                    r#"{{"method":"{VM}.OpenConsole","upgrade":true,"parameters":{{"take_over":{take_over},"recent_bytes":100}}}}"#
                );
                if client.write_all(&terminated(&request)).is_err() {
                    return;
                }
                let Some((None, _)) = self.receive(&mut client) else {
                    return;
                };
                self.paths.count("the console");
                client.set_nonblocking(true).unwrap();
                for _ in 0..random.within(0..20) {
                    let _ = client.write(&[b'a'; 1000]);
                    let _ = client.read(&mut [0; 3000]);
                }
            }
        }
    }
}

fn run_case(case: &Case, paths: &Paths) {
    let mut random = case.random();
    let events = Events::default();
    let names = DeviceNames::default();
    names.add(1.into(), "disks/disk0");
    let operator = Arc::new(Busy {
        vm: Mutex::new(Vm {
            tells_busy: random.one_in(2),
            ..Vm::running()
        }),
        events: events.clone(),
        names,
        console: Console::new(SerialInput::new()),
        jobs: Jobs::new(events),
        random: Mutex::new(Random(random.next())),
    });
    // The pauses would take most of the time. They have tests of their own.
    let limits = Limits {
        requests: 100_000,
        all_requests: 100_000,
        ..Limits::DEFAULT
    };
    let server = Running::with_all(0, limits, answer, operator.clone(), Closer::new().unwrap());
    let (reader, writer) = io::pipe().unwrap();
    let writer = OwnedFd::from(writer);
    let visit = Visit {
        case,
        paths,
        path: server.path.clone(),
        pipe: &writer,
        files: Mutex::default(),
        fresh: 20.into(),
    };
    let steps: Vec<_> = case.steps(60).collect();
    let is_over = AtomicBool::new(false);
    thread::scope(|scope| {
        // The guest writes, whether anybody reads it or not.
        scope.spawn(|| {
            while !is_over.load(Ordering::Relaxed) {
                operator.console.add_output(&[b'x'; 700]);
                thread::sleep(Duration::from_micros(200));
            }
        });
        let clients: Vec<_> = (0..6)
            .map(|client| {
                let own: Vec<_> = steps
                    .iter()
                    .filter(|(step, _)| step % 6 == client)
                    .collect();
                let visit = &visit;
                scope.spawn(move || {
                    for (_, random) in own {
                        visit.visit(&mut Random(random.0));
                    }
                })
            })
            .collect();
        for client in clients {
            client.join().unwrap();
        }
        is_over.store(true, Ordering::Relaxed);
    });
    let files = visit.files.into_inner().unwrap();

    // The server still works. At first, it can be busy with the connections that have ended.
    let status = format!(r#"{{"method":"{VM}.GetStatus"}}"#);
    let ask = |request: &str| loop {
        if let Ok(Some(reply)) = call(&mut server.connect(), request) {
            return read(&reply);
        }
        thread::sleep(Duration::from_millis(1));
    };
    let (error, parameters) = ask(&status);
    assert_eq!(error, None);
    check(fields("method", "GetStatus"), Some(&parameters));
    // All jobs end, and the operation too.
    loop {
        let (error, _) = ask(&format!(r#"{{"method":"{VM}.Pause"}}"#));
        match error.as_deref().and_then(|e| e.rsplit_once('.')) {
            None | Some((_, "NotAllowed")) => break,
            Some((_, "Busy")) => thread::sleep(Duration::from_millis(1)),
            Some(_) => panic!("{error:?}"),
        }
    }
    let (_, parameters) = ask(&format!(r#"{{"method":"{VM}.ListJobs"}}"#));
    let Some(Value::Array(jobs)) = at(&parameters, "jobs") else {
        panic!("{parameters:?}");
    };
    for job in jobs {
        assert_ne!(
            at(job, "state"),
            Some(&Value::String("running".into())),
            "{job:?}"
        );
    }

    // All descriptors are closed, also without the end of the server. This waits for that.
    drop(writer);
    let mut reader = File::from(OwnedFd::from(reader));
    assert_eq!(reader.read(&mut [0]).unwrap(), 0);
    while is_open(&files) {
        thread::sleep(Duration::from_millis(1));
    }
    drop(server);
}

fn test(name: &'static str, length: Length) {
    let test = Test {
        module: module_path!(),
        name,
        length,
        max_mib: 1 << 10,
    };
    let paths = Paths::new(&PATHS);
    run(&test, &paths, || (), |(), case| run_case(case, &paths));
}

#[test]
#[cfg_attr(miri, ignore = "needs other processes")]
fn random_clients_do_not_disturb_the_server() {
    test(
        "random_clients_do_not_disturb_the_server",
        Length::Short(60),
    );
}

#[test]
#[ignore = "takes minutes"]
fn random_clients_do_not_disturb_the_server_long() {
    test(
        "random_clients_do_not_disturb_the_server_long",
        Length::Long(90),
    );
}
