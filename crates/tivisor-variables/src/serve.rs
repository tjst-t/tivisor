//! Connects the VMM and the store (06-variable-service.md, 3.3 and 7).
//!
//! The connection already checks the order of the requests, and that the generation of `Activate` is the
//! prepared one. The states of the store are types, so nothing here can use them in another order.

use std::convert::Infallible;
use std::time::{Duration, Instant};
use std::{io, thread};

use tivisor_common::generation::{Generation, Reason};
use tivisor_common::variables::{
    self as messages, Fault, Note, Outcome, Refusal, Reply, Request, Saved, Server,
};

use crate::content::{About, Content};
use crate::directory::Files;
use crate::guest::{self, Handled, WrongRequest};
use crate::log::{Log, Repeated};
use crate::rate::Rate;
use crate::results::Refused;
use crate::rules::Variables;
use crate::state::{self, Loaded, check_content};
use crate::store::{
    ActivateError, Active, CommitError, Damage, Directory, Locked, Name, NewGeneration, OpenError,
    Opened, PrepareError, Prepared, Recorded,
};

/// How long an earlier process can still need the store.
pub(crate) const LOCK_TIMEOUT: Duration = Duration::from_secs(5);

/// The directory of the store.
#[derive(Debug)]
pub(crate) enum Store {
    /// It gets locked for the first request.
    Directory(Directory),
    /// For a restore, which locks it before the VMM can connect (7.4).
    Locked {
        locked: Locked,
        /// The directory is empty, and the saved data are the only variables.
        is_new: bool,
    },
}

/// How the process ends.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum End {
    /// The VMM has finished.
    Finished,
    /// The VM never ran. No valid generation has changed.
    NotActivated(String),
    /// The VM may have run, and the last change may be stored or not.
    Lost(String),
}

/// Why there is no more to do: a message for the user.
enum Stop {
    /// The VMM has got the reason.
    Refused(String),
    /// Nobody can get it.
    Fault(String),
    Finished,
}

impl From<Fault> for Stop {
    fn from(fault: Fault) -> Self {
        Self::Fault(connection_ended(fault))
    }
}

fn connection_ended(fault: Fault) -> String {
    format!("the connection to the VMM has ended: {fault}")
}

/// Uses the store for one VM, until the connection ends. Whoever calls this writes the reason in the
/// result before `server` is dropped. If the VMM gets it, it is written already.
/// `rate` limits how often the guest can store something.
pub(crate) fn serve(server: &mut Server, store: Store, rate: Rate, log: &mut Log) -> End {
    serve_with(server, |recorded| open(store, recorded), rate, log)
}

/// `open` finds the generations in the store.
pub(crate) fn serve_with<F: Files>(
    server: &mut Server,
    open: impl FnOnce(Recorded) -> Result<Opened<F>, Why>,
    rate: Rate,
    log: &mut Log,
) -> End {
    let mut has_begun = false;
    let stop = match run(server, open, rate, log, &mut has_begun) {
        Ok(never) => match never {},
        Err(stop) => stop,
    };
    match stop {
        Stop::Finished => End::Finished,
        Stop::Refused(text) | Stop::Fault(text) if has_begun => End::Lost(text),
        Stop::Refused(text) | Stop::Fault(text) => End::NotActivated(text),
    }
}

/// Something that the other side of [`Server`] cannot cause.
fn unexpected() -> Stop {
    Stop::Fault("a request came at the wrong time".into())
}

fn run<F: Files>(
    server: &mut Server,
    open: impl FnOnce(Recorded) -> Result<Opened<F>, Why>,
    rate: Rate,
    log: &mut Log,
    has_begun: &mut bool,
) -> Result<Infallible, Stop> {
    server.greet_or(|fault| log.reason(connection_ended(fault)))?;
    let Request::Open(recorded) = server.receive_request()? else {
        return Err(unexpected());
    };
    let recorded = Recorded {
        owner: recorded.owner,
        generation: recorded.generation,
    };
    let opened = match open(recorded) {
        Ok(opened) => opened,
        Err(why) => return Err(refuse(server, Outcome::Unchanged, why, log)),
    };
    if let Some(candidate) = opened.candidate()
        && let Err(text) = check_content(&candidate.content)
    {
        let text = format!("the UEFI variables cannot be used: {text}");
        return Err(refuse(server, Outcome::Unchanged, text.into(), log));
    }
    let reply = describe(&opened, log);
    server.reply(Reply::Opened(Box::new(reply)))?;

    let mut request = server.receive_request()?;
    let mut loaded = None;
    if let Request::Load(saved) = request {
        let found = match load(&opened, &saved) {
            Ok(found) => found,
            Err(why) => return Err(refuse(server, Outcome::Unchanged, why, log)),
        };
        let candidate = opened.candidate().map(|c| &c.generation);
        let is_candidate = candidate == Some(&found.generation);
        loaded = Some(found);
        server.reply(Reply::Loaded { is_candidate })?;
        request = server.receive_request()?;
    }
    let creates = match request {
        Request::Prepare { creates } => creates,
        Request::Finish => return finish(server, opened.finish()),
        _ => return Err(unexpected()),
    };
    let (prepared, mut running) = match prepare(opened, loaded, creates, rate) {
        Ok(prepared) => prepared,
        Err(why) => return Err(refuse(server, Outcome::Unchanged, why, log)),
    };
    let note = removed(&prepared, log);
    server.reply(Reply::Prepared {
        generation: prepared.used().clone(),
        note,
    })?;

    // The VM exists, but its guest does not run.
    loop {
        match server.receive_request()? {
            Request::Save => {
                let saved = running.save(prepared.used())?;
                server.reply(Reply::Saved(saved))?;
            }
            Request::Reset => {
                running.variables.reset();
                server.reply(Reply::Reset)?;
            }
            Request::Finish => return finish(server, Some(prepared.finish())),
            // The connection knows that it is the prepared one.
            Request::Activate(_) => break,
            _ => return Err(unexpected()),
        }
    }

    *has_begun = true;
    let mut active = match prepared.activate() {
        Ok(active) => active,
        Err(e) => {
            let outcome = match &e {
                ActivateError::NotChanged(_) => Outcome::Unchanged,
                ActivateError::Unknown(_) => Outcome::Unknown,
            };
            *has_begun = outcome == Outcome::Unknown;
            return Err(refuse(server, outcome, e.to_string().into(), log));
        }
    };
    let note = not_renamed(&active, log);
    server.reply(Reply::Activated { note })?;
    loop {
        match server.receive_request()? {
            Request::Guest(request) => {
                let answer = running.handle(server, &mut active, request.into_bytes(), log)?;
                server.reply(Reply::Guest(answer))?;
            }
            Request::Phase(phase) => {
                running.variables.set_phase(phase);
                server.reply(Reply::Phase)?;
            }
            Request::Reset => {
                running.variables.reset();
                server.reply(Reply::Reset)?;
            }
            Request::Save => {
                let saved = running.save(active.current())?;
                server.reply(Reply::Saved(saved))?;
            }
            Request::Finish => {
                // After an error that leaves this open, the connection is closed already.
                let last = active.finish().map_err(|e| Stop::Fault(e.to_string()))?;
                return finish(server, Some(last));
            }
            _ => return Err(unexpected()),
        }
    }
}

/// The store is not locked any more, so the next start does not have to wait.
fn finish(server: &mut Server, last: Option<Generation>) -> Result<Infallible, Stop> {
    server.reply(Reply::Finished(last))?;
    Err(Stop::Finished)
}

/// Why something was refused.
pub(crate) struct Why {
    /// For the VMM, which shows it to the user.
    pub(crate) note: String,
    /// For the log. Only this one can have names that anybody can have chosen.
    pub(crate) log: String,
}

impl From<String> for Why {
    fn from(text: String) -> Self {
        Self {
            note: text.clone(),
            log: text,
        }
    }
}

fn refuse(server: &mut Server, outcome: Outcome, why: Why, log: &mut Log) -> Stop {
    // The VMM may end this process as soon as it has the answer.
    log.reason(&why.log);
    let note = Note::new(&why.note);
    match server.reply(Reply::Refused(Refusal { outcome, note })) {
        Ok(()) => Stop::Refused(why.log),
        Err(fault) => {
            log.write(format_args!("the VMM did not get this reason: {fault}"));
            Stop::Fault(format!("{} ({fault})", why.log))
        }
    }
}

fn open(store: Store, recorded: Recorded) -> Result<Opened, Why> {
    let (locked, is_new) = match store {
        Store::Directory(directory) => {
            let deadline = Instant::now() + LOCK_TIMEOUT;
            let locked = Locked::lock(directory, deadline).map_err(|e| e.to_string())?;
            (locked, false)
        }
        Store::Locked { locked, is_new } => (locked, is_new),
    };
    let opened = match is_new {
        true => locked.open_new(recorded),
        false => locked.open(recorded),
    };
    opened.map_err(|e| describe_error(&e))
}

/// The reason, and what to look at. How to go on is only in `docs/uefi-variables.md`, because it depends
/// on the disks, the record and the saved data, too. An older copy can be the wrong one.
pub(crate) fn describe_error(error: &OpenError) -> Why {
    let advice = match error {
        OpenError::Empty => "Check the path, and whether its file system is mounted",
        OpenError::NotEmpty(_) => "Use another directory",
        OpenError::StrangeName(_) => {
            "If somebody has renamed a file, give it back its name. If not, move it to another place"
        }
        OpenError::TooManyGenerations | OpenError::TooManyNames => {
            "Find out where they come from, and move those that do not belong here to another place"
        }
        OpenError::Version(..) => {
            "Use the version of TiVisor that has written them. If there is none, they are damaged. \
             Keep the store as it is"
        }
        OpenError::NewestDamaged(_, Damage::Unreadable(_)) => {
            "Check the disk first: if it can be read again, nothing is lost"
        }
        // Unlike a valid one, it does not stay (10.3).
        OpenError::RecordedDamaged(_, Damage::Unreadable(_)) => {
            "Check the disk first, and start again: if it can be read then, nothing is lost. If you go \
             back, it is removed, even if it is good"
        }
        OpenError::NewestDamaged(..) | OpenError::RecordedDamaged(..) => "Keep the store as it is",
        OpenError::Older(_) | OpenError::OwnerTooSmall(_) => {
            "Check whether only the ownership record was copied back, whether the VM runs on another \
             host, and whether somebody has taken the VMM over"
        }
        OpenError::File(..) | OpenError::Io(_) => {
            "Repair the disk or the file system, and start again"
        }
        OpenError::Access(_) | OpenError::MixedStores(..) => "",
    };
    // Names that TiVisor does not use can come from anybody.
    let what = match error {
        OpenError::StrangeName(_) => {
            "a file looks like UEFI variables, but has a name that TiVisor \
             does not use. It could have the newest ones, so none are used"
                .into()
        }
        OpenError::NotEmpty(_) => {
            "a new store for UEFI variables needs an empty directory, but there is something in it"
                .into()
        }
        error => error.to_string(),
    };
    let add = |text: String| match advice {
        "" => text,
        advice => format!("{text}. {advice}"),
    };
    Why {
        note: add(what),
        log: add(error.to_string()),
    }
}

/// The VMM decides with this whether the VM can start.
fn describe<F: Files>(opened: &Opened<F>, log: &mut Log) -> messages::Opened {
    let candidate = opened.candidate().map(|candidate| messages::Candidate {
        generation: candidate.generation.clone(),
        reason: candidate.about.reason,
        is_prepared: candidate.is_prepared,
        source: candidate.about.source.clone(),
        secure_boot: candidate.content.settings.secure_boot,
    });
    let notices = opened.notices();
    let mut note = Vec::new();
    if !notices.unknown.is_empty() {
        for name in &notices.unknown {
            log.write(format_args!(
                "not used, because its name is unknown: {name}"
            ));
        }
        let count = notices.unknown.len();
        note.push(format!("{count} files with unknown names are not used"));
    }
    note.extend(damaged(&notices.damaged, log));
    messages::Opened {
        is_new: opened.is_new(),
        store: opened.store(),
        candidate,
        newest: opened.newest().cloned(),
        unused: opened.unused().to_vec(),
        note: join(&note),
    }
}

fn damaged(files: &[(Name, Damage)], log: &mut Log) -> Vec<String> {
    let texts = files.iter().map(|(name, damage)| {
        let text = format!("{name} is not needed, and is damaged: {damage}");
        log.write(&text);
        text
    });
    texts.collect()
}

fn join(texts: &[String]) -> Note {
    Note::new(&texts.join(". "))
}

/// Somebody may have changed the keys with one of them, and never used it.
fn removed<F: Files>(prepared: &Prepared<F>, log: &mut Log) -> Note {
    let texts = prepared.removed().iter().map(|(name, damage)| {
        let text = match damage {
            Some(damage) => format!("{name} was removed. It was never used, and damaged: {damage}"),
            None => format!("{name} was removed. It was never used"),
        };
        log.write(&text);
        text
    });
    join(&texts.collect::<Vec<_>>())
}

fn not_renamed<F: Files>(active: &Active<F>, log: &mut Log) -> Note {
    let texts = active.not_renamed().iter().map(|(name, e)| {
        let text = format!("{name} is damaged, and cannot be renamed: {e}");
        log.write(&text);
        text
    });
    join(&texts.collect::<Vec<_>>())
}

/// Reads the saved data. Nothing has changed after an error.
fn load<F: Files>(opened: &Opened<F>, saved: &Saved) -> Result<Loaded, Why> {
    let loaded = state::load(saved)
        .map_err(|text| format!("the saved UEFI variables cannot be used: {text}"))?;
    let settings = loaded.variables.content().settings;
    let is_other = |candidate: &crate::store::Candidate| candidate.content.settings != settings;
    if opened.candidate().is_some_and(is_other) {
        let text = "the settings of the UEFI variables, for example of Secure Boot, have changed since \
                    the VM was saved. Change them back first";
        return Err(text.to_string().into());
    }
    Ok(loaded)
}

/// Decides which variables the VM gets.
fn prepare<F: Files>(
    opened: Opened<F>,
    loaded: Option<Loaded>,
    creates: bool,
    rate: Rate,
) -> Result<(Prepared<F>, Running), Why> {
    let candidate = opened.candidate().cloned();
    let is_candidate = |loaded: &Loaded| {
        candidate
            .as_ref()
            .is_some_and(|c| c.generation == loaded.generation)
    };
    if !creates && loaded.as_ref().is_some_and(|loaded| !is_candidate(loaded)) {
        return Err(PrepareError::NeedsNew.to_string().into());
    }
    let new = |reason, source| About {
        reason,
        note: String::new(),
        source,
    };
    let (about, variables) = match (loaded, candidate) {
        (Some(loaded), _) => {
            let about = match creates {
                true => new(Reason::Restored, Some(loaded.generation)),
                false => loaded.about,
            };
            (about, loaded.variables)
        }
        (None, Some(candidate)) => {
            let about = match creates {
                true => new(Reason::Start, None),
                false => candidate.about,
            };
            (about, Variables::new(candidate.content))
        }
        // The store says what is wrong.
        (None, None) => {
            let result = opened.prepare(None);
            let text = result.map_or_else(|e| e.to_string(), |_| "there are no variables".into());
            return Err(text.into());
        }
    };
    let new = creates.then(|| NewGeneration {
        about: about.clone(),
        content: variables.content().clone(),
    });
    let prepared = opened.prepare(new).map_err(|e| e.to_string())?;
    let running = Running {
        about,
        variables,
        rate,
        failures: Repeated::default(),
    };
    Ok((prepared, running))
}

/// The VM after its generation is known.
struct Running {
    /// Belongs to the current generation.
    about: About,
    variables: Variables,
    rate: Rate,
    failures: Repeated,
}

impl Running {
    fn save(&self, current: &Generation) -> Result<Saved, Stop> {
        let saved = state::save(current, &self.about, &self.variables);
        saved.map_err(|e| Stop::Fault(format!("the variables cannot be saved: {e:?}")))
    }

    fn handle<F: Files>(
        &mut self,
        server: &mut Server,
        active: &mut Active<F>,
        request: Vec<u8>,
        log: &mut Log,
    ) -> Result<Vec<u8>, Stop> {
        let handled = guest::handle(&mut self.variables, request).map_err(|WrongRequest| {
            Stop::Fault("the VMM has sent a request that its device has to refuse".into())
        })?;
        let (content, pending) = match handled {
            Handled::Answer(answer) => return Ok(answer),
            Handled::Store(content, pending) => (content, pending),
        };
        let wait = self.rate.add(Instant::now());
        thread::sleep(wait);
        server.saving(!wait.is_zero())?;
        let result = self.store(active, content, log)?;
        Ok(pending.answer(result))
    }

    /// The inner error is for the guest, and then nothing has changed.
    fn store<F: Files>(
        &mut self,
        active: &mut Active<F>,
        content: Content,
        log: &mut Log,
    ) -> Result<Result<(), Refused>, Stop> {
        let about = About {
            reason: Reason::Guest,
            note: String::new(),
            source: None,
        };
        let error = match active.commit(&about, &content) {
            Ok(_) => {
                self.about = about;
                self.variables.replace(content);
                return Ok(Ok(()));
            }
            Err(e @ CommitError::Unknown(_)) => return Err(Stop::Fault(e.to_string())),
            Err(e) => e,
        };
        if let Some(count) = self.failures.add(Instant::now()) {
            match count {
                1 => log.write(&error),
                count => log.write(format_args!("{error} ({count} times in the last minutes)")),
            }
        }
        Ok(Err(match error {
            CommitError::NotChanged(e) if is_full(&e) => Refused::NoSpace,
            _ => Refused::Device,
        }))
    }
}

fn is_full(error: &io::Error) -> bool {
    use io::ErrorKind::{QuotaExceeded, StorageFull};
    matches!(error.kind(), StorageFull | QuotaExceeded)
}
