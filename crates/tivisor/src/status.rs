//! `tivisor status`: asks a running VM for its status.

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
    format: Format,
}

impl Arguments {
    /// Reads the arguments after `status`. The error is a message for the user.
    pub fn parse(arguments: &[OsString]) -> Result<Self, String> {
        let (mut socket, mut format) = (None, None);
        let mut arguments = arguments.iter();
        while let Some(argument) = arguments.next() {
            let is_repeated = if argument == "--json" {
                format.replace(Format::Json).is_some()
            } else if argument == "--api" {
                let value = arguments.next();
                socket
                    .replace(value.ok_or("--api needs a value")?.as_os_str())
                    .is_some()
            } else if let Some(value) = argument.as_bytes().strip_prefix(b"--api=") {
                socket.replace(OsStr::from_bytes(value)).is_some()
            } else {
                return Err(format!("unknown argument {argument:?}"));
            };
            if is_repeated {
                return Err(format!("{argument:?} is given twice"));
            }
        }
        Ok(Self {
            socket: socket.ok_or("--api is missing")?.into(),
            format: format.unwrap_or(Format::Text),
        })
    }

    pub fn run(&self) -> ExitCode {
        match client::status(&self.socket, self.format) {
            Ok(text) => crate::print(&text),
            Err(error) => {
                crate::print_error(&format!("error: {:?}: {error}", self.socket));
                match error {
                    ClientError::Unknown(_) => ExitCode::from(EXIT_UNKNOWN),
                    ClientError::NotSent(_) | ClientError::Refused(_) => ExitCode::FAILURE,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(arguments: &[&str]) -> Result<Arguments, String> {
        let arguments: Vec<_> = arguments.iter().map(OsString::from).collect();
        Arguments::parse(&arguments)
    }

    #[test]
    fn the_socket_and_the_format_are_read() {
        for (arguments, format) in [
            (&["--api", "a=b"][..], Format::Text),
            (&["--api=a=b"], Format::Text),
            (&["--json", "--api=a=b"], Format::Json),
            (&["--api", "a=b", "--json"], Format::Json),
        ] {
            let expected = Arguments {
                socket: "a=b".into(),
                format,
            };
            assert_eq!(parse(arguments), Ok(expected));
        }
    }

    #[test]
    fn wrong_arguments_are_refused() {
        for (arguments, message) in [
            (&[][..], "--api is missing"),
            (&["--json"], "--api is missing"),
            (&["--api"], "--api needs a value"),
            (&["--api=a", "--api", "b"], "is given twice"),
            (&["--api=a", "--json", "--json"], "is given twice"),
            (&["--api=a", "b"], "unknown argument \"b\""),
            (&["--api=a", "--json=1"], "unknown argument"),
        ] {
            let error = parse(arguments).unwrap_err();
            assert!(error.contains(message), "{arguments:?}: {error}");
        }
    }
}
