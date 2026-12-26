//! `tivisor status`, `tivisor events` and `tivisor terminate`: each sends one request to a running VM.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::ExitCode;

use tivisor::api::client::{self, ClientError, Format};

/// Exit code if nobody knows whether the request had an effect.
const EXIT_UNKNOWN: u8 = 4;

#[derive(Debug, PartialEq, Eq)]
pub struct Arguments {
    socket: PathBuf,
    request: Request,
}

#[derive(Debug, PartialEq, Eq)]
enum Request {
    Status(Format),
    Events,
    Terminate { instance: Option<String> },
}

impl Arguments {
    /// Whether this is one of the commands.
    pub fn is_command(name: &OsStr) -> bool {
        ["status", "events", "terminate"].iter().any(|n| name == *n)
    }

    /// Reads the arguments after this command. The error is a message for the user.
    pub fn parse(command: &OsStr, arguments: &[OsString]) -> Result<Self, String> {
        let (is_status, is_terminate) = (command == "status", command == "terminate");
        let (mut socket, mut instance, mut is_json) = (None, None, false);
        let mut arguments = arguments.iter();
        while let Some(argument) = arguments.next() {
            if is_status && argument == "--json" {
                if std::mem::replace(&mut is_json, true) {
                    return Err("--json is given twice".into());
                }
                continue;
            }
            let bytes = argument.as_bytes();
            let (name, value) = match bytes.iter().position(|&b| b == b'=') {
                Some(i) => (&bytes[..i], Some(OsStr::from_bytes(&bytes[i + 1..]))),
                None => (bytes, None),
            };
            let (name, place) = match name {
                b"--api" => ("--api", &mut socket),
                b"--instance" if is_terminate => ("--instance", &mut instance),
                _ => return Err(format!("unknown argument {argument:?}")),
            };
            let value = value.or_else(|| arguments.next().map(OsString::as_os_str));
            let value = value.ok_or_else(|| format!("{name} needs a value"))?;
            if place.replace(value).is_some() {
                return Err(format!("{name} is given twice"));
            }
        }
        let instance = instance.map(|instance| {
            let text = instance.to_str().filter(|text| !text.is_empty());
            text.map(str::to_owned).ok_or_else(|| {
                format!("--instance {instance:?}: use the one that tivisor status shows")
            })
        });
        Ok(Self {
            socket: socket.ok_or("--api is missing")?.into(),
            request: if is_status {
                Request::Status(match is_json {
                    true => Format::Json,
                    false => Format::Text,
                })
            } else if is_terminate {
                Request::Terminate {
                    instance: instance.transpose()?,
                }
            } else {
                Request::Events
            },
        })
    }

    pub fn run(&self) -> ExitCode {
        let socket = &self.socket;
        let (result, advice) = match &self.request {
            Request::Status(format) => (client::status(socket, *format), ""),
            Request::Events => {
                let mut output = Ok(());
                let result = client::events(socket, std::io::stdout(), |lines| {
                    output = crate::write(lines);
                    output.is_ok()
                });
                if output.is_err() {
                    return crate::end_of_output(output);
                }
                (result.map(|()| String::new()), "")
            }
            Request::Terminate { instance } => (
                client::terminate(socket, instance.as_deref()).map(|()| String::new()),
                "\nhint: this is also possible if the VM ends at the same time. The command can be \
                 repeated, but with --instance if another VM can have the same path by then",
            ),
        };
        let error = match result {
            Ok(text) if text.is_empty() => return ExitCode::SUCCESS,
            Ok(text) => return crate::print(&text),
            Err(error) => error,
        };
        let (code, advice) = match error {
            ClientError::Unknown(_) => (ExitCode::from(EXIT_UNKNOWN), advice),
            ClientError::NotSent(_) | ClientError::Refused(_) => (ExitCode::FAILURE, ""),
        };
        crate::print_error(&format!("error: {socket:?}: {error}{advice}"));
        code
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(command: &str, arguments: &[&str]) -> Result<Arguments, String> {
        let arguments: Vec<_> = arguments.iter().map(OsString::from).collect();
        Arguments::parse(command.as_ref(), &arguments)
    }

    #[test]
    fn the_arguments_are_read() {
        let terminate = |instance: Option<&str>| Request::Terminate {
            instance: instance.map(str::to_owned),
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
        ] {
            assert!(Arguments::is_command(command.as_ref()));
            let expected = Arguments {
                socket: "a=b".into(),
                request,
            };
            assert_eq!(parse(command, arguments), Ok(expected));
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
