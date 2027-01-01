//! The help of all commands.
//!
//! This is the only place with this text: `tivisor help` lists the commands of [`COMMANDS`], and
//! `tivisor COMMAND --help` shows one of them. What several commands have in common is a constant, and
//! each of them shows it. A line has at most 100 characters. A name such as @LONG_STOP@ is a value of
//! [`limits`].
//!
//! `help.txt` has all of it as users see it, and a test compares both.

use std::ffi::{OsStr, OsString};
use std::fmt::Write;

use tivisor::api::client::SAVE_TIMEOUT;
use tivisor::clock::LONG_STOP;
use tivisor::smbios::SerialNumber;
use tivisor::virtio::{DiskOptions, MOST_IO_THREADS};

use crate::run::{MAX_FAILURE_TIMEOUT, MAX_SHUTDOWN_TIMEOUT, SHUTDOWN_TIMEOUT};
use crate::saved_files::{after_later_save, without_later_save};

/// One command.
struct Command {
    /// One word, or two if the command is one of a group.
    name: &'static str,
    /// What follows the name.
    arguments: &'static str,
    /// For the list of all commands, and the first sentence of the help. It has no full stop.
    summary: &'static str,
    /// Everything else, one after the other.
    details: &'static [&'static str],
}

/// What a user has asked for.
#[derive(Clone, Copy)]
pub enum Topic {
    /// The list of all commands.
    All,
    /// The commands whose name begins with this word.
    Group(&'static str),
    Command(&'static str),
}

/// Every command for a running VM has this.
const API: &str =
    "  --api PATH          The socket of the VM, which is the argument --api of run or restore
";

/// For the commands that do not show the name of the process themselves.
const INSTANCE: &str = "  --instance TEXT     Do nothing if another process has the socket now (optional). status shows
                      the name of the process as Instance.
";

/// For the commands that can be repeated.
const REPEAT: &str = "  --request-id TEXT   Repeat a command that had no reply (optional). If the VM has done it already,
                      it only sends the same reply again. The error shows the value. Always
                      use it with --instance.
  --instance TEXT     Do nothing if another process has the socket now (optional). The error shows
                      this value too.
";

/// The same commands.
const REMEMBERED: &str = "\
The VM remembers up to 56 of these commands for 10 minutes each, and refuses more until then. 8 more
places are only for resume, so this never refuses resume after a pause by tivisor.
";

/// For `pause` and `resume`.
const WAIT: &str = "\
pause and resume wait up to 30 seconds for the vCPUs. If that is too short, the VM is as before.
";

/// For the commands after which a VM can be paused.
const PAUSED: &str = "\
The devices of a paused VM go on, and so do its clocks. It stays paused after a reset.
";

/// For the commands for a running VM.
const EXIT_CODES: &str = "\n\
Exit codes:
  0  The status or the last event was printed, or the VM does what it was asked for
  1  The request was not sent, the VM refuses it, or the output cannot be printed
  2  The command line of tivisor is wrong
";

/// The last one of them.
const EXIT_CODE_UNKNOWN: &str =
    "  4  The request was sent, but nobody knows its effect: there is no correct reply within 10
     seconds, or 40 for pause and resume, or the connection has ended before the last event,
     or the first command with the same --request-id has not finished, or tivisor has a defect
";

/// For the commands after which a saved VM can be too old.
const OLD_SAVE: &str = "\
Once the VM has run again after a save, the files of that save do not fit to its disks any more. Do
not use them together: that can destroy the file systems of the guest.
";

/// For the commands with a directory for the ownership record, in the entry of that argument. The same
/// as [`crate::ownership_command::MISSING`].
const RECORD: &str =
    "                      Never create it again only because it is not found: it may be on a file
                      system that is not mounted, or on another host. With another record, TiVisor
                      cannot notice that the VM runs on another host, and two VMs with the same
                      disks destroy them. \"If the record is not found\" in docs/save-restore.md
                      tells more.
                      Put nothing else in DIR: the process can change and delete everything below
                      it, also after a guest has taken it over.
";

/// For `run` and `restore`.
const STREAMS: &str = "\
Only the standard streams stay open of what the process inherits, and --api-fd, and fd=N, and what a
FILE names as /dev/fd/N or /proc/self/fd/N, as shells do for <(command).
";

/// For `run` and `restore`.
const SIGNALS: &str = "\
The serial port of the guest goes to the standard output. Messages of TiVisor go to
the standard error, and each line begins with the name of the program.

SIGINT and SIGTERM end the VM. If the guest can write to a disk, the first signal presses
its power button and waits up to @SHUTDOWN_TIMEOUT@ seconds, or as --shutdown-timeout says. What the guest has not
written to its disks after that is lost. The next signal ends the VM at once, except for the same
one within a second. A VM that is paused or has failed ends at once, because its guest cannot react.
If a write to a disk still waited when the VM ended (--write-errors pause), a warning says that data
can be lost, whatever the reason for the end was. It also comes if the disk was trying such a write
again and the result was not known yet, or if the guest had reset the disk before the write was
repeated successfully.
After the first signal, such a write does not pause the VM any more. If the guest needs this disk to
turn its power off, the VM only ends after this time.
The command terminate also ends the VM, but at once and without the power button.
";

/// For `run` and `restore`.
const VM_EXIT_CODES: &str = "\n\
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
";

/// In the order of the list.
const COMMANDS: &[Command] = &[
    Command {
        name: "run",
        arguments: "(--kernel FILE | --firmware FILE) --cpus N --memory-mib N [ARGUMENT...]",
        summary: "Run a VM until its power is off",
        details: &[
            "\n\
Arguments:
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
  --variables-with [renew-fd=M,]fd=N|socket=PATH
                      Experimental: keep the UEFI variables of the VM (optional). Another
                      process, tivisor-variables serve, has them, and this is the connection to
                      it: a connected socket that TiVisor inherits as the descriptor N, or the
                      path of the socket of that process. Needs --firmware with the image that
                      scripts/build-firmware.sh variables builds, its file with the information,
                      --ownership, and a host with Landlock. There is no way yet to set the keys
                      for Secure Boot. renew-fd=M, before fd=N, is the connection to
                      tivisor-variables keep, which then starts the process: if that fails, the
                      command reset gets another one. Without --failure-timeout, the VM ends then
                      before anybody can reset it. tivisor-launch passes both descriptors.
  --cpus N            Number of vCPUs, from 1 to 255
  --memory-mib N      RAM in MiB
  --memory-allocation on-demand|prepared|hugetlb-2m|hugetlb-1g
                      How the RAM is allocated (optional). on-demand, the default, only
                      uses what the guest needs, and 2 MiB pages if the settings
                      shmem_enabled and hugepages-2048kB/shmem_enabled of the host allow
                      them. prepared allocates all RAM at once and combines it to 2 MiB
                      pages, which works unless the settings forbid it. Every start and
                      restart takes longer then.
                      hugetlb-2m and hugetlb-1g use pages of 2 MiB or 1 GiB that the
                      administrator of the host has reserved (hugetlb). The RAM has to be a
                      multiple of that. If there are not enough, the VM does not start, or ends
                      with an error when it restarts.
  --uuid UUID         UUID of the system, which programs in the guest can read (optional).
                      Without it, the guest is told that there is none. It should never
                      change for a VM, and TiVisor does not store it.
  --system-serial-number TEXT
                      Serial number of the system, which programs in the guest can read
                      (optional). Up to @MAX_SERIAL_NUMBER@ printable ASCII characters, without spaces at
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
                                      from @MIN_IO_THREADS@, the default, to @MAX_IO_THREADS@. All disks of the VM can have @MOST_IO_THREADS@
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
                      @MAX_FAILURE_TIMEOUT@ (optional, only with --api or --api-fd). Without it, the process ends
                      at once. The exit code is the one of a failure in every case, unless a reset
                      helps. A signal ends the wait. If the VM cannot start at all, the process does
                      not wait.
  --shutdown-timeout SECONDS
                      How long the guest can take to turn its power off after SIGINT or SIGTERM,
                      from 1 to @MAX_SHUTDOWN_TIMEOUT@ (optional, @SHUTDOWN_TIMEOUT@ without it). It only matters if the guest can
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
",
            RECORD,
            "                      Only what uses this argument is protected, so give it to every run and
                      restore of the VM. The host must support Landlock.
  --ownership-claim continues|rolled-back|unknown|discards-saved
                      What you know about the disks. It is necessary with --ownership.
                      continues: they are as they were when the VM has ended the last time.
                      rolled-back: you have set them back to an earlier moment, for example with a
                      snapshot. unknown: you do not know that, or somebody else has restored them.
                      The last two give the VM a new VM Generation ID. If the VM was saved
                      when it ended last, use restore. run refuses then, except with rolled-back,
                      which gives up the memory of the guest and this saved VM for ever.
                      discards-saved, only with --variables-with, does the same as rolled-back, but
                      refuses UEFI variables that are older than those of the record.

",
            STREAMS,
            "\n",
            SIGNALS,
            VM_EXIT_CODES,
        ],
    },
    Command {
        name: "restore",
        arguments: "DIR|--saved-with ram-fd=M,state-fd=N [ARGUMENT...]",
        summary: "Continue a VM that was saved, until its power is off",
        details: &[
            "\n\
Arguments. For \"as for run\", see tivisor run --help:
  DIR                 The saved VM: a directory with the files state and ram. Do not change them
                      before the VM runs. After that, the VM does not need them any more.
  --saved-with ram-fd=M,state-fd=N
                      Instead of DIR: these descriptors, from 3 on, are the open files ram and
                      state. They have to be open only for reading. The user of TiVisor needs no
                      access to the files then.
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
                      has available (MemAvailable, or the free pages for hugetlb-2m and
                      hugetlb-1g). This finds damaged files and mistakes early. It does not promise
                      that the memory is enough: a container, for example, can have a lower limit,
                      which this does not see.
  --time saved|real   saved, the default, continues the clocks of the guest where they were. The
                      guest has to correct its time then, for example with NTP. real advances them
                      by the time since the save, so the clocks of both hosts have to be right.
  --max-stopped-seconds N
                      Only with --time real: the longest time that the guest may miss (optional,
                      @LONG_STOP@ without it). The time that it was already stopped before the save counts
                      too. With more than @LONG_STOP@, programs in the guest can read wrong times for a
                      moment, even smaller ones than before.
  --generation-id new|keep
                      new, the default, gives the VM a new VM Generation ID. Linux then creates new
                      random seeds, but only with the driver vmgenid, which some images do not have.
                      keep is only right if no other VM continues from the same saved data, now or
                      later.
  --ownership DIR, --ownership-claim continues|rolled-back
                      As for run. With continues, restore refuses a saved VM that does not have the
                      last state of the VM, because the memory of the guest does not fit to disks
                      that it has changed since. Set the disks back to the moment of the save before
                      you use rolled-back. TiVisor cannot check whether you did that, and with other
                      disks, the file systems of the guest can be destroyed.
                      ownership create creates the record.
",
            RECORD,
            "  --variables-with [renew-fd=M,]fd=N|socket=PATH
                      Experimental, and only for a VM that was started with it, which cannot be
                      restored without it. As for run, but tivisor-variables serve has to be started
                      with --for-restore, and no image is necessary. With rolled-back, the VM gets
                      the UEFI variables of the save, and changes of the keys after it are lost.
The number of vCPUs, the RAM, the firmware, the UUID and the serial number come from the saved VM.
Everything else is as for run, see tivisor run --help.
Only one VM may continue from the same saved data, unless each has its own copy of the disks and
another address in the network. --ownership helps with that. The files contain all of the memory of
the guest, also its keys and passwords, so nobody else should be able to read them.

",
            STREAMS,
            "\n",
            SIGNALS,
            VM_EXIT_CODES,
            "\
If restore ends with anything but 1 or 2, also because of SIGKILL, do not restore the same saved
data again: the disks may have changed. This stays so if a later attempt ends with 1. So do not let
anything start restore again automatically, for example Restart=on-failure of systemd or a service
that starts with the host.
",
        ],
    },
    Command {
        name: "status",
        arguments: "--api PATH [--json]",
        summary: "Show what a running VM is doing",
        details: &[
            "\n\
Arguments:
",
            API,
            "  --json              Print the whole reply as JSON, for other programs (optional)
",
            EXIT_CODES,
            EXIT_CODE_UNKNOWN,
        ],
    },
    Command {
        name: "events",
        arguments: "--api PATH",
        summary: "Show what happens to a running VM, until it ends",
        details: &[
            "\n\
Arguments:
",
            API,
            "\
There is one line for each event from now on. The last one tells how the VM has ended.
",
            EXIT_CODES,
            EXIT_CODE_UNKNOWN,
        ],
    },
    Command {
        name: "console",
        arguments: "--api PATH [--take-over] [--instance TEXT]",
        summary: "Use the serial port of a running VM from this terminal",
        details: &[
            "\n\
Arguments:
",
            API,
            "  --take-over         Close the connection of another client, which is otherwise an error
                      (optional)
",
            INSTANCE,
            "\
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

Exit codes:
  0          You left it, or the VM has ended
  1          There is no connection or no terminal, or the connection was closed although the VM
             still exists
  2          The command line of tivisor is wrong
  4          The connection was closed, and nobody knows whether the VM still runs
  129, 130, 131, 143
             SIGHUP, SIGINT, SIGQUIT or SIGTERM ended the command
",
        ],
    },
    Command {
        name: "pause",
        arguments: "--api PATH [--instance TEXT [--request-id TEXT]]",
        summary: "Stop the vCPUs of a running VM",
        details: &[
            "\n\
Arguments:
",
            API,
            REPEAT,
            REMEMBERED,
            WAIT,
            PAUSED,
            EXIT_CODES,
            EXIT_CODE_UNKNOWN,
        ],
    },
    Command {
        name: "resume",
        arguments: "--api PATH [--retry-disks] [--instance TEXT [--request-id TEXT]]",
        summary: "Let the vCPUs of a paused VM continue",
        details: &[
            "\n\
Arguments:
",
            API,
            REPEAT,
            "  --retry-disks       Let the disks try the writes again that have failed, after the VM was paused
                      because of them (--write-errors pause). It continues if nobody else has paused
                      it. Without this argument, resume only ends the pause of the command pause or
                      save, and the VM stays paused if a disk needs it.
",
            REMEMBERED,
            WAIT,
            PAUSED,
            OLD_SAVE,
            EXIT_CODES,
            "  3  It has done what it was asked for, but the VM stays paused, or is paused again,
     because the host could not write to a disk or somebody else has paused it. The message tells
     what to do
",
            EXIT_CODE_UNKNOWN,
        ],
    },
    Command {
        name: "power-button",
        arguments: "--api PATH [--instance TEXT [--request-id TEXT]]",
        summary: "Press the power button of a running VM",
        details: &[
            "\n\
Arguments:
",
            API,
            REPEAT,
            REMEMBERED,
            EXIT_CODES,
            EXIT_CODE_UNKNOWN,
        ],
    },
    Command {
        name: "reset",
        arguments: "--api PATH [--instance TEXT [--request-id TEXT]]",
        summary: "Restart a running VM at once, without asking its guest",
        details: &[
            "\n\
Arguments:
",
            API,
            REPEAT,
            REMEMBERED,
            PAUSED,
            "\
reset shows the number of the next VM as Boot. The reset is complete with the event started of this
number or of a higher one.
",
            OLD_SAVE,
            EXIT_CODES,
            EXIT_CODE_UNKNOWN,
        ],
    },
    Command {
        name: "save",
        arguments: "DIR --api PATH [--terminate] [--timeout-seconds N] [--instance TEXT]",
        summary: "Save a running VM to files, for restore",
        details: &[
            "\n\
Arguments:
  DIR                 Where to create the files state and ram. If it does not exist, save creates
                      it, but not the directory that contains it. A saved VM that is there already
                      is never overwritten.
",
            API,
            "  --terminate         End the VM when the files are complete (optional). This does not happen if
                      somebody has resumed or reset the VM since the save or saves it again, if a
                      signal has come before, or if the host could not write data of the guest to
                      its disks.
  --timeout-seconds N How long the VMM may take to stop the vCPUs and devices, to flush the
                      disks and to record some of their blocks for restore, from 1 to 600 (optional,
                      @SAVE_TIMEOUT@ without it). Writing the RAM is not included.
",
            INSTANCE,
            "\
Without --terminate, the VM stays paused after a success, with its devices, so that its disks can
be copied. save shows a command that then ends the VM, but only if nobody has continued it.
",
            OLD_SAVE,
            "\
If the VM has run again already, there is a warning. If the save fails, the VM is as before.
The files contain all of the memory of the guest, also its keys and passwords. Until they are
complete, their names end with .partial. If save is killed, such files stay, and the VM can be
paused. Delete them only ",
            after_later_save!("the same instance in tivisor status", "\n"),
            "\
.
If there is no such save, and the VM cannot be saved again or does not exist any more, delete them
only ",
            without_later_save!("\n"),
            "\
.
They can be the only data of the VM. The next save into this directory tells how to use them.
The first SIGHUP, SIGINT or SIGTERM cancels the save. If the save is faster, the files stay. The
next signal ends the command without waiting, except for the same one within a second.

Exit codes:
  0          The files are complete. The VM is paused, or ends with --terminate
  1          There is no saved VM. The message tells the reason and what the VM does
  2          The command line of tivisor is wrong
  3          The files are complete, but this has not ended the VM although there is --terminate
  4          Nobody knows whether the files are complete or needed, so they are not deleted, or
             whether the VM has ended. Also if the files could not get their names, for example
             because another program has changed them. The message tells which
  129, 130, 143
             SIGHUP, SIGINT or SIGTERM has canceled the save, and there is no saved VM
",
        ],
    },
    Command {
        name: "terminate",
        arguments: "--api PATH [--instance TEXT [--unchanged-since JOB]]",
        summary: "End a running VM at once, like a power cut",
        details: &[
            "\n\
Arguments:
",
            API,
            INSTANCE,
            "  --unchanged-since JOB
                      Do nothing if the VM has continued, was reset or has failed since this save
                      (optional, only with --instance). save shows the whole command. Use it after
                      copying the disks of a VM that save has left paused. If the command fails
                      because of this, because the VM does not know the job, because its process
                      is gone or another one has the socket, or with exit code 4, neither the
                      disks nor the copies may fit to the saved VM. They do if the same command
                      succeeds when it is repeated, or has succeeded before and nothing has used
                      the disks since then.
The command does not wait until the process of the VM has ended.
",
            EXIT_CODES,
            EXIT_CODE_UNKNOWN,
        ],
    },
    Command {
        name: "ownership create",
        arguments: "DIR [--variables GENERATION]",
        summary: "\
Create the ownership record of a VM, for the argument --ownership of run
and restore: once for each VM, while it is stopped, not saved, and cannot
run on another host",
        details: &[
            "\n\
Arguments:
  DIR                 The directory for the record, which this creates. It must not exist yet. Then
                      give it to every run and restore of the VM as --ownership DIR.
",
            RECORD,
            "  --variables GENERATION
                      Experimental: the record is for a VM with --variables-with. tivisor-variables
                      create prints the generation.

Exit codes: 0 after a success, 1 after an error, also if the output cannot be printed, 2 if the
command line is wrong.
",
        ],
    },
    Command {
        name: "ownership show",
        arguments: "DIR",
        summary: "\
Show what the record says: whether the VM was stopped, and which saved VM
continues it",
        details: &[
            "\n\
Exit codes: 0 after a success, 1 after an error, also if the output cannot be printed, 2 if the
command line is wrong.
",
        ],
    },
    Command {
        name: "ownership set-variables",
        arguments: "DIR --revision REVISION --to GENERATION [--discard-saved]",
        summary: "\
Experimental, for a VM with --variables-with: choose which UEFI variables
the next start uses, after they were changed while the VM was stopped, or
its store was created again",
        details: &[
            "\
The record has to be the one that show has printed with this revision. --discard-saved gives up the
saved VM that the record has.

Exit codes: 0 after a success, 1 after an error, also if the output cannot be printed, 2 if the
command line is wrong.
",
        ],
    },
    Command {
        name: "saved show",
        arguments: "DIR",
        summary: "Show the ID of a saved VM, without restoring it",
        details: &[
            "\
This prints the ID of the saved VM in the directory DIR, which is the argument of restore, when and
by which version it was saved, and whether the files state and ram belong together. The time comes
from the clock of the host, so it does not prove which of two saves is newer. Compare the ID with
the line Last saved VM of ownership show before you restore a VM. It does not tell whether a VM has
run since that save, whether the disks fit to it, whether the content of the RAM is undamaged, or
whether this host can restore it.
It uses no disk, no network interface and no ownership record, and changes nothing.

Exit codes: 0 if everything was printed, 1 if the saved VM is not usable or the output cannot be
printed, 2 if the command line is wrong.
",
        ],
    },
    Command {
        name: "check",
        arguments: "",
        summary: "\
List the required host features and whether each one is available, and
the CPU features that guests do not see",
        details: &[
            "\n\
Exit codes: 0 if TiVisor can run on this host, 1 if not, or if the output cannot be printed, 2 if
the command line is wrong.
",
        ],
    },
    Command {
        name: "help",
        arguments: "[COMMAND]",
        summary: "Show the list of the commands, or the help of one, like COMMAND --help",
        details: &[],
    },
    Command {
        name: "version",
        arguments: "",
        summary: "Show the version of TiVisor, also as --version",
        details: &[],
    },
];

/// Whether an argument asks for the help. Only the first one after the command does: later, it can be
/// the value of another argument, or a name.
pub fn is_wanted(argument: &OsStr) -> bool {
    argument == "--help" || argument == "-h"
}

impl Topic {
    /// What the first words are about, and how many they are.
    fn find(words: &[OsString]) -> Option<(Self, usize)> {
        let (first, rest) = words.split_first()?;
        for command in COMMANDS {
            match command.name.split_once(' ') {
                None if first == command.name => return Some((Self::Command(command.name), 1)),
                Some((group, name))
                    if first == group && rest.first().is_some_and(|word| word == name) =>
                {
                    return Some((Self::Command(command.name), 2));
                }
                _ => {}
            }
        }
        let mut groups = COMMANDS.iter().filter_map(|c| c.name.split_once(' '));
        let (group, _) = groups.find(|(group, _)| first == group)?;
        Some((Self::Group(group), 1))
    }

    /// The topic of a command line that asks for help. The error is a message for the user.
    pub fn wanted(arguments: &[OsString]) -> Option<Result<Self, String>> {
        let (first, rest) = arguments.split_first()?;
        if is_wanted(first) {
            return Some(Ok(Self::All));
        }
        if first == "help" && !rest.first().is_some_and(|word| is_wanted(word)) {
            return Some(match Self::find(rest) {
                _ if rest.is_empty() => Ok(Self::All),
                Some((topic, words)) if words == rest.len() => Ok(topic),
                _ => Err(format!("there is no help for {rest:?}")),
            });
        }
        let (topic, words) = Self::find(arguments)?;
        is_wanted(arguments.get(words)?).then_some(Ok(topic))
    }

    /// For the user of a wrong command line: the command that shows the right one.
    pub fn advice(arguments: &[OsString]) -> String {
        match Self::find(arguments) {
            Some((Self::Command(name) | Self::Group(name), _)) => {
                format!("try 'tivisor {name} --help'")
            }
            _ => "try 'tivisor help'".into(),
        }
    }

    pub fn text(self) -> String {
        match self {
            Self::All => format!(
                "Usage: tivisor COMMAND\n\nCommands:\n{}\n\
                 tivisor COMMAND --help shows the arguments and the exit codes of a command.\n",
                list(|_| true)
            ),
            Self::Group(group) => format!(
                "Usage: tivisor {group} COMMAND\n\nCommands:\n{}\n\
                 tivisor {group} COMMAND --help shows the arguments of a command.\n",
                list(|name| name
                    .split_once(' ')
                    .is_some_and(|(first, _)| first == group))
            ),
            Self::Command(name) => {
                let command = COMMANDS.iter().find(|command| command.name == name);
                command.map_or(String::new(), Command::help)
            }
        }
    }
}

impl Command {
    fn help(&self) -> String {
        let usage = format!("Usage: tivisor {} {}", self.name, self.arguments);
        let details = self.details.concat();
        let text = format!("{}\n\n{}.\n{details}", usage.trim_end(), self.summary);
        let replaced = |text: String, (name, value): (&str, u64)| {
            text.replace(&format!("@{name}@"), &value.to_string())
        };
        limits().into_iter().fold(text, replaced)
    }
}

/// The values that the text has by name, so that both cannot become different.
fn limits() -> [(&'static str, u64); 9] {
    [
        ("SHUTDOWN_TIMEOUT", SHUTDOWN_TIMEOUT.as_secs()),
        ("MAX_SHUTDOWN_TIMEOUT", MAX_SHUTDOWN_TIMEOUT.as_secs()),
        ("MAX_FAILURE_TIMEOUT", MAX_FAILURE_TIMEOUT.as_secs()),
        ("LONG_STOP", LONG_STOP.as_secs()),
        ("SAVE_TIMEOUT", SAVE_TIMEOUT.as_secs()),
        ("MIN_IO_THREADS", *DiskOptions::IO_THREADS.start() as u64),
        ("MAX_IO_THREADS", *DiskOptions::IO_THREADS.end() as u64),
        ("MOST_IO_THREADS", MOST_IO_THREADS as u64),
        ("MAX_SERIAL_NUMBER", SerialNumber::MAX_LEN as u64),
    ]
}

/// One entry for each command whose name is wanted.
fn list(is_wanted: impl Fn(&str) -> bool) -> String {
    let mut text = String::new();
    for command in COMMANDS.iter().filter(|command| is_wanted(command.name)) {
        let mut name = command.name;
        for line in command.summary.lines() {
            // Writing to a string cannot fail.
            let _ = writeln!(text, "  {name:<25}{line}");
            name = "";
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{client, ownership_command, run, saved_command};
    use std::collections::BTreeSet;

    fn words(text: &str) -> Vec<OsString> {
        text.split_whitespace().map(OsString::from).collect()
    }

    #[test]
    fn every_text_fits_on_a_terminal() {
        let names = COMMANDS.iter().map(|command| Topic::Command(command.name));
        let others = [Topic::All, Topic::Group("ownership"), Topic::Group("saved")];
        for text in names.chain(others).map(Topic::text) {
            assert!(text.starts_with("Usage: tivisor "), "{text}");
            assert!(text.ends_with('\n') && !text.ends_with("\n\n"), "{text}");
            assert!(!text.contains("\n\n\n"), "{text}");
            for line in text.lines() {
                assert!(line.len() <= 100 && line.is_ascii(), "{line}");
                assert_eq!(line.trim_end(), line);
            }
        }
        let all = Topic::All.text();
        assert!(all.lines().count() <= 40, "{all}");
        for command in COMMANDS {
            assert_eq!(all.matches(&format!("\n  {} ", command.name)).count(), 1);
        }
    }

    /// Whether the command knows this argument. Another error comes later.
    fn is_known(command: &str, argument: &str) -> bool {
        [argument.to_owned(), format!("{argument}=1")]
            .iter()
            .any(|argument| {
                let argument = [OsString::from(argument)];
                let result = match command.split_once(' ') {
                    None => match crate::vm_command(command.as_ref()) {
                        Some(command) => run::Arguments::parse(command, &argument).map(drop),
                        None => client::Arguments::parse(command.as_ref(), &argument).map(drop),
                    },
                    Some((ownership_command::NAME, name)) => {
                        let arguments = [&[name.into()], &argument[..]].concat();
                        ownership_command::parse(&arguments).map(drop)
                    }
                    Some((_, name)) => {
                        let arguments = [&[name.into()], &argument[..]].concat();
                        saved_command::parse(&arguments).map(drop)
                    }
                };
                let error = result.unwrap_err();
                let is_refused = |text: &str| error.contains(text);
                !(is_refused("unknown argument")
                    || is_refused("restore has no")
                    || is_refused("is only for the command restore"))
            })
    }

    /// All arguments in the sources and in the help.
    fn all_arguments() -> BTreeSet<String> {
        let sources = [
            include_str!("run.rs"),
            include_str!("run/variables.rs"),
            include_str!("client.rs"),
            include_str!("disk_file.rs"),
            include_str!("ownership_command.rs"),
            include_str!("saved_command.rs"),
            include_str!("saved_files.rs"),
        ];
        let help = COMMANDS.iter().map(Command::help);
        let texts = sources.into_iter().map(str::to_owned).chain(help);
        let mut arguments = BTreeSet::new();
        for text in texts {
            for part in text.split([' ', '"', '\n', '`', '[', '(']) {
                let end = part.find(|c: char| !c.is_ascii_lowercase() && c != '-');
                let name = &part[..end.unwrap_or(part.len())];
                if name.len() > 2 && name.starts_with("--") {
                    arguments.insert(name.to_owned());
                }
            }
        }
        arguments
    }

    #[test]
    fn the_help_has_the_arguments_that_the_command_knows() {
        let arguments = all_arguments();
        for name in [
            "--kernel",
            "--variables-with",
            "--read-only-disk",
            "--retry-disks",
            "--to",
        ] {
            assert!(arguments.contains(name), "{name}: {arguments:?}");
        }
        for command in COMMANDS {
            if ["check", "help", "version"].contains(&command.name) {
                continue;
            }
            let help = command.help();
            // Those that begin an entry, and the first line.
            let entries = help.lines().enumerate();
            let entries = entries.filter(|(i, line)| *i == 0 || line.starts_with("  --"));
            let entries: Vec<_> = entries
                .flat_map(|(_, line)| line.split([' ', ',', '[', '(', '|']))
                .collect();
            for argument in arguments.iter().filter(|name| *name != "--help") {
                let is_there = entries.contains(&argument.as_str())
                    || (command.name.starts_with("ownership") && help.contains(argument));
                let is_known = is_known(command.name, argument);
                assert!(is_there || !is_known, "{}: no {argument}", command.name);
                // The text of an entry can also be about an argument of another command.
                let begins = help.contains(&format!("\n  {argument} "));
                assert!(is_known || !begins, "{} has {argument}", command.name);
            }
        }
    }

    /// A warning that disappears or changes its meaning is a mistake that users pay for. After a change,
    /// read all of `help.txt` again.
    #[test]
    fn the_help_is_this() {
        let groups = ["ownership", "saved"].map(|name| (name, Topic::Group(name)));
        let commands = COMMANDS.iter().map(|c| (c.name, Topic::Command(c.name)));
        let topics = [("", Topic::All)].into_iter().chain(groups).chain(commands);
        let found: Vec<_> = topics
            .map(|(name, topic)| format!("{}\n{}", format!("## {name}").trim_end(), topic.text()))
            .collect();
        let expected: Vec<_> = include_str!("help.txt").split("\n\n\n").collect();
        for (found, expected) in found.iter().zip(&expected) {
            assert_eq!(found.trim_end(), expected.trim_end());
        }
        assert_eq!(found.len(), expected.len());
    }

    #[test]
    fn dangerous_commands_say_so_in_the_list() {
        let all = Topic::All.text();
        let all = all.split_whitespace().collect::<Vec<_>>().join(" ");
        for text in [
            "End a running VM at once, like a power cut",
            "Restart a running VM at once, without asking its guest",
            "once for each VM, while it is stopped, not saved, and cannot run on another host",
        ] {
            assert!(all.contains(text), "{text}");
        }
    }

    #[test]
    fn only_the_first_argument_asks_for_help() {
        for (line, expected) in [
            ("--help", Some("COMMAND")),
            ("help", Some("COMMAND")),
            ("-h", Some("COMMAND")),
            ("run -h", Some("run")),
            ("run --help --kernel k", Some("run")),
            ("ownership --help", Some("ownership COMMAND")),
            ("ownership show --help", Some("ownership show")),
            ("help ownership show", Some("ownership show")),
            ("help help", Some("help")),
            ("help --help", Some("help")),
            ("version --help", Some("version")),
            ("run --cmdline --help", None),
            ("save saved --help", None),
            ("ownership other --help", None),
            ("other --help", None),
            ("run", None),
            ("", None),
        ] {
            let topic = Topic::wanted(&words(line)).map(Result::unwrap);
            let text = topic.map(Topic::text);
            let usage = expected.map(|name| format!("Usage: tivisor {name}"));
            match (text, usage) {
                (Some(text), Some(usage)) => assert!(text.starts_with(&usage), "{line}: {text}"),
                (None, None) => {}
                (text, usage) => panic!("{line}: {text:?}, {usage:?}"),
            }
        }
        for line in ["help other", "help run --kernel", "help saved other"] {
            assert!(Topic::wanted(&words(line)).unwrap().is_err(), "{line}");
        }
    }
}
