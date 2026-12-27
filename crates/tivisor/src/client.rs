//! The commands for a VM that runs already.

use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use tivisor::api::client::{self, After, ClientError, Format, Identity, Operation};

use crate::save_command;
use crate::saved_files::unknown_argument;

/// Exit code if nobody knows whether the request had an effect.
pub const EXIT_UNKNOWN: u8 = 4;

/// If the command that ends a saved VM does not learn whether it has continued.
pub const MAY_HAVE_RUN: &str = "nobody can tell whether the VM has run after the save. Do not use its disks, \
                            or copies of them from after the save, with the saved data";
/// After [`MAY_HAVE_RUN`]: this repeats the command that ends a saved VM.
const UNLESS_REPEATED: &str = "unless this command succeeds when it is repeated, or has succeeded before and nothing \
                               has used the disks since then. If the path for --api was wrong, correct it";

/// How the guest goes on if its process has ended, and nobody knows whether it has run after the save.
pub const FROM_DISKS: &str =
    "start it from its original disks with tivisor run, not from the saved data";
/// If another process has the socket. Two VMs with the same disks would destroy the data on them.
pub const SAME_DISKS: &str = "the VM that has the socket now can use the same disks, for example because \
                              it continues the saved VM. Check that before you start anything from them";

#[derive(Debug, PartialEq, Eq)]
pub struct Arguments {
    socket: PathBuf,
    request: Request,
}

#[derive(Debug, PartialEq, Eq)]
enum Request {
    Status(Format),
    Events,
    Terminate {
        instance: Option<String>,
        /// The job of a save.
        unchanged_since: Option<String>,
    },
    Operate {
        operation: Operation,
        request_id: Option<String>,
        instance: Option<String>,
    },
    Console {
        take_over: bool,
        instance: Option<String>,
    },
    Save(save_command::Options),
}

/// Exit code if the VM has done what was asked for, but its guest does not run because of a disk.
const EXIT_NOT_RUNNING: u8 = 3;

/// The commands that change the VM, but do not end it.
const OPERATIONS: [(&str, Operation); 4] = [
    ("pause", Operation::Pause),
    ("resume", Operation::Resume),
    ("power-button", Operation::PressPowerButton),
    ("reset", Operation::Reset),
];

impl Arguments {
    /// Whether this is one of the commands.
    pub fn is_command(name: &OsStr) -> bool {
        let mut names = ["status", "events", "terminate", "console", "save"].into_iter();
        names.any(|n| name == n) || OPERATIONS.iter().any(|(n, _)| name == *n)
    }

    /// Reads the arguments after this command. The error is a message for the user.
    pub fn parse(command: &OsStr, arguments: &[OsString]) -> Result<Self, String> {
        let (is_status, is_terminate) = (command == "status", command == "terminate");
        let (is_console, is_save) = (command == "console", command == "save");
        let mut operations = OPERATIONS.iter();
        let operation = operations.find(|(name, _)| command == *name);
        let operation = operation.map(|(_, operation)| *operation);
        let (mut socket, mut instance, mut request_id) = (None, None, None);
        let (mut directory, mut timeout, mut unchanged_since) = (None, None, None);
        let (mut is_json, mut take_over, mut terminate) = (false, false, false);
        let mut retry_disks = false;
        let mut arguments = arguments.iter();
        while let Some(argument) = arguments.next() {
            let flag = if is_status && argument == "--json" {
                Some(&mut is_json)
            } else if is_console && argument == "--take-over" {
                Some(&mut take_over)
            } else if is_save && argument == "--terminate" {
                Some(&mut terminate)
            } else if operation == Some(Operation::Resume) && argument == "--retry-disks" {
                Some(&mut retry_disks)
            } else {
                None
            };
            if let Some(flag) = flag {
                if std::mem::replace(flag, true) {
                    return Err(format!("{} is given twice", argument.display()));
                }
                continue;
            }
            let bytes = argument.as_bytes();
            if is_save && !bytes.starts_with(b"-") {
                if bytes.is_empty() {
                    return Err("the directory for the saved VM has an empty name".into());
                }
                if directory.replace(argument).is_some() {
                    return Err(format!("{argument:?} is a second directory"));
                }
                continue;
            }
            let (name, value) = match bytes.iter().position(|&b| b == b'=') {
                Some(i) => (&bytes[..i], Some(OsStr::from_bytes(&bytes[i + 1..]))),
                None => (bytes, None),
            };
            let (name, place) = match name {
                b"--api" => ("--api", &mut socket),
                b"--instance" if is_terminate || is_console || is_save || operation.is_some() => {
                    ("--instance", &mut instance)
                }
                b"--unchanged-since" if is_terminate => ("--unchanged-since", &mut unchanged_since),
                b"--timeout-seconds" if is_save => ("--timeout-seconds", &mut timeout),
                b"--request-id" if operation.is_some() => ("--request-id", &mut request_id),
                _ if is_save => return Err(unknown_argument(argument)),
                _ => return Err(format!("unknown argument {argument:?}")),
            };
            let value = value.or_else(|| arguments.next().map(OsString::as_os_str));
            let value = value.ok_or_else(|| format!("{name} needs a value"))?;
            if place.replace(value).is_some() {
                return Err(format!("{name} is given twice"));
            }
        }
        let read = |name: &str, value: Option<&OsStr>, advice: &str| {
            let read = |value: &OsStr| {
                let text = value.to_str().filter(|text| Identity::is_valid(text));
                let text = text.map(str::to_owned);
                text.ok_or_else(|| format!("{name} {value:?}: {advice}"))
            };
            value.map(read).transpose()
        };
        let instance = read(
            "--instance",
            instance,
            "use the one that tivisor status shows",
        )?;
        let unchanged_since = read(
            "--unchanged-since",
            unchanged_since,
            "use the job that tivisor save shows, for example job-1",
        )?;
        // Every process counts its jobs from 1, so another VM can have the same.
        if unchanged_since.is_some() && instance.is_none() {
            return Err(
                "--unchanged-since also needs --instance, which tivisor save shows too".into(),
            );
        }
        let request_id = read(
            "--request-id",
            request_id,
            "use up to 64 letters, digits, \"-\", \"_\" and \".\"",
        )?;
        let read_timeout = |value: &OsStr| {
            let seconds = value.to_str().and_then(|text| text.parse().ok());
            let timeout = seconds.map(Duration::from_secs);
            timeout
                .filter(|&t| client::is_save_timeout(t))
                .ok_or_else(|| format!("--timeout-seconds {value:?}: use a number from 1 to 600"))
        };
        let timeout = timeout.map(read_timeout).transpose()?;
        Ok(Self {
            socket: socket.ok_or("--api is missing")?.into(),
            request: if is_status {
                Request::Status(match is_json {
                    true => Format::Json,
                    false => Format::Text,
                })
            } else if is_terminate {
                Request::Terminate {
                    instance,
                    unchanged_since,
                }
            } else if is_console {
                Request::Console {
                    take_over,
                    instance,
                }
            } else if is_save {
                let directory = directory.ok_or("the directory for the saved VM is missing")?;
                Request::Save(save_command::Options {
                    directory: directory.into(),
                    terminate,
                    timeout,
                    instance,
                })
            } else if let Some(operation) = operation {
                Request::Operate {
                    operation: match retry_disks {
                        true => Operation::RetryDisks,
                        false => operation,
                    },
                    request_id,
                    instance,
                }
            } else {
                Request::Events
            },
        })
    }

    pub fn run(&self) -> ExitCode {
        let socket = &self.socket;
        // What follows the error, if it is unknown whether the request had an effect, or in any case.
        let (mut advice, mut details) = ("", String::new());
        // What precedes the error if the result cannot be printed.
        let mut failure = String::new();
        // Why the guest does not run after a resume.
        let mut not_running = None;
        let result = match &self.request {
            Request::Status(format) => client::status(socket, *format),
            Request::Events => {
                let mut output = Ok(());
                let result = client::events(socket, std::io::stdout(), |lines| {
                    output = crate::write(lines);
                    output.is_ok()
                });
                if output.is_err() {
                    return crate::end_of_output(output, "");
                }
                result.map(|()| String::new())
            }
            Request::Console {
                take_over,
                instance,
            } => return crate::console::run(socket, instance.as_deref(), *take_over),
            Request::Save(options) => return save_command::run(socket, options),
            Request::Terminate {
                instance,
                unchanged_since,
            } => {
                let instance = client::instance_or_ask(socket, instance.clone());
                let result = instance.and_then(|instance| {
                    advice = "\nhint: the result is also unknown if the VM ends at the same time. The \
                              command can be repeated with this argument, so that it does not end another \
                              VM that has the same path by then";
                    details = format!(" (--instance {instance})");
                    client::terminate(socket, Some(&instance), unchanged_since.as_deref())
                });
                let reason = match &result {
                    Err(e) if e.is_changed_since_save() => Some(format!(
                        "{}. Do not use copies of the disks from after the save either: the VM can have run \
                         while they were made. This is also the error if this job has not saved the VM",
                        save_command::HAS_CHANGED
                    )),
                    Err(e) if e.is_job_not_found() => Some(format!(
                        "it does not know this job, so {MAY_HAVE_RUN}. Save the VM again, and use \
                             the command that is shown then"
                    )),
                    _ => None,
                };
                if let Some(reason) = reason {
                    let text = format!("error: {socket:?}: the VM was not ended: {reason}");
                    crate::print_error(&text);
                    return ExitCode::FAILURE;
                }
                result.map(|()| String::new())
            }
            Request::Operate {
                operation,
                request_id,
                instance,
            } => {
                let identity = Identity::new(socket, request_id.clone(), instance.clone());
                identity.and_then(|identity| {
                    advice = "\nhint: to repeat the command, add these arguments. If the VM has \
                              done it already, it is then not done again";
                    let Identity {
                        request_id,
                        instance,
                    } = &identity;
                    details = format!(" (--request-id {request_id} --instance {instance})");
                    client::operate(socket, *operation, &identity)
                })
                .map(|after| {
                    not_running = why_not_running(*operation, &after);
                    after.boot.map_or(String::new(), |boot| {
                        // Otherwise it would look as if the VM was not reset.
                        failure = format!("the VM is reset, and the next one has the number {boot}, but ");
                        format!("{:<16}{boot}\n", "Boot:")
                    })
                })
            }
        };
        let is_after_save = matches!(
            &self.request,
            Request::Terminate {
                unchanged_since: Some(_),
                ..
            }
        );
        let error = match result {
            Ok(_) if let Some(reason) = &not_running => {
                crate::print_error(&format!("error: {socket:?}: {reason}"));
                return ExitCode::from(EXIT_NOT_RUNNING);
            }
            Ok(text) if text.is_empty() => return ExitCode::SUCCESS,
            Ok(text) => return crate::end_of_output(crate::write(&text), &failure),
            Err(error) => error,
        };
        // The process that knew it is gone, or has not told it.
        let is_unknown = matches!(error, ClientError::Unknown(_));
        if is_after_save && (is_unknown || is_gone(&error)) {
            // The process can also be there: it has too many connections, or the path is wrong.
            details = format!(
                "\nwarning: {MAY_HAVE_RUN}, {UNLESS_REPEATED}\nhint: if the VM has ended, and this \
                 command has never succeeded, {FROM_DISKS}"
            );
            if matches!(error, ClientError::Refused(_)) {
                let _ = write!(details, "\nwarning: {SAME_DISKS}");
            }
        }
        let (code, advice) = match error {
            ClientError::Unknown(_) => (ExitCode::from(EXIT_UNKNOWN), advice),
            ClientError::NotSent(_) | ClientError::Refused(_) | ClientError::Incomplete(_) => {
                (ExitCode::FAILURE, "")
            }
        };
        crate::print_error(&format!("error: {socket:?}: {error}{details}{advice}"));
        code
    }
}

/// What to tell if the guest does not run after a successful resume, and the user may not expect that.
fn why_not_running(operation: Operation, after: &After) -> Option<String> {
    const RETRY: &str = "tivisor status shows which disk it is and the error. Correct the reason on the host, \
                         for example free some space, and then use tivisor resume --retry-disks";
    match (operation, after.is_paused_by_operator, after.is_paused_by_disk) {
        (Operation::Resume, _, true) => Some(format!(
            "the VM stays paused, because the host could not write to a disk: {RETRY}"
        )),
        (Operation::RetryDisks, _, true) => Some(format!(
            "the host could again not write to a disk, so the VM is paused again: {RETRY}"
        )),
        (Operation::RetryDisks, true, false) => Some(
            "the disks try their writes again, but the VM stays paused, because somebody has paused or \
             saved it: tivisor resume lets it continue"
                .into(),
        ),
        // The answer can come while the disk pauses it.
        (Operation::RetryDisks, false, false) if !after.runs => Some(format!(
            "the disks try their writes again, but the VM does not run now: its state is {}; \
             tivisor status shows more",
            after.state
        )),
        _ => None,
    }
}

/// Whether the process of the VM is probably not there any more, or does not know the save. It can also
/// end between the connection and the request. If it accepts no connection in time, nobody knows.
pub fn is_gone(error: &ClientError) -> bool {
    use std::io::ErrorKind::{BrokenPipe, ConnectionReset, TimedOut};
    let has_no_answer = |kind| matches!(kind, BrokenPipe | ConnectionReset | TimedOut);
    error.is_other_process() || matches!(error, ClientError::NotSent(e) if has_no_answer(e.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(command: &str, arguments: &[&str]) -> Result<Arguments, String> {
        let arguments: Vec<_> = arguments.iter().map(OsString::from).collect();
        Arguments::parse(command.as_ref(), &arguments)
    }

    #[test]
    fn a_process_that_does_not_get_the_request_may_be_gone() {
        use std::io::ErrorKind;
        for (kind, expected) in [
            (ErrorKind::BrokenPipe, true),
            (ErrorKind::ConnectionReset, true),
            (ErrorKind::NotFound, true),
            (ErrorKind::ConnectionRefused, true),
            // It can still be there, with too many connections. Nobody can tell.
            (ErrorKind::TimedOut, true),
            (ErrorKind::PermissionDenied, false),
        ] {
            let error = ClientError::NotSent(kind.into());
            assert_eq!(is_gone(&error), expected, "{kind:?}");
        }
    }

    #[test]
    fn the_arguments_are_read() {
        let terminate = |instance: Option<&str>| Request::Terminate {
            instance: instance.map(str::to_owned),
            unchanged_since: None,
        };
        let operate = |operation, request_id: Option<&str>, instance: Option<&str>| {
            let [request_id, instance] = [request_id, instance].map(|v| v.map(str::to_owned));
            Request::Operate {
                operation,
                request_id,
                instance,
            }
        };
        let save = |directory: &str, terminate, timeout: Option<u64>, instance: Option<&str>| {
            Request::Save(save_command::Options {
                directory: directory.into(),
                terminate,
                timeout: timeout.map(Duration::from_secs),
                instance: instance.map(str::to_owned),
            })
        };
        for (command, arguments, request) in [
            (
                "status",
                &["--api", "a=b"][..],
                Request::Status(Format::Text),
            ),
            ("status", &["--api=a=b"], Request::Status(Format::Text)),
            (
                "status",
                &["--json", "--api=a=b"],
                Request::Status(Format::Json),
            ),
            (
                "status",
                &["--api", "a=b", "--json"],
                Request::Status(Format::Json),
            ),
            ("events", &["--api", "a=b"], Request::Events),
            ("events", &["--api=a=b"], Request::Events),
            ("terminate", &["--api", "a=b"], terminate(None)),
            (
                "terminate",
                &["--api=a=b", "--instance", "0f"],
                terminate(Some("0f")),
            ),
            (
                "terminate",
                &["--instance=0f", "--api=a=b"],
                terminate(Some("0f")),
            ),
            (
                "terminate",
                &["--api=a=b", "--unchanged-since", "job-1", "--instance=0f"],
                Request::Terminate {
                    instance: Some("0f".into()),
                    unchanged_since: Some("job-1".into()),
                },
            ),
            (
                "console",
                &["--api=a=b"],
                Request::Console {
                    take_over: false,
                    instance: None,
                },
            ),
            (
                "console",
                &["--take-over", "--api=a=b", "--instance", "0f"],
                Request::Console {
                    take_over: true,
                    instance: Some("0f".into()),
                },
            ),
            (
                "pause",
                &["--api=a=b"],
                operate(Operation::Pause, None, None),
            ),
            (
                "resume",
                &["--api=a=b", "--request-id", "x-1"],
                operate(Operation::Resume, Some("x-1"), None),
            ),
            (
                "power-button",
                &["--api=a=b", "--instance=0f"],
                operate(Operation::PressPowerButton, None, Some("0f")),
            ),
            (
                "reset",
                &["--request-id=x_.", "--api=a=b", "--instance=0f"],
                operate(Operation::Reset, Some("x_."), Some("0f")),
            ),
            (
                "resume",
                &["--retry-disks", "--api=a=b"],
                operate(Operation::RetryDisks, None, None),
            ),
            (
                "save",
                &["--api=a=b", "dir"],
                save("dir", false, None, None),
            ),
            (
                "save",
                &[
                    "a=b",
                    "--timeout-seconds=600",
                    "--terminate",
                    "--api",
                    "a=b",
                    "--instance",
                    "0f",
                ],
                save("a=b", true, Some(600), Some("0f")),
            ),
        ] {
            assert!(Arguments::is_command(command.as_ref()));
            let expected = Arguments {
                socket: "a=b".into(),
                request,
            };
            assert_eq!(parse(command, arguments), Ok(expected));
        }
    }

    /// Nobody may think that the guest runs if a disk keeps it paused.
    #[test]
    fn a_resume_tells_why_the_guest_does_not_run() {
        let after = |state: &str, runs, is_paused_by_operator, is_paused_by_disk| After {
            boot: None,
            state: state.into(),
            runs,
            is_paused_by_operator,
            is_paused_by_disk,
        };
        let [resume, retry] = [Operation::Resume, Operation::RetryDisks];
        for (operation, after, expected) in [
            (resume, after("running", true, false, false), None),
            (retry, after("running", true, false, false), None),
            (
                resume,
                after("paused", false, false, true),
                Some("stays paused, because the host"),
            ),
            (
                retry,
                after("paused", false, false, true),
                Some("could again not write"),
            ),
            (
                retry,
                after("paused", false, true, true),
                Some("could again not write"),
            ),
            (
                retry,
                after("paused", false, true, false),
                Some("tivisor resume lets it"),
            ),
            // A pause has begun, or the VM ends.
            (
                retry,
                after("running", false, false, false),
                Some("its state is running"),
            ),
            (
                retry,
                after("ended", false, false, false),
                Some("its state is ended"),
            ),
            // As before there were disks that can pause the VM.
            (resume, after("ended", false, false, false), None),
            (Operation::Pause, after("paused", false, true, true), None),
            (Operation::Reset, after("paused", false, true, true), None),
        ] {
            let reason = why_not_running(operation, &after);
            match (&reason, expected) {
                (None, None) => {}
                (Some(reason), Some(expected)) => assert!(reason.contains(expected), "{reason}"),
                _ => panic!("{operation:?} {after:?}: {reason:?}"),
            }
        }
    }

    #[test]
    fn wrong_arguments_are_refused() {
        for (command, arguments, message) in [
            ("status", &[][..], "--api is missing"),
            ("status", &["--json"], "--api is missing"),
            ("status", &["--api"], "--api needs a value"),
            ("status", &["--api=a", "--api", "b"], "is given twice"),
            ("status", &["--api=a", "--json", "--json"], "is given twice"),
            ("status", &["--api=a", "b"], "unknown argument \"b\""),
            ("status", &["--api=a", "--json=1"], "unknown argument"),
            // Otherwise the user could think that it was compared.
            ("status", &["--api=a", "--instance=0"], "unknown argument"),
            ("events", &[], "--api is missing"),
            ("events", &["--api=a", "--json"], "unknown argument"),
            ("events", &["--api=a", "--instance=0"], "unknown argument"),
            ("terminate", &[], "--api is missing"),
            ("terminate", &["--api=a", "--json"], "unknown argument"),
            (
                "terminate",
                &["--api=a", "--instance"],
                "--instance needs a value",
            ),
            // A script with an empty variable does not mean every process.
            ("terminate", &["--api=a", "--instance="], "use the one"),
            ("terminate", &["--api=a", "--instance=a b"], "use the one"),
            (
                "terminate",
                &["--api=a", "--request-id=0"],
                "unknown argument",
            ),
            // Another process can have a job with the same name.
            (
                "terminate",
                &["--api=a", "--unchanged-since=job-1"],
                "also needs --instance",
            ),
            // A script with an empty variable wants the condition too.
            (
                "terminate",
                &["--api=a", "--instance=0f", "--unchanged-since="],
                "use the job",
            ),
            (
                "save",
                &["--api=a", "b", "--unchanged-since=job-1"],
                "unknown argument",
            ),
            ("status", &["--api=a", "--request-id=0"], "unknown argument"),
            ("console", &["--take-over"], "--api is missing"),
            ("console", &["--api=a", "--json"], "unknown argument"),
            ("console", &["--api=a", "--instance="], "use the one"),
            (
                "console",
                &["--take-over", "--api=a", "--take-over"],
                "--take-over is given twice",
            ),
            // Nobody else is disturbed without a clear wish.
            ("console", &["--api=a", "--take-over=0"], "unknown argument"),
            ("reset", &["--api=a", "--take-over"], "unknown argument"),
            ("pause", &["--api=a", "--json"], "unknown argument"),
            ("resume", &[], "--api is missing"),
            ("resume", &["--retry-disks"], "--api is missing"),
            (
                "resume",
                &["--api=a", "--retry-disks", "--retry-disks"],
                "--retry-disks is given twice",
            ),
            ("pause", &["--api=a", "--retry-disks"], "unknown argument"),
            ("power-button", &["--api=a", "--instance="], "use the one"),
            ("reset", &["--api=a", "--request-id="], "use up to 64"),
            ("reset", &["--api=a", "--request-id=a b"], "use up to 64"),
            ("save", &["dir"], "--api is missing"),
            (
                "save",
                &["--api=a", "-d"],
                "unknown argument \"-d\"; write \"./-d\" if this is the directory",
            ),
            (
                "save",
                &["--api=a"],
                "the directory for the saved VM is missing",
            ),
            ("save", &["--api=a", ""], "an empty name"),
            (
                "save",
                &["--api=a", "b", "c"],
                "\"c\" is a second directory",
            ),
            ("save", &["--api=a", "b", "--resume"], "unknown argument"),
            // The command repeats its request itself.
            (
                "save",
                &["--api=a", "b", "--request-id=1"],
                "unknown argument",
            ),
            (
                "save",
                &["--api=a", "b", "--timeout-seconds=0"],
                "from 1 to 600",
            ),
            (
                "save",
                &["--api=a", "b", "--timeout-seconds=601"],
                "from 1 to 600",
            ),
            (
                "save",
                &["--api=a", "b", "--timeout-seconds=x"],
                "from 1 to 600",
            ),
            (
                "save",
                &["--api=a", "b", "--terminate=0"],
                "unknown argument",
            ),
            ("reset", &["--api=a", "--terminate"], "unknown argument"),
            ("reset", &["--api=a", "b"], "unknown argument"),
            (
                "terminate",
                &["--api=a", "--instance=0", "--instance=0"],
                "is given twice",
            ),
        ] {
            let error = parse(command, arguments).unwrap_err();
            assert!(error.contains(message), "{arguments:?}: {error}");
        }
        assert!(!Arguments::is_command("stat".as_ref()));
    }
}
