//! The command `save`: creates the files of a saved VM, lets the VMM write them, and gives them their
//! names when they are complete (10.2 in docs/spec/02-management-api/02-vmm-socket.md).
//!
//! The exit code tells a script what to do with the data. 1 means that there are none, so everything
//! after the data are complete has another one. Files are only deleted if the VM was not saved. Complete
//! data stay in every case: somebody else can end the VM at any time, also after the last look at it,
//! and then nothing else has the memory of the guest.

use std::fmt::Write as _;
use std::io::{self, IsTerminal, Write as _};
use std::mem::MaybeUninit;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI32, AtomicI64, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use std::{fmt, ptr};

use tivisor::api::client::{self, ClientError, Identity, Job, JobState, PartlyRecorded};

use crate::client::{EXIT_UNKNOWN, FROM_DISKS, MAY_HAVE_RUN, SAME_DISKS, is_gone};
use crate::saved_files::{
    GIVE_NAMES, MAY_BE_OLD, NewFiles, RAM, STATE, after_later_save, use_unknown_files,
    without_later_save,
};

/// The data are complete, but the VM was not ended as the user wanted.
const EXIT_NOT_TERMINATED: u8 = 3;

/// Most bytes in the path of a UNIX socket, which has a zero after it.
const MAX_SOCKET_PATH: usize = 107;
/// How often to ask the VMM for the job.
const INTERVAL: Duration = Duration::from_millis(200);
/// How long the VMM can be silent before nobody knows what has become of the job.
const LONGEST_SILENCE: Duration = Duration::from_secs(30);
/// How many errors this takes at least.
const FEWEST_ERRORS: u32 = 3;
/// How long after a signal the same one does not count. It can come twice, for example from a
/// terminal and from a program that passes it on.
const SAME_SIGNAL: Duration = Duration::from_secs(1);

/// The arguments, except for the socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub directory: PathBuf,
    /// End the VM when its data are complete.
    pub terminate: bool,
    /// For the stop of the VM and the flush of its disks.
    pub timeout: Option<Duration>,
    pub instance: Option<String>,
}

pub fn run(socket: &Path, options: &Options) -> ExitCode {
    signals::catch();
    let end = save(socket, options);
    signals::set_end(end.code);
    let mut output = crate::message(&end.text);
    // As it is, so that the whole line can be copied.
    output.extend(end.command.iter().flat_map(|command| [command, "\n"]));
    let _ = io::stderr().write_all(output.as_bytes());
    ExitCode::from(end.code)
}

/// The end of the command.
struct End {
    code: u8,
    text: String,
    /// The last line, which the user can copy into a shell.
    command: Option<String>,
}

impl End {
    fn new(code: u8, text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            code,
            text,
            command: None,
        }
    }

    /// There are no data, and the user can correct something.
    fn failed(text: impl fmt::Display) -> Self {
        Self::new(1, format!("error: {text}"))
    }
}

/// What has become of the job.
enum Outcome {
    /// It has not even begun. The VM is as before.
    Refused(ClientError),
    Ended(Job),
    /// Nobody knows it.
    Unknown(String),
}

fn save(socket: &Path, options: &Options) -> End {
    let directory = &options.directory;
    let nothing_done = |error: ClientError| End::failed(format!("{socket:?}: {error}"));
    let before = match client::current(socket) {
        Ok(current) => current,
        // This request has no effect, whatever has become of it.
        Err(error) => return nothing_done(error),
    };
    let instance = options.instance.as_ref().unwrap_or(&before.instance);
    if *instance != before.instance {
        return End::failed(format!(
            "{socket:?}: another process has the socket now ({}). Nothing was changed",
            before.instance
        ));
    }
    let identity = match Identity::new(socket, None, Some(instance.clone())) {
        Ok(identity) => identity,
        Err(error) => return nothing_done(error),
    };
    signals::set_message(crate::message(&format!(
        "error: stopped without waiting for the result. The save can still go on, and the VM can be \
         paused after it: tivisor status shows this\n{}",
        keep(directory, instance)
    )));
    let files = match NewFiles::create(directory) {
        Ok(files) => files,
        Err(error) => return End::failed(format!("the VM was not saved: {error}")),
    };
    let outcome = match signals::caught() {
        Some(signal) => return remove(files, canceled(signal)),
        None => wait_for_job(socket, &identity, &files, options.timeout),
    };
    let job = match outcome {
        Outcome::Refused(error) => return remove(files, nothing_done(error)),
        Outcome::Unknown(reason) => {
            return End::new(
                EXIT_UNKNOWN,
                format!(
                    "error: nobody knows whether the VM was saved: {reason}\n{}",
                    keep(directory, instance)
                ),
            );
        }
        Outcome::Ended(job) => job,
    };
    let reason = job.error.as_deref().unwrap_or("no reason is known");
    match (job.state, signals::caught()) {
        (JobState::Succeeded, _) => {}
        (JobState::Canceled, Some(signal)) if reason.starts_with("Canceled:") => {
            return remove(files, canceled(signal));
        }
        (state, signal) => {
            let status = "tivisor status shows what the VM does now";
            let mut end = End::failed(format!("the VM was not saved: {reason}\n{status}"));
            // A reset or the end of the VM was faster than the signal.
            if let (JobState::Canceled, Some(signal)) = (state, signal) {
                end.code = 128 + signal as u8;
            }
            return remove(files, end);
        }
    }
    if let Err(error) = files.commit() {
        signals::set_end(EXIT_UNKNOWN);
        // Nothing here decides about the files. The VM can end after any look at it.
        let now = look(socket, instance, &job);
        // As late as possible. Without both files, only the VM has the memory of the guest.
        if !files.are_there() {
            return End::new(
                EXIT_UNKNOWN,
                incomplete(directory, instance, &error, &now, &job),
            );
        }
        let can_be_there = now.can_be_asked();
        let command = can_be_there.then(|| terminate_command(socket, instance, &job));
        let when_to_delete = now.when_to_delete(instance);
        let how_to_end = match now {
            // Its process does not wait for that.
            Now::Ending => {
                "\nhint: the process of the VM ends soon, so run this now, before you do anything with \
                 the files. If it succeeds, the VM has not run after the save"
            }
            _ if can_be_there => {
                "\nhint: run this only when the files have their names. It ends the VM at once, \
                 unless it has run after the save"
            }
            _ => "",
        };
        let now = match now {
            Now::Paused => "The VM is still paused. You can save it again to a new directory, and delete \
                            the files of this save when the new one has ended with exit code 0 or \
                            3. Or tivisor resume continues it, and then these files do not fit to its \
                            disks any more"
                .into(),
            Now::Changed => format!("The VM is not paused any more as it was saved: {HAS_CHANGED}"),
            Now::Unknown(reason) => format!(
                "{reason}. If the VM has run after it was saved, the files do not fit to its disks"
            ),
            Now::Ending => format!("{ENDS}, and cannot be saved again\nwarning: {MAY_BE_OLD}"),
            Now::Ended => format!(
                "{HAS_DONE_NOTHING}. So {FIT}. It cannot be saved again, so these files are the only data that have its \
                 memory"
            ),
            Now::Silent(reason) | Now::Forgotten(reason) => {
                format!("{reason}\nwarning: {MAY_BE_OLD}")
            }
            Now::Replaced(reason) => {
                format!("{reason}\nwarning: {MAY_BE_OLD}\nwarning: {SAME_DISKS}")
            }
        };
        let text = format!(
            "error: the VM was saved, but the last step has failed, which gives the files \
             their names: {error}{}\n{now}\n{}{}{how_to_end}",
            warnings(&job),
            rescue(directory, &when_to_delete),
            only_id(&job)
        );
        return End {
            command,
            ..End::new(EXIT_UNKNOWN, text)
        };
    }
    finish(socket, options, instance, &job)
}

/// What the VM does after it was saved.
enum Now {
    /// It has done nothing since then.
    Paused,
    /// It is not the one any more that was saved.
    Changed,
    /// It ends, or has ended, and has done nothing since then.
    Ended,
    /// It ends, and has not told yet whether it has done anything.
    Ending,
    /// It cannot be told, for this reason.
    Unknown(String),
    /// There is no answer, for this reason. The process is probably gone, but it can also have too many
    /// connections.
    Silent(String),
    /// Another process has the socket. This says it.
    Replaced(String),
    /// The VM exists, but does not know the save any more. This says it.
    Forgotten(String),
}

/// Finds out what the VM does. Somebody else can change that at any time.
fn look(socket: &Path, instance: &str, job: &Job) -> Now {
    let unknown = |error| {
        let reason = format!("The state of the VM is unknown: {error}");
        match error {
            _ if error.is_job_not_found() => Now::Forgotten(reason),
            ClientError::Refused(_) if is_gone(&error) => Now::Replaced(reason),
            ClientError::Unknown(_) => Now::Silent(reason),
            _ if is_gone(&error) => Now::Silent(reason),
            _ => Now::Unknown(reason),
        }
    };
    // The job first. It tells whether the VM has done anything, but looks the same if the VM has ended
    // without that. Only a VM that is still there after it has stood still until then.
    match client::job(socket, instance, job).map(|job| job.vm_unchanged) {
        Ok(Some(true)) => {}
        Ok(Some(false)) => return Now::Changed,
        Ok(None) => {
            let text = "The VM does not tell whether it has continued after the save";
            return Now::Unknown(text.into());
        }
        Err(error) => return unknown(error),
    }
    match client::current(socket) {
        Ok(now) if now.instance != instance => {
            Now::Replaced("Another process has the socket now".into())
        }
        Ok(now) if now.is_paused() => Now::Paused,
        // No guest runs any more, so the job tells now what is true for ever. It could not before,
        // because the VM could continue between the two questions.
        Ok(now) if now.is_at_its_end() => {
            match client::job(socket, instance, job).map(|job| job.vm_unchanged) {
                Ok(Some(true)) => Now::Ended,
                Ok(Some(false)) => Now::Changed,
                Err(error) if error.is_other_instance() => unknown(error),
                // The process does not wait for this. The command that ends the VM can still tell it.
                Ok(None) | Err(_) => Now::Ending,
            }
        }
        Ok(now) if now.is_ending() => Now::Ending,
        // It has continued between the two questions.
        Ok(now) if now.is_idle() => Now::Changed,
        Ok(_) => Now::Unknown("Another operation is not finished yet".into()),
        Err(error) => unknown(error),
    }
}

const ENDS: &str = "The VM ends";
const HAS_DONE_NOTHING: &str = "The VM ends, and has done nothing since the save";
const FIT: &str = "the saved data fit to its disks, as long as nothing else has written to them";
/// If the VM ends, and its files are not complete.
const LOOK_FOR_FILES: &str = "the VM cannot be saved again. Keep what is left, and look for the \
                              missing files, because they can be the only data of the guest";
/// Why a VM is not ended that has continued.
pub const HAS_CHANGED: &str = "it has continued, was reset or has failed after it was saved. The saved \
                               data do not fit to its disks any more, so do not continue the saved \
                               VM with them as they are now";

/// The command that ends this VM, but only as long as it has done nothing since the save. The user can
/// run it in any directory.
fn terminate_command(socket: &Path, instance: &str, job: &Job) -> String {
    let absolute = std::path::absolute(socket).ok();
    // The kernel does not accept a longer path for a socket, but the given one works here.
    let absolute = absolute.filter(|path| path.as_os_str().len() <= MAX_SOCKET_PATH);
    let (path, id) = (shell_word(absolute.as_deref().unwrap_or(socket)), job.id());
    format!("tivisor terminate --api {path} --instance {instance} --unchanged-since {id}")
}

/// The path as a shell reads it.
fn shell_word(path: &Path) -> String {
    let is_simple = |c: char| c.is_ascii_alphanumeric() || "/._-+,:@%=".contains(c);
    match path.to_str() {
        Some(path) if !path.is_empty() && path.chars().all(is_simple) => path.into(),
        Some(path) if !path.contains(char::is_control) => {
            format!("'{}'", path.replace('\'', r"'\''"))
        }
        // The message could not show it.
        _ => "PATH".into(),
    }
}

impl Now {
    /// When nobody needs the files of a save any more that could not get their names. It follows "only".
    fn when_to_delete(&self, instance: &str) -> String {
        const NO_LATER_SAVE: &str = without_later_save!();
        match self {
            Self::Ended | Self::Ending => NO_LATER_SAVE.into(),
            // For the others too, the VM can end or fail before the user reads this.
            _ => format!(
                "{}. If there is no such save, and the VM cannot be saved again or does not exist any \
                 more, only {NO_LATER_SAVE}",
                format_args!(after_later_save!("instance {}"), instance)
            ),
        }
    }

    /// Whether `tivisor terminate` can still find out something, or end the VM.
    fn can_be_asked(&self) -> bool {
        matches!(self, Self::Paused | Self::Ending | Self::Silent(_))
    }

    /// What the user has to know if the VM is not ended. If it is paused, the command that ends it
    /// comes after this.
    fn describe(&self) -> String {
        match self {
            Self::Paused => "The VM is still paused. Do not copy its disks or continue the saved VM with them after \
                 this one has run again. tivisor resume continues this VM. This ends it, unless it has \
                 run until then:"
                .into(),
            Self::Changed => {
                format!("warning: the VM is not paused any more as it was saved: {HAS_CHANGED}")
            }
            Self::Unknown(reason) => format!(
                "warning: {reason}. So it is not certain that the VM is still paused. If it has run \
                 after it was saved, the saved data do not fit to its disks. tivisor status shows what \
                 it does now, but not whether it has run"
            ),
            Self::Ended => format!("{HAS_DONE_NOTHING}. So {FIT}"),
            Self::Ending => format!(
                "warning: {ENDS}\n{}\nhint: the process of the VM ends soon, so run it now:",
                if_silent()
            ),
            Self::Silent(reason) => format!("warning: {reason}\n{}:", if_silent()),
            Self::Replaced(reason) => format!(
                "warning: {reason}. So {MAY_HAVE_RUN}\nhint: if the VM has ended, {FROM_DISKS}\n\
                 warning: {SAME_DISKS}"
            ),
            Self::Forgotten(reason) => {
                format!("warning: {reason}. So {MAY_HAVE_RUN}. Save the VM again")
            }
        }
    }
}

/// What the user has to know if nobody has told whether the VM has ended or run. The command that finds
/// it out comes after this.
fn if_silent() -> String {
    format!(
        "hint: if the VM has ended, and the command below has never succeeded, {FROM_DISKS}\n\
         warning: {MAY_HAVE_RUN}, unless this command succeeds"
    )
}

/// What to do after the data are complete. Nothing here changes them any more.
fn finish(socket: &Path, options: &Options, instance: &str, job: &Job) -> End {
    let disks = &job.disks_not_flushed;
    let id = job.saved_id.as_ref().map_or(String::new(), |id| {
        format!("\nThe ID of the saved data is {id}. tivisor saved show prints the same one")
    });
    let text = format!(
        "the VM was saved in {:?}{}{id}",
        options.directory,
        warnings(job)
    );
    // As late as possible, because others can use the VM too. The code does not depend on it.
    let with_state = |code, describe: &dyn Fn(&Now) -> String| {
        signals::set_end(code);
        let now = look(socket, instance, job);
        End {
            command: now
                .can_be_asked()
                .then(|| terminate_command(socket, instance, job)),
            ..End::new(code, format!("{}\n{}", describe(&now), now.describe()))
        }
    };
    if !options.terminate {
        return with_state(0, &|_| text.clone());
    }
    let not_ended = |who: &str, reason: &str| {
        format!("{text}\nerror: the saved data are complete, but {who}: {reason}")
    };
    let not_ended_now = |reason: &str| {
        with_state(EXIT_NOT_TERMINATED, &|now| match now {
            // It can have ended in another way.
            Now::Ended | Now::Ending | Now::Silent(_) | Now::Replaced(_) => {
                not_ended("this command has not ended the VM", reason)
            }
            _ => not_ended("the VM was not ended", reason),
        })
    };
    if !disks.is_empty() {
        return not_ended_now("decide first what to do about the warning");
    }
    if let Some(signal) = signals::caught() {
        let name = signals::name(signal);
        return not_ended_now(&format!("{name} has come before that"));
    }
    // The VMM only does it if the VM has not continued. Nobody else could decide that in time.
    match client::terminate_saved(socket, instance, job) {
        Ok(()) => End::new(0, format!("{text}\nThe VM ends")),
        Err(error @ ClientError::Unknown(_)) => End {
            command: Some(terminate_command(socket, instance, job)),
            ..End::new(
                EXIT_UNKNOWN,
                format!(
                    "{text}\nerror: the saved data are complete, but nobody knows whether the VM ends: \
                     {error}\n{}:",
                    if_silent()
                ),
            )
        },
        Err(error) if error.is_changed_since_save() => End::new(
            EXIT_NOT_TERMINATED,
            not_ended("the VM was not ended", HAS_CHANGED),
        ),
        // Also a VMM that is too old for the condition.
        Err(error) => not_ended_now(&error.to_string()),
    }
}

/// The warnings about the disks of a saved VM, if there are reasons. Each begins with a new line.
fn warnings(job: &Job) -> String {
    let mut text = String::new();
    let disks = &job.disks_not_flushed;
    if !disks.is_empty() {
        let _ = write!(
            text,
            "\nwarning: the host could not flush {} before. Data that the guest believes to be \
             written can be missing there, for this VM and for the saved one. A new save does not \
             correct this",
            disks.join(", ")
        );
    }
    for PartlyRecorded {
        disk,
        recorded,
        chosen,
    } in &job.disks_partly_recorded
    {
        if *recorded == 0 {
            let _ = write!(
                text,
                "\nwarning: no block of {disk} was recorded, so tivisor restore does not compare its \
                 content, and does not notice a wrong disk of the same size or a changed one"
            );
            continue;
        }
        let _ = write!(
            text,
            "\nwarning: only {recorded} of {chosen} blocks of {disk} were recorded, so tivisor \
             restore finds a wrong or changed disk less often"
        );
    }
    text
}

/// The ID for files that are not usable as they are. They have no names yet, or one is missing, so
/// `tivisor saved show` cannot find it. Begins with a new line.
fn only_id(job: &Job) -> String {
    job.saved_id.as_ref().map_or(String::new(), |id| {
        format!(
            "\nThe ID of this save is {id}. It only tells which save the files are from, not that they \
             can be used"
        )
    })
}

/// The end after a signal in time.
fn canceled(signal: libc::c_int) -> End {
    let text = format!(
        "{} has canceled the save. The VM was not saved, and is as before",
        signals::name(signal)
    );
    End::new(128 + signal as u8, text)
}

/// Deletes the files, and tells what is left.
fn remove(files: NewFiles, mut end: End) -> End {
    let left = files.remove();
    if !left.is_empty() {
        end.text = format!(
            "{}\nwarning: cannot delete {}. They can contain keys and passwords of the guest, so \
             delete them yourself",
            end.text,
            left.join(", ")
        );
        if left.iter().any(|name| [STATE, RAM].contains(name)) {
            end.code = EXIT_UNKNOWN;
        }
    }
    end
}

/// What the user has to know if the files stay. Another process can have the socket later, so what
/// `tivisor status` shows only counts together with the name of the process.
fn keep(directory: &Path, instance: &str) -> String {
    format!(
        "The files that were created in {directory:?} are not deleted, because they could be the \
         only data of the guest. They can contain its keys and passwords\n\
         hint: if tivisor status shows the instance {instance}, do not give the files other names, and \
         do not end the VM. When the activity saving is not there any more, save it again to a \
         new directory, and delete these files when the new save has ended with exit code \
         0 or 3. If the VM has failed, it cannot be saved again: then keep the files. Also keep them if \
         tivisor status shows another instance or finds none: they can be complete. In these cases, \
         delete them only {}\n{}",
        without_later_save!(),
        use_unknown_files()
    )
}

/// What the user has to know if another program has deleted, moved or replaced a complete file. This
/// never shows how to end the VM.
fn incomplete(directory: &Path, instance: &str, error: &io::Error, now: &Now, job: &Job) -> String {
    let save_again = "do not end the VM. Save it again to another directory that no other program \
                      changes";
    let when_to_delete = now.when_to_delete(instance);
    let (now, advice) = match now {
        Now::Paused => (
            "The VM is still paused, and only it has the memory of the guest",
            save_again.to_owned(),
        ),
        Now::Changed => (
            "The VM has continued, was reset or has failed since the save, so the files of this save do \
             not fit to its disks any more",
            format!(
                "{save_again}. If it has failed, it cannot be saved any more: then keep what is left, \
                 and look for the missing files"
            ),
        ),
        Now::Ended => (HAS_DONE_NOTHING, LOOK_FOR_FILES.into()),
        Now::Ending => (ENDS, format!("{LOOK_FOR_FILES}\nwarning: {MAY_BE_OLD}")),
        // The VM can have ended, and then another one with this socket is not the right one.
        Now::Unknown(reason)
        | Now::Silent(reason)
        | Now::Replaced(reason)
        | Now::Forgotten(reason) => (
            reason.as_str(),
            format!(
                "if tivisor status shows the instance {instance}, {save_again}. If not, the VM can \
                 have ended: then keep what is left, and look for the missing files, because they \
                 can be the only data of the guest\nwarning: {MAY_BE_OLD}{}",
                match now {
                    Now::Replaced(_) => format!("\nwarning: {SAME_DISKS}"),
                    _ => String::new(),
                }
            ),
        ),
    };
    format!(
        "error: the VM was saved, but at least one of the two files was not found again, so the saved \
         data are not complete. Another program has probably deleted, moved or replaced it: \
         {error}{}\n{now}\nhint: {advice}\n\
         The files that are left of those that were created in {directory:?} are not deleted. They can \
         contain keys and passwords of the guest. Delete them only {when_to_delete}{}",
        warnings(job),
        only_id(job)
    )
}

/// What the user can do with complete files that could not get their names.
fn rescue(directory: &Path, when_to_delete: &str) -> String {
    format!(
        "The files that were created in {directory:?} are complete and are not deleted, because they \
         could be the only data of the guest. They can contain its keys and passwords\n\
         hint: to use them, {GIVE_NAMES}. If sync fails, do not end the VM. The files only fit to the disks as they were at \
         the save, so neither this VM nor anything else may have written to these since then. \
         tivisor restore checks that both files belong together, but it does not find every change \
         of the disks\n\
         hint: delete them, and no files of another save, only {when_to_delete}"
    )
}

/// Begins the job, and waits for its end, also with other connections.
fn wait_for_job(
    socket: &Path,
    identity: &Identity,
    files: &NewFiles,
    timeout: Option<Duration>,
) -> Outcome {
    let timeout = timeout.unwrap_or(client::SAVE_TIMEOUT);
    let begin = || client::save(socket, identity, files.state(), files.ram(), timeout);
    let mut silence = Silence::new();
    let mut job = loop {
        let is_first = silence.error.is_none();
        match begin() {
            Ok(job) => break job,
            Err(error) if is_first && !matches!(error, ClientError::Unknown(_)) => {
                return Outcome::Refused(error);
            }
            // The first request can have begun a job. With the same name, this does not begin
            // another one.
            Err(error) => {
                if let Some(reason) = silence.add(error) {
                    return Outcome::Unknown(reason);
                }
            }
        }
        thread::sleep(INTERVAL);
    };
    let mut silence = Silence::new();
    let mut progress = Progress::new();
    let (mut is_canceling, mut has_told) = (false, false);
    while job.state == JobState::Running {
        progress.show(&job);
        let result = match signals::caught() {
            Some(signal) if !is_canceling => {
                if !has_told {
                    progress.clear();
                    crate::print_error(&format!(
                        "{}: canceling the save. Another signal ends this command without waiting",
                        signals::name(signal)
                    ));
                    has_told = true;
                }
                let result = client::cancel(socket, &identity.instance, &job);
                is_canceling = result.is_ok();
                result
            }
            _ => {
                thread::sleep(INTERVAL);
                client::job(socket, &identity.instance, &job)
            }
        };
        match result {
            Ok(new) => {
                job = new;
                silence = Silence::new();
            }
            Err(error) => {
                if let Some(reason) = silence.add(error) {
                    progress.clear();
                    return Outcome::Unknown(reason);
                }
                if signals::caught().is_some() && !is_canceling {
                    thread::sleep(INTERVAL);
                }
            }
        }
    }
    progress.clear();
    Outcome::Ended(job)
}

/// The time without a useful reply.
struct Silence {
    since: Instant,
    /// If this process was stopped for a while, one error does not tell that the VMM is silent.
    errors: u32,
    error: Option<ClientError>,
}

impl Silence {
    fn new() -> Self {
        Self {
            since: Instant::now(),
            errors: 0,
            error: None,
        }
    }

    /// Adds another error. If it is no use to ask again, this returns the reason.
    fn add(&mut self, error: ClientError) -> Option<String> {
        self.errors += 1;
        let reason = if error.is_job_not_found() {
            Some(format!("the VM does not know this save any more: {error}"))
        } else if error.is_other_instance() {
            Some(format!(
                "the process of the VM has ended: {error}\nwarning: {SAME_DISKS}"
            ))
        } else if error.is_other_process() {
            Some(format!("the process of the VM has ended: {error}"))
        } else {
            (self.since.elapsed() > LONGEST_SILENCE && self.errors >= FEWEST_ERRORS)
                .then(|| format!("the process of the VM does not answer: {error}"))
        };
        self.error = Some(error);
        reason
    }
}

/// How much is done, for somebody who watches. A file gets nothing.
struct Progress {
    is_shown: bool,
    length: usize,
}

impl Progress {
    fn new() -> Self {
        Self {
            is_shown: io::stderr().is_terminal(),
            length: 0,
        }
    }

    fn show(&mut self, job: &Job) {
        // Both numbers come from the VMM.
        let percent = u128::from(job.done_bytes) * 100 / u128::from(job.total_bytes.max(1));
        self.write(&format!("tivisor: saving the RAM: {} %", percent.min(100)));
    }

    /// Makes room for a message.
    fn clear(&mut self) {
        if self.length > 0 {
            self.write("");
            self.write("");
        }
    }

    /// Writes over the last text. The cursor stays behind this one.
    fn write(&mut self, text: &str) {
        if self.is_shown {
            let _ = write!(io::stderr(), "\r{text:<width$}", width = self.length);
            if text.is_empty() {
                let _ = write!(io::stderr(), "\r");
            }
            self.length = text.len();
        }
    }
}

/// The signals that ask the command to end. The first one cancels the save. The second one ends the
/// process in the handler, so that this always works.
mod signals {
    use super::*;

    const SIGNALS: [libc::c_int; 3] = [libc::SIGHUP, libc::SIGINT, libc::SIGTERM];

    static CAUGHT: AtomicI32 = AtomicI32::new(0);
    /// When the first one has come, in milliseconds.
    static TIME: AtomicI64 = AtomicI64::new(0);
    /// The exit code when the result is certain, or -1.
    static END: AtomicI32 = AtomicI32::new(-1);
    /// What to print at the second one. Without it, nothing was done yet.
    static MESSAGE: OnceLock<String> = OnceLock::new();

    /// Handles the signals from now on, except for those that the parent process told this one to
    /// ignore.
    pub fn catch() {
        for signal in SIGNALS {
            // SAFETY: an all-zero action is valid. The handler only does what a handler may do. The
            // signals are valid, so there is no error.
            unsafe {
                let mut action = MaybeUninit::<libc::sigaction>::zeroed().assume_init();
                libc::sigaction(signal, ptr::null(), &mut action);
                if action.sa_sigaction == libc::SIG_IGN {
                    continue;
                }
                action.sa_sigaction = handle as extern "C" fn(libc::c_int) as libc::sighandler_t;
                action.sa_flags = libc::SA_RESTART;
                libc::sigfillset(&mut action.sa_mask);
                libc::sigaction(signal, &action, ptr::null_mut());
            }
        }
    }

    /// The first signal, if there was one.
    pub fn caught() -> Option<libc::c_int> {
        let signal = CAUGHT.load(Ordering::SeqCst);
        (signal != 0).then_some(signal)
    }

    /// From now on, files can be left.
    pub fn set_message(message: String) {
        let _ = MESSAGE.set(message);
    }

    /// The result is certain now, so no signal changes the exit code any more.
    pub fn set_end(code: u8) {
        END.store(code.into(), Ordering::SeqCst);
    }

    pub fn name(signal: libc::c_int) -> &'static str {
        match signal {
            libc::SIGHUP => "SIGHUP",
            libc::SIGINT => "SIGINT",
            _ => "SIGTERM",
        }
    }

    /// Only uses atomic numbers and calls that are allowed here.
    extern "C" fn handle(signal: libc::c_int) {
        // SAFETY: the calls get valid pointers, and are allowed in a handler. The error number is
        // the one of the code that was interrupted.
        unsafe {
            let error = *libc::__errno_location();
            let mut now: libc::timespec = MaybeUninit::zeroed().assume_init();
            libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now);
            let now = now.tv_sec * 1000 + now.tv_nsec / 1_000_000;
            let first = CAUGHT.load(Ordering::SeqCst);
            let mut output = libc::pollfd {
                fd: libc::STDERR_FILENO,
                events: libc::POLLOUT,
                revents: 0,
            };
            // A terminal that was stopped, or a pipe that nobody reads, would keep the process here.
            let has_room = libc::poll(&mut output, 1, 0) > 0;
            let end = END.load(Ordering::SeqCst);
            if end >= 0 {
                // The last message is on its way, unless it cannot be written.
                if !has_room {
                    libc::_exit(end);
                }
            } else if first == 0 {
                TIME.store(now, Ordering::SeqCst);
                CAUGHT.store(signal, Ordering::SeqCst);
            } else {
                let elapsed = now - TIME.load(Ordering::SeqCst);
                let is_same = signal == first && elapsed < SAME_SIGNAL.as_millis() as i64;
                if !is_same {
                    let Some(message) = MESSAGE.get() else {
                        libc::_exit(128 + first);
                    };
                    if has_room {
                        libc::write(libc::STDERR_FILENO, message.as_ptr().cast(), message.len());
                    }
                    libc::_exit(EXIT_UNKNOWN.into());
                }
            }
            *libc::__errno_location() = error;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The user copies it into a shell.
    #[test]
    fn the_command_for_the_end_works_for_every_path() {
        use std::os::unix::ffi::OsStrExt;
        let is_shown = |path: &[u8], expected: &str| {
            let text = shell_word(Path::new(std::ffi::OsStr::from_bytes(path)));
            assert_eq!(text, expected);
        };
        is_shown(b"/run/vm-1/api", "/run/vm-1/api");
        is_shown(b"/a b/$x", "'/a b/$x'");
        is_shown(b"it's", r"'it'\''s'");
        is_shown(b"", "''");
        is_shown(b"/a\nb", "PATH");
        is_shown(b"/\xff", "PATH");
    }

    /// Whoever deletes the files too early can lose the only data of a guest.
    #[test]
    fn the_documentation_has_the_same_conditions_for_the_deletion() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/save-restore.md");
        let text = std::fs::read_to_string(path).unwrap();
        let later = after_later_save!("the same instance in tivisor status");
        // For files without their names, and if one of them was not found again. The condition without
        // a later save is also there for a VM that ends.
        for (condition, count) in [(later, 2), (without_later_save!(), 3)] {
            assert_eq!(text.matches(condition).count(), count, "{condition}");
        }
    }

    /// The help breaks its lines at other places, but must not lose a space or a word there.
    #[test]
    fn the_help_has_the_same_conditions_for_the_deletion() {
        let help = crate::help::Topic::Command("save").text();
        let words: Vec<_> = help.split_whitespace().collect();
        let text = words.join(" ");
        let later = after_later_save!("the same instance in tivisor status");
        for condition in [later, without_later_save!()] {
            let sentence = format!("elete them only {condition}.");
            assert_eq!(text.matches(&sentence).count(), 1, "{sentence}");
        }
    }

    #[test]
    fn only_a_long_silence_with_several_errors_has_no_result() {
        let error = || ClientError::NotSent(io::Error::other("text"));
        let mut silence = Silence::new();
        assert!((0..10).all(|_| silence.add(error()).is_none()));

        let mut silence = Silence::new();
        // The host can have started just now.
        silence.since = match silence.since.checked_sub(LONGEST_SILENCE * 2) {
            Some(since) => since,
            None => return,
        };
        assert_eq!(silence.add(error()), None);
        assert_eq!(silence.add(error()), None);
        let reason = silence.add(error()).unwrap();
        assert!(reason.contains("does not answer"), "{reason}");
    }
}
