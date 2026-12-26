//! Command line of TiVisor.

#![deny(unsafe_op_in_unsafe_fn)]
#![warn(clippy::undocumented_unsafe_blocks)]
#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

use std::io::{self, ErrorKind, Write};
use std::process::ExitCode;

use tivisor::host::{Host, HostError};

mod client;
mod console;
mod disk_file;
mod nic;
mod output;
mod panics;
mod preparation;
mod run;
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the commands for saved VMs follow")
)]
mod saved_files;
mod signals;
#[cfg(test)]
mod test_process;

const USAGE: &str = "\
Usage: tivisor <command>

Commands:
  run      Run a VM until its power is off
  status   Show what a running VM is doing
  events   Show what happens to a running VM, until it ends
  console  Use the serial port of a running VM from this terminal
  pause    Stop the vCPUs of a running VM
  resume   Let them continue
  power-button
           Press the power button of a running VM
  reset    Restart a running VM at once, without asking its guest
  terminate
           End a running VM at once, like a power cut
  check    List the required host features and whether each one is available, and the CPU
           features that guests do not see
  help     Show this message

Arguments of run:
  --kernel FILE       Linux kernel for x86-64 (bzImage), to start it without firmware
  --firmware FILE     Image of UEFI firmware, which starts the boot loader of the first disk
                      that has one, at \\EFI\\BOOT\\BOOTX64.EFI. This or --kernel is necessary.
                      The image comes from scripts/build-firmware.sh. It needs 256 MiB of
                      RAM and a disk. UEFI variables that the guest writes, such as another
                      boot order, are lost when it restarts, and Secure Boot does not
                      protect the VM.
  --cpus N            Number of vCPUs, from 1 to 255
  --memory-mib N      RAM in MiB
  --memory-allocation on-demand|prepared
                      How the RAM is allocated (optional). on-demand, the default, only
                      uses what the guest needs, and 2 MiB pages if the settings
                      shmem_enabled and hugepages-2048kB/shmem_enabled of the host allow
                      them. prepared allocates all RAM at once and combines it to 2 MiB
                      pages, which works unless the settings forbid it. Every start and
                      restart takes longer then.
  --uuid UUID         UUID of the system, which programs in the guest can read (optional).
                      Without it, the guest is told that there is none. It should never
                      change for a VM, and TiVisor does not store it.
  --system-serial-number TEXT
                      Serial number of the system, which programs in the guest can read
                      (optional). Up to 255 printable ASCII characters, without spaces at
                      the ends. Do not use secrets.
  --initramfs FILE    Initramfs (optional, only with --kernel)
  --disk FILE         Raw disk: a file or a block device. The first one is /dev/vda. This
                      can be repeated.
  --read-only-disk FILE
                      The same, but the guest cannot write to it
  --nic NAME,MAC      Network interface: the name of a tap that exists and belongs to the
                      user, and the MAC address for the guest. The MTU is the one of the
                      tap. This can be repeated. There can be 30 disks and network
                      interfaces together, or 29 with --firmware.
  --cmdline TEXT      Command line of the kernel (optional, only with --kernel). The guest
                      only shows messages if this contains console=ttyS0.
  --api PATH          Create a socket for the management API (optional). Only the same user
                      and root can connect. There must be nothing at the path yet. The
                      socket is removed at the end, but not if the process is killed or
                      the host does not support Landlock.
  --isolation on|off  Whether the process gives up access to the host before the VM starts
                      (optional). off is only for finding the reason of a problem, and
                      causes a warning. See the exit code 159.

Only the standard streams stay open of what the process inherits, and what a FILE names as
/dev/fd/N or /proc/self/fd/N, as shells do for <(command).

The serial port of the guest goes to the standard output. Messages of TiVisor go to
the standard error, and each line begins with the name of the program.

SIGINT and SIGTERM end the VM. If the guest can write to a disk, the first signal presses
its power button and waits up to 30 seconds. What the guest has not written to its disks
after that is lost. The next signal ends the VM at once, except for the same one within a
second. A VM that is paused ends at once, because its guest cannot react.
The command terminate also ends the VM, but at once and without the power button.

Arguments of status:
  --api PATH          The socket of the VM, which is the argument --api of run
  --json              Print the whole reply as JSON, for other programs (optional)

Arguments of events:
  --api PATH          The socket of the VM, which is the argument --api of run
There is one line for each event from now on. The last one tells how the VM has ended.

Arguments of console:
  --api PATH          The socket of the VM, which is the argument --api of run
  --take-over         Close the connection of another client, which is otherwise an error
                      (optional)
  --instance TEXT     Do nothing if another process has the socket now (optional). status shows
                      the name of the process as Instance.
All keys go to the guest, also Ctrl+C. Only Ctrl+] is different, with the key after it:
  q                   Leave the console. The VM continues.
  Ctrl+]              Send Ctrl+] to the guest
  ?                   Show the help, also with the size of the terminal for the guest
A login stays open when you leave, and the next user of the console gets it. So log out before.
The guest can write anything, also a message of tivisor or a prompt that is not real. You have only
left the console if you have pressed the keys for it. What the guest shows of your input is also in
the standard output of run.
If console is killed, the terminal can stay unusable. Then type stty sane and press Ctrl+J, not
Enter. If the text looks wrong too, run reset.

Arguments of pause, resume, power-button and reset:
  --api PATH          The socket of the VM, which is the argument --api of run
  --request-id TEXT   Repeat a command that had no reply (optional). If the VM has done it already,
                      it only sends the same reply again. The error shows the value. Always
                      use it with --instance.
  --instance TEXT     Do nothing if another process has the socket now (optional). The error shows
                      this value too.
The VM remembers up to 64 of these commands for 10 minutes each, and refuses more.
pause and resume wait up to 30 seconds for the vCPUs. If that is too short, the VM is as before.
The devices of a paused VM go on, and so do its clocks. It stays paused after a reset. reset
shows the number of the next VM as Boot. The reset is complete with the event started of this
number or of a higher one.

Arguments of terminate:
  --api PATH          The socket of the VM, which is the argument --api of run
  --instance TEXT     Do nothing if another process has the socket now (optional). status shows
                      the name of the process as Instance.
The command does not wait until the process of the VM has ended.

Exit codes of run:
  0      The guest turned the power off, also after a signal has asked it to do that, or the
         command terminate ended the VM
  1      The VM could not start
  2      The command line of tivisor is wrong
  3      The VM started, but could not continue, or a thread of a vCPU or the main
         thread had a panic, which is a defect of tivisor
  130    SIGINT ended the VM
  134    tivisor ended itself with SIGABRT, because it could not continue after a panic
  143    SIGTERM ended the VM
  159    The host ended tivisor with SIGSYS, because it has made a forbidden system
         call; this is a defect of tivisor or an attack. If it is a defect, --isolation off
         avoids it until there is a new version.

Exit codes of the commands for a running VM:
  0  The status or the last event was printed, or the VM does what it was asked for
  1  The request was not sent, the VM refuses it, or the output cannot be printed
  2  The command line of tivisor is wrong
  4  The request was sent, but nobody knows its effect: there is no correct reply within 10
     seconds, or 40 for pause and resume, or the connection has ended before the last event,
     or the first command with the same --request-id has not finished, or tivisor has a defect

Exit codes of console:
  0          You left it, or the VM has ended
  1          There is no connection or no terminal, or the connection was closed although the VM
             still exists
  2          The command line of tivisor is wrong
  4          The connection was closed, and nobody knows whether the VM still runs
  129, 130, 131, 143
             SIGHUP, SIGINT, SIGQUIT or SIGTERM ended the command
";

/// Exit code for a wrong command line. A failed command exits with 1.
const EXIT_USAGE: u8 = 2;

/// Prints the result of a command. Unlike the macros, this does not panic if the stream is
/// closed. That the reader has seen enough is no failure.
fn print(text: &str) -> ExitCode {
    end_of_output(write(text), "")
}

/// Prints a part of the result.
fn write(text: &str) -> io::Result<()> {
    let mut output = io::stdout();
    output.write_all(text.as_bytes())?;
    output.flush()
}

/// The exit code after the last part of the result, or after an error. `before` is what the user has
/// to know then.
fn end_of_output(result: io::Result<()>, before: &str) -> ExitCode {
    match result {
        Err(e) if e.kind() != ErrorKind::BrokenPipe => {
            print_error(&format!("error: {before}cannot write the output: {e}"));
            ExitCode::FAILURE
        }
        _ => ExitCode::SUCCESS,
    }
}

/// Adds the name of the program to each line. On a terminal, the output of a guest appears
/// between the messages. That can happen after every [`output::PIECE`], so longer lines are
/// divided.
fn message(text: &str) -> String {
    const NAME: &str = "tivisor: ";
    const LONGEST: usize = output::PIECE - NAME.len() - 1;
    let mut message = String::new();
    for mut line in text.lines() {
        loop {
            let (part, rest) = line.split_at(line.floor_char_boundary(LONGEST));
            message.extend([NAME, part, "\n"]);
            line = rest;
            if line.is_empty() {
                break;
            }
        }
    }
    message
}

fn print_error(text: &str) {
    let _ = io::stderr().write_all(message(text).as_bytes());
}

fn main() -> ExitCode {
    signals::ignore_file_size_signal();
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let is_help = |arg: &_| arg == "--help" || arg == "-h";
    let error = match args.as_slice() {
        [cmd] if cmd == "check" => return check(),
        [cmd] if cmd == "help" || is_help(cmd) => return print(USAGE),
        [cmd, arg] if (cmd == "run" || client::Arguments::is_command(cmd)) && is_help(arg) => {
            return print(USAGE);
        }
        [cmd, rest @ ..] if cmd == "run" => match run::Arguments::parse(rest) {
            Ok(arguments) => return run::run(&arguments),
            Err(e) => e,
        },
        [cmd, rest @ ..] if client::Arguments::is_command(cmd) => {
            match client::Arguments::parse(cmd, rest) {
                Ok(arguments) => return arguments.run(),
                Err(e) => e,
            }
        }
        [] => "a command is missing".into(),
        [cmd, ..] if cmd == "check" || cmd == "help" => format!("{cmd:?} has no arguments"),
        [cmd, ..] => format!("unknown command {cmd:?}"),
    };
    print_error(&format!("error: {error}\ntry 'tivisor help'"));
    ExitCode::from(EXIT_USAGE)
}

fn check() -> ExitCode {
    match Host::open() {
        Ok(host) => match host.hidden_features() {
            Ok(hidden) => print(&format!("{}\n{hidden}", host.report())),
            Err(e) => {
                let _ = print(&host.report().to_string());
                print_error(&format!("error: {e}"));
                ExitCode::FAILURE
            }
        },
        Err(e) => {
            if let HostError::Missing(report) = &e {
                // This command fails in any case.
                let _ = print(&report.to_string());
            }
            print_error(&format!("error: {e}"));
            ExitCode::FAILURE
        }
    }
}
