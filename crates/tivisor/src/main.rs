//! Command line of TiVisor.

#![deny(unsafe_op_in_unsafe_fn)]
#![warn(clippy::undocumented_unsafe_blocks)]
#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

use std::ffi::OsStr;
use std::io::{self, ErrorKind, Write};
use std::process::ExitCode;

use tivisor::host::{Host, HostError};

mod client;
mod console;
mod disk_file;
#[cfg(test)]
#[path = "../tests/common/lists.rs"]
mod lists;
mod nic;
mod output;
mod ownership_command;
mod panics;
mod preparation;
mod run;
mod save_command;
mod saved_command;
mod saved_files;
mod signals;
#[cfg(test)]
mod test_process;

const USAGE: &str = concat!(
    "\
Usage: tivisor <command>

Commands:
  run      Run a VM until its power is off
  restore  Continue a VM that was saved, until its power is off
  status   Show what a running VM is doing
  events   Show what happens to a running VM, until it ends
  console  Use the serial port of a running VM from this terminal
  pause    Stop the vCPUs of a running VM
  resume   Let them continue
  power-button
           Press the power button of a running VM
  reset    Restart a running VM at once, without asking its guest
  save     Save a running VM to files, for restore
  terminate
           End a running VM at once, like a power cut
  ownership create DIR
           Create the ownership record of a VM, for the argument --ownership of run and
           restore: once for each VM, while it is stopped, not saved, and cannot run on another
           host. With --variables GENERATION, which is experimental, it is for a VM with
           --variables-with. tivisor-variables create prints the generation.
  ownership show DIR
           Show what the record says: whether the VM was stopped, and which saved VM continues it
  ownership set-variables DIR --revision REVISION --to GENERATION [--discard-saved]
           Experimental, for a VM with --variables-with: choose which UEFI variables the next start
           uses, after they were changed while the VM was stopped, or its store was created again.
           The record has to be the one that show has printed with this revision. --discard-saved
           gives up the saved VM that the record has.
  saved show DIR
           Show the ID of a saved VM, without restoring it
  check    List the required host features and whether each one is available, and the CPU
           features that guests do not see
  help     Show this message
  version  Show the version of TiVisor, also as --version

Arguments of run:
  --kernel FILE       Linux kernel for x86-64 (bzImage), to start it without firmware
  --firmware FILE     Image of UEFI firmware, which starts the boot loader of the first disk
                      that has one, at \\EFI\\BOOT\\BOOTX64.EFI. This or --kernel is necessary.
                      The image comes from scripts/build-firmware.sh. It needs 256 MiB of
                      RAM and a disk. UEFI variables that the guest writes, such as another
                      boot order, are lost when it restarts, and Secure Boot does not
                      protect the VM.
  --firmware-info FILE
                      What scripts/build-firmware.sh has written about the image
                      (optional). The default is the name of the image with .info at the
                      end, if that file is there. For an image as /dev/fd/N, there is no
                      default, so its kind is only checked with this argument. If the file
                      says that this kind of image cannot start in this VM, TiVisor refuses
                      it. This finds a wrong file, but does not protect the image: whoever
                      can change it can change both
  --variables-with fd=N|socket=PATH
                      Experimental: keep the UEFI variables of the VM (optional). Another
                      process, tivisor-variables serve, has them, and this is the connection to
                      it: a connected socket that TiVisor inherits as the descriptor N, or the
                      path of the socket of that process. Needs --firmware with the image that
                      scripts/build-firmware.sh variables builds, its file with the information,
                      --ownership, and a host with Landlock. There is no way yet to set the keys
                      for Secure Boot.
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
                      As --disk, but the guest cannot write to it
  --disk-with OPTIONS,file=FILE
                      As --disk, with options. All three arguments can be mixed, and the disks
                      have the order of the command line. file= has to be the last one: everything
                      after it is the name, also commas. The options are separated by commas:
                        read-only     The guest cannot write to the disk.
                        discard       The guest can also give back space that it does not use any
                                      more, for example with fstrim. The host can then use that
                                      space for something else. This is also so for space that was
                                      allocated in advance, so the host can have too little of it
                                      later: see --write-errors. Not together with read-only.
                        io-threads=N  How many reads and writes the host does at the same time,
                                      from 8, the default, to 64. All disks of the VM can have 256
                                      together. More helps if the guest has many requests at once
                                      and the storage can do them in parallel. Not for slow storage:
                                      a save, a pause or a restart waits for all of them, and fails
                                      after 30 seconds.
                      fd=N instead of file=FILE is a disk that is already open: the inherited
                      descriptor N. TiVisor locks it, but the lock stays until the last copy of the
                      descriptor is closed. So close yours after the start.
  --nic NAME,MAC      Network interface: the name of a tap that exists and belongs to the
                      user, and the MAC address for the guest. The MTU is the one of the
                      tap. This can be repeated. There can be 30 disks and network
                      interfaces together, or 29 with --firmware.
  --nic-with mac=MAC,mtu=MTU,fd=N
                      As --nic, for a tap that is already open: the inherited descriptor N.
                      TiVisor does not check whether the MTU is the one of the tap.
  --cmdline TEXT      Command line of the kernel (optional, only with --kernel). The guest
                      only shows messages if this contains console=ttyS0.
  --api PATH          Create a socket for the management API (optional). Only the same user
                      and root can connect. There must be nothing at the path yet. The
                      socket is removed at the end, but not if the process is killed or
                      the host does not support Landlock.
  --api-fd N          Use a socket for the management API that the process inherits as the
                      descriptor N, instead of creating one (optional). It must be a UNIX stream
                      socket that listens already. Its file stays at the end. The next process
                      can use the same socket, so most requests have to name the process then,
                      which the commands of tivisor do. Not possible for the user nobody (65534)
                      or the one in /proc/sys/kernel/overflowuid, and not if that is 0 or cannot be
                      read, because users that this system does not know could then connect.
  --api-user UID      One more user who can use the management API, as a number (optional). This
                      user can do everything with the VM, also read its memory. The file of
                      --api PATH stays closed for other users, so this is for --api-fd. Let only
                      the users in question reach that socket: all others are refused, but can
                      delay the requests.
  --paused            Do not run the guest before the command resume (optional, only with --api or
                      --api-fd)
  --failure-timeout SECONDS
                      How long to wait after a failure for the command reset or terminate, up to
                      604800 (optional, only with --api or --api-fd). Without it, the process ends at
                      once. The exit code is the one of a failure in every case, unless a reset
                      helps. A signal ends the wait. If the VM cannot start at all, the process
                      does not wait.
  --shutdown-timeout SECONDS
                      How long the guest can take to turn its power off after SIGINT or SIGTERM,
                      from 1 to 86400 (optional, 30 without it). It only matters if the guest can
                      write to a disk. Whatever sends the signal, for example a service manager,
                      must wait at least 60 seconds longer before it kills the process.
  --write-errors report|pause
                      What happens if the host has no space for a write to a disk, or its storage
                      has an error (optional). report, the default: the guest gets an I/O error.
                      pause: the VM is paused, and its guest notices nothing. Correct the reason,
                      and then use the command resume --retry-disks. Only with --api or --api-fd.
  --isolation on|off  Whether the process gives up access to the host before the VM starts
                      (optional). off is only for finding the reason of a problem, and
                      causes a warning. See the exit code 159.
  --ownership DIR     The ownership record of the VM (optional). It refuses to run the same VM
                      twice at the same time on this host, and to use the same saved VM twice.
                      ownership create creates it, once for each VM, while it is stopped and
                      not saved.
                      Never create it again only because it is not found: it may be on a file
                      system that is not mounted, or on another host. Only what uses this argument
                      is protected, so give it to every run and restore of the VM. The host must
                      support Landlock. Put nothing else in DIR: the process can change and delete
                      everything below it, also after a guest has taken it over.
  --ownership-claim continues|rolled-back|unknown|discards-saved
                      What you know about the disks. It is necessary with --ownership.
                      continues: they are as they were when the VM has ended the last time.
                      rolled-back: you have set them back to an earlier moment, for example with a
                      snapshot. unknown: you do not know that, or somebody else has restored them.
                      The last two give the VM a new VM Generation ID. If the VM was saved
                      when it ended last, use restore. run refuses then, except with rolled-back,
                      which gives up the memory of the guest and this saved VM for ever.
                      discards-saved, only with --variables-with, gives up the same, but the disks
                      are as they were when the VM has ended.

Only the standard streams stay open of what the process inherits, and --api-fd, and fd=N, and what a
FILE names as /dev/fd/N or /proc/self/fd/N, as shells do for <(command).

The serial port of the guest goes to the standard output. Messages of TiVisor go to
the standard error, and each line begins with the name of the program.

SIGINT and SIGTERM end the VM. If the guest can write to a disk, the first signal presses
its power button and waits up to 30 seconds, or as --shutdown-timeout says. What the guest
has not written to its disks after that is lost. The next signal ends the VM at once, except for the
same one within a second. A VM that is paused or has failed ends at once, because its guest cannot
react.
If a write to a disk still waited when the VM ended (--write-errors pause), a warning says that data
can be lost, whatever the reason for the end was. It also comes if the disk was trying such a write
again and the result was not known yet, or if the guest had reset the disk before the write was
repeated successfully.
After the first signal, such a write does not pause the VM any more. If the guest needs this disk to
turn its power off, the VM only ends after this time.
The command terminate also ends the VM, but at once and without the power button.

Arguments of restore, which begin with a directory:
  DIR                 The saved VM: a directory with the files state and ram. Do not change them
                      before the VM runs. After that, the VM does not need them any more.
  --kernel FILE, --initramfs FILE, --cmdline TEXT
                      As for run. The guest already has its kernel, so these are for its next
                      restart. Give the same as for the saved VM; restore does not compare them.
                      Give none of them for a VM that was started with --firmware: it keeps its
                      firmware, which was saved with it.
  --disk FILE, --read-only-disk FILE, --disk-with OPTIONS,file=FILE, --nic NAME,MAC,
  --nic-with mac=MAC,mtu=MTU,fd=N
                      As for run. There must be as many as in the saved VM, in the same order,
                      and with the same sizes and addresses. read-only and discard have to be the
                      same too, but io-threads can be different. The content of the disks has to be
                      the one of the moment of the save. restore compares a few hundred blocks of
                      each disk and refuses one that is different, but it cannot find every change.
                      It also prints which file is in which PCI slot, but it does not wait for an
                      answer.
  --memory-allocation, --api, --api-fd, --api-user, --failure-timeout,
  --shutdown-timeout, --write-errors, --isolation
                      As for run
  --paused            Do not continue the guest before the command resume (optional, only with
                      --api or --api-fd). Until then, the saved VM is as if it was not used.
  --max-memory-mib N  Refuse a VM with more RAM (optional). Without it, the limit is what the host
                      has available (MemAvailable). This finds damaged files and mistakes early. It
                      does not promise that the memory is enough: a container, for example, can have
                      a lower limit, which this does not see.
  --time saved|real   saved, the default, continues the clocks of the guest where they were. The
                      guest has to correct its time then, for example with NTP. real advances them
                      by the time since the save, so the clocks of both hosts have to be right.
  --max-stopped-seconds N
                      Only with --time real: the longest time that the guest may miss (optional,
                      600 without it). The time that it was already stopped before the save counts
                      too. With more than 600, programs in the guest can read wrong times for a
                      moment, even smaller ones than before.
  --generation-id new|keep
                      new, the default, gives the VM a new VM Generation ID. Linux then creates new
                      random seeds, but only with the driver vmgenid, which some images do not have.
                      keep is only right if no other VM continues from the same saved data, now or
                      later.
  --ownership DIR, --ownership-claim continues|rolled-back
                      As for run. With continues, restore refuses a saved VM that does not have
                      the last state of the VM, because the memory of the guest does not fit to
                      disks that it has changed since. Set the disks back to the moment of the save
                      before you use rolled-back. TiVisor cannot check whether you did that, and with
                      other disks, the file systems of the guest can be destroyed.
  --variables-with fd=N|socket=PATH
                      Experimental, and only for a VM that was started with it, which cannot be
                      restored without it. As for run, but tivisor-variables serve has to be started
                      with --for-restore, and no image is necessary. With rolled-back, the VM gets
                      the UEFI variables of the save, and changes of the keys after it are lost.
The number of vCPUs, the RAM, the firmware, the UUID and the serial number come from the saved VM.
Everything else is as for run.
Only one VM may continue from the same saved data, unless each has its own copy of the disks and
another address in the network. --ownership helps with that. The files contain all of the memory of
the guest, also its keys and passwords, so nobody else should be able to read them.

Arguments of status:
  --api PATH          The socket of the VM, which is the argument --api of run or restore
  --json              Print the whole reply as JSON, for other programs (optional)

Arguments of events:
  --api PATH          The socket of the VM, which is the argument --api of run or restore
There is one line for each event from now on. The last one tells how the VM has ended.

Arguments of console:
  --api PATH          The socket of the VM, which is the argument --api of run or restore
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
  --api PATH          The socket of the VM, which is the argument --api of run or restore
  --request-id TEXT   Repeat a command that had no reply (optional). If the VM has done it already,
                      it only sends the same reply again. The error shows the value. Always
                      use it with --instance.
  --instance TEXT     Do nothing if another process has the socket now (optional). The error shows
                      this value too.
  --retry-disks       Only for resume: let the disks try the writes again that have failed, after the VM
                      was paused because of them (--write-errors pause). It continues if nobody
                      else has paused it. Without this argument, resume only ends the pause of the
                      command pause or save, and the VM stays paused if a disk needs it.
The VM remembers up to 56 of these commands for 10 minutes each, and refuses more until then. 8 more
places are only for resume, so this never refuses resume after a pause by tivisor.
pause and resume wait up to 30 seconds for the vCPUs. If that is too short, the VM is as before.
The devices of a paused VM go on, and so do its clocks. It stays paused after a reset. reset
shows the number of the next VM as Boot. The reset is complete with the event started of this
number or of a higher one.

Arguments of save, besides a directory for the files:
  DIR                 Where to create the files state and ram. If it does not exist, save creates it,
                      but not the directory that contains it. A saved VM that is there already is
                      never overwritten.
  --api PATH          The socket of the VM, which is the argument --api of run or restore
  --terminate         End the VM when the files are complete (optional). This does not happen if
                      somebody has resumed or reset the VM since the save or saves it again, if a
                      signal has come before, or if the host could not write data of the guest to
                      its disks.
  --timeout-seconds N How long the VMM may take to stop the vCPUs and devices, to flush the
                      disks and to record some of their blocks for restore, from 1 to 600 (optional,
                      60 without it). Writing the RAM is not included.
  --instance TEXT     Do nothing if another process has the socket now (optional). status shows
                      the name of the process as Instance.
Without --terminate, the VM stays paused after a success, with its devices, so that its disks can
be copied. save shows a command that then ends the VM, but only if nobody has continued it. Do not
use the saved VM with these disks after the VM has run again. If it has done that
already, there is a warning. If the save fails, the VM is as before.
The files contain all of the memory of the guest, also its keys and passwords. Until they are
complete, their names end with .partial. If save is killed, such files stay, and the VM can be
paused. Delete them only ",
    saved_files::after_later_save!("the same instance in tivisor status", "\n"),
    ".
If there is no such save, and the VM cannot be saved again or does not exist any more, delete them only
",
    saved_files::without_later_save!(),
    ".
They can be the only data of the VM. The next save into this directory tells how to use them.
The first SIGHUP, SIGINT or SIGTERM cancels the save. If the save is faster, the files stay. The next
signal ends the command without waiting, except for the same one within a second.

Arguments of terminate:
  --api PATH          The socket of the VM, which is the argument --api of run or restore
  --instance TEXT     Do nothing if another process has the socket now (optional). status shows
                      the name of the process as Instance.
  --unchanged-since JOB
                      Do nothing if the VM has continued, was reset or has failed since this save
                      (optional, only with --instance). save shows the whole command. Use it after
                      copying the disks of a VM that save has left paused. If the command fails
                      because of this, because the VM does not know the job, because its process
                      is gone or another one has the socket, or with exit code 4, neither the
                      disks nor the copies may fit to the saved VM. They do if the same command
                      succeeds when it is repeated, or has succeeded before and nothing has used
                      the disks since then.
The command does not wait until the process of the VM has ended.

saved show prints the ID of the saved VM in the directory DIR, which is the argument of restore,
when and by which version it was saved, and whether the files state and ram belong together. The time comes from the
clock of the host, so it does not prove which of two saves is newer. Compare the ID with the line
Last saved VM of ownership show before you restore a VM. It does not tell whether a VM has run
since that save, whether the disks fit to it, whether the content of the RAM is undamaged, or
whether this host can restore it.
It uses no disk, no network interface and no ownership record, and changes nothing.
Exit codes: 0 if everything was printed, 1 if the saved VM is not usable or the output cannot be
printed, 2 if the command line is wrong.

Exit codes of run and restore:
  0      The guest turned the power off, also after a signal has asked it to do that, or the
         command terminate ended the VM. A warning tells if a write to a disk still waited then,
         if the result of resume --retry-disks was not known and no saved data have the newest
         state of the VM, or if the guest had reset the disk before the write was repeated
         successfully.
  1      The VM could not start. For restore: this attempt has not run the guest, and has changed
         nothing in the saved data and on the disks. The message tells what to correct, if that
         is possible.
  2      The command line of tivisor is wrong
  3      The VM started, but could not continue, or a thread of a vCPU or the main
         thread had a panic, which is a defect of tivisor
  5      The command terminate ended the VM during a save, or after a save that has failed and
         without a later one that has succeeded, or while a write to a disk still waited
         (--write-errors pause), so the newest state of the guest can be lost
  130    SIGINT ended the VM
  134    tivisor ended itself with SIGABRT, because it could not continue after a panic
  143    SIGTERM ended the VM
  159    The host ended tivisor with SIGSYS, because it has made a forbidden system
         call; this is a defect of tivisor or an attack. If it is a defect, --isolation off
         avoids it until there is a new version.
If restore ends with anything but 1 or 2, also because of SIGKILL, do not restore the same saved data
again: the disks may have changed. This stays so if a later attempt ends with 1. So do not let
anything start restore again automatically, for example Restart=on-failure of systemd or a service
that starts with the host.

Exit codes of the commands for a running VM:
  0  The status or the last event was printed, or the VM does what it was asked for
  1  The request was not sent, the VM refuses it, or the output cannot be printed
  2  The command line of tivisor is wrong
  3  Only resume: it has done what it was asked for, but the VM stays paused, or is paused again,
     because the host could not write to a disk or somebody else has paused it. The message tells
     what to do
  4  The request was sent, but nobody knows its effect: there is no correct reply within 10
     seconds, or 40 for pause and resume, or the connection has ended before the last event,
     or the first command with the same --request-id has not finished, or tivisor has a defect

Exit codes of save:
  0          The files are complete. The VM is paused, or ends with --terminate
  1          There is no saved VM. The message tells the reason and what the VM does
  2          The command line of tivisor is wrong
  3          The files are complete, but this has not ended the VM although there is --terminate
  4          Nobody knows whether the files are complete or needed, so they are not deleted, or
             whether the VM has ended. Also if the files could not get their names, for example
             because another program has changed them. The message tells which
  129, 130, 143
             SIGHUP, SIGINT or SIGTERM has canceled the save, and there is no saved VM

Exit codes of console:
  0          You left it, or the VM has ended
  1          There is no connection or no terminal, or the connection was closed although the VM
             still exists
  2          The command line of tivisor is wrong
  4          The connection was closed, and nobody knows whether the VM still runs
  129, 130, 131, 143
             SIGHUP, SIGINT, SIGQUIT or SIGTERM ended the command
"
);

/// The line of the command `version`.
const VERSION: &str = concat!("tivisor ", env!("CARGO_PKG_VERSION"), "\n");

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

/// A command for a running VM has the same user as the VMM, but not its restrictions, for example those
/// of its service. So a VMM that an attacker controls must not get to the files of the host through this
/// process. `run` and `restore` do the same later, together with their other restrictions.
fn hide_from_the_vmm() {
    if let Err(error) = tivisor::isolation::protect_memory() {
        print_error(&format!(
            "warning: {error}. Until this command ends, other processes of the same user can use its \
             files and its memory"
        ));
    }
}

/// The commands that have a VM themselves.
fn vm_command(name: &OsStr) -> Option<run::Command> {
    match name.to_str() {
        Some("run") => Some(run::Command::Run),
        Some("restore") => Some(run::Command::Restore),
        _ => None,
    }
}

fn main() -> ExitCode {
    signals::ignore_file_size_signal();
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let is_help = |arg: &_| arg == "--help" || arg == "-h";
    let is_version = |arg: &_| arg == "version" || arg == "--version" || arg == "-V";
    let error = match args.as_slice() {
        [cmd] if cmd == "check" => return check(),
        [cmd] if cmd == "help" || is_help(cmd) => return print(USAGE),
        [cmd] if is_version(cmd) => return print(VERSION),
        [cmd, arg]
            if (vm_command(cmd).is_some() || client::Arguments::is_command(cmd))
                && is_help(arg) =>
        {
            return print(USAGE);
        }
        [cmd, rest @ ..] if let Some(command) = vm_command(cmd) => {
            match run::Arguments::parse(command, rest) {
                Ok(arguments) => return run::run(&arguments),
                Err(e) => e,
            }
        }
        [cmd, rest @ ..] if client::Arguments::is_command(cmd) => {
            hide_from_the_vmm();
            match client::Arguments::parse(cmd, rest) {
                Ok(arguments) => return arguments.run(),
                Err(e) => e,
            }
        }
        [cmd, arg] if cmd == ownership_command::NAME && is_help(arg) => return print(USAGE),
        [cmd, rest @ ..] if cmd == ownership_command::NAME => {
            match ownership_command::parse(rest) {
                Ok(command) => {
                    let result = match &command {
                        ownership_command::Command::Create {
                            directory,
                            variables,
                        } => ownership_command::create(directory, variables.clone())
                            .map(|()| ExitCode::SUCCESS),
                        ownership_command::Command::SetVariables {
                            directory,
                            revision,
                            to,
                            discards_saved,
                        } => ownership_command::set_variables(
                            directory,
                            *revision,
                            to.clone(),
                            *discards_saved,
                        )
                        .map(|revision| print(&format!("Revision:       {revision}\n"))),
                        ownership_command::Command::Show(directory) => {
                            hide_from_the_vmm();
                            ownership_command::show(directory).map(|text| print(&text))
                        }
                    };
                    return result.unwrap_or_else(|e| {
                        print_error(&format!("error: {e}"));
                        ExitCode::FAILURE
                    });
                }
                Err(e) => e,
            }
        }
        [cmd, arg] if cmd == saved_command::NAME && is_help(arg) => return print(USAGE),
        [cmd, rest @ ..] if cmd == saved_command::NAME => match saved_command::parse(rest) {
            Ok(directory) => {
                hide_from_the_vmm();
                return match saved_command::show(&directory) {
                    Ok(text) => print(&text),
                    Err(e) => {
                        print_error(&format!("error: {e}"));
                        ExitCode::FAILURE
                    }
                };
            }
            Err(e) => e,
        },
        [] => "a command is missing".into(),
        [cmd, ..] if cmd == "check" || cmd == "help" || is_version(cmd) => {
            format!("{cmd:?} has no arguments")
        }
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
