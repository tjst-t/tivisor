# Management API

The commands on this page need `tivisor` in the `PATH`, see [the README](../README.md#get-tivisor).

The commands for a running VM, such as `tivisor status` and `tivisor pause`, use the socket that `--api PATH` creates. [Saving](save-restore.md#saving-a-vm) and [the console](serial-console.md) have their own pages.

| Command | What it does |
|---|---|
| `tivisor status --api PATH` | Shows what the VM is doing |
| `tivisor events --api PATH` | Shows what happens to it, until it ends |
| `tivisor pause`, `tivisor resume` | Stops the vCPUs, and lets them continue |
| `tivisor power-button` | Asks the guest to turn the power off |
| `tivisor reset` | Restarts the VM at once, without asking the guest |
| `tivisor terminate` | Ends the VM at once, without asking the guest |

## Details

`--api PATH` creates a UNIX socket for programs that manage this VM. So far, it can tell what the VM is doing and what happens to it, pause it, restart it, save it, press its power button, connect to its serial port, and end it. `tivisor status --api PATH` prints the state, and `--json` prints the whole reply for other programs. `varlinkctl call PATH io.github.tjst-t.tivisor.vm0.GetStatus '{}'` does the same. The format is [Varlink](https://varlink.org), and the methods, including those that will follow, are in [the definition](spec/02-management-api/io.github.tjst-t.tivisor.vm0.varlink).

- `tivisor events --api PATH` prints a line for each event from now on, for example a restart or a disk error, until the VM has ended. Its exit code is then 0, whatever the reason was. It is 4 if the connection ends before that, for example because the process was killed. The VM never waits for whoever reads the events, so a slow reader can miss some, and a line says so. If the reader takes nothing for 60 seconds while events wait, the connection is closed, which also gives 4. In rare cases, the exit code of `tivisor run` is 3 although the last event has another result: `tivisor` has then panicked at its very end, and the exit code is right.
- `varlinkctl call --more --timeout=infinity PATH io.github.tjst-t.tivisor.vm0.Subscribe '{}'` prints the same events as JSON. This needs systemd 257 or newer. Older versions of `varlinkctl` do not have `--timeout`, and give up when no event comes for 45 seconds, so they cannot follow a VM for long. **Without the event `ended`, the result of the VM is unknown, whatever the exit code of `varlinkctl` is.**
- Up to 12 connections can follow the events of a VM or use its console at the same time. Another one gets the error `TooManyConnections`, and `tivisor events` then fails with 1. 4 of the 16 connections are always left for short requests, so `tivisor status` and `tivisor terminate` still work. A connection without a request is closed after 5 minutes. If other programs use up those 4 too, SIGINT and SIGTERM still end the VM.
- `tivisor pause`, `resume`, `power-button` and `reset`, each with `--api PATH`, change the VM. While it is paused, the guest does nothing, but its clock goes on. `pause` returns when the guest has stopped, or gives up after 30 seconds, and the VM continues then. `power-button` only asks the guest to turn the power off, and does not wait; a paused guest sees it when it continues. `reset` restarts the VM at once, like the reset button of a computer, so everything is lost that the guest has not flushed to its disks. It prints the number of the next VM (`Boot:`) and does not wait for it: `tivisor events` shows its start. A paused VM is still paused after a reset. `resume` ends with 3 if a disk still keeps the VM paused (see [Disks](running.md#disks)).
- **Do not pause a guest for more than 10 minutes if its programs depend on correct times.** When it continues after a long pause, Linux can return wrong times for a moment, even some that are smaller than before the pause. It then returns to the correct time. If you need a longer pause, [save](save-restore.md#saving-a-vm) the VM at once instead, and [restore](save-restore.md#restoring-a-saved-vm) it with the time of the save. A save at the end of a long pause does not help.
  - `tivisor resume` works after any pause. After more than 10 minutes, `tivisor run` prints a warning on standard error, and `tivisor events` shows it too (`long_stop`). A reset starts a new guest, which has missed nothing.
  - The 10 minutes have a margin, and the shortest pause that causes this is not known. In a test, it happened in 3 of 30 guests after a pause of 1300 seconds, with Linux 6.8.0-31 on 4 vCPUs (clock source `tsc`) and an Intel host with Linux 7.0. Other versions were not tested, and the reason is still being examined.
- **If one of these commands fails with the exit code 4, nobody knows whether the VM has done it.** The message contains `--request-id` and `--instance`. Repeat the command with both, and the VM does it at most once. It remembers up to 56 commands for 10 minutes each, and refuses more until then, so try again some minutes later. `tivisor terminate` always works, and so does `tivisor resume` after a pause by `tivisor`. The message for any other exit code tells whether something has changed: only `the VM has begun with the request, but` means that. `tivisor resume` ends like this, for example, if the VM ends or fails just after it has begun to continue.
- Only the same user and root can connect, and whoever can connect will be able to do everything with the VM. Put the socket into a directory that only this user can enter.
- `--paused` prepares the VM and waits. The guest executes nothing before `tivisor resume --api PATH`, so there is time to pin the threads of the vCPUs to CPUs, for example. `tivisor status` shows the IDs of these threads. `tivisor restore --paused` waits before the restored guest continues, and leaves the saved data as they are until then. Its threads only exist after `tivisor resume`.
- `--failure-timeout SECONDS` keeps a VM that has failed for this time, up to 604800 (7 days). `tivisor reset` starts it again, and `tivisor terminate` ends it. Without this argument, the process ends at once. While it waits, the disks stay locked. SIGINT and SIGTERM end the process at once, so a service manager does not have to wait longer. The exit code is 3 in all these cases. There is no wait if the VM fails before it has started, or if [the process with its UEFI variables](uefi-variables.md#if-the-process-with-the-variables-fails) has failed and cannot be started again.
- `--api-fd N` is instead of `--api PATH`, for a program that starts `tivisor` and creates the socket itself. N is the number of an inherited descriptor, from 3 on, of a UNIX stream socket that listens already. TiVisor does not remove its file. If you use the same socket for the next process too, that can get requests that were meant for the last one. So most requests need the ID of the process then (`instance` in `tivisor status`), and the commands of `tivisor` always send it. The socket must not have the option `SO_PASSCRED`, `SO_PASSSEC` or `SO_PASSPIDFD`, and `SO_PASSRIGHTS` must not be off: with systemd, leave out `PassCredentials=` and similar settings, and `AcceptFileDescriptors=no`. `tivisor` also refuses `--api-fd` if it runs with the user ID 65534 (`nobody`), or the one in `/proc/sys/kernel/overflowuid`: in a user namespace, everybody whom the namespace does not know has this ID, and would be allowed. For the same reason, it refuses `--api-fd` if that file has the value 0, because they would all look like root, or if it cannot be read.
- `--api-user UID` allows one more user, who can then do everything with the VM, also read the memory of the guest. It does not change the permissions of the file of `--api PATH`, so in practice it is for `--api-fd`. There, let only the users in question reach the socket, with the permissions of its file or directory: all others are refused, but can delay the requests.
- **To wait until the VM can be managed, do not look for the file of the socket.** It exists a moment before the process accepts connections, and it can be left from a process that was killed. Repeat `tivisor status` instead, until its exit code is 0. Stop when the process of the VM has ended, and after some time in any case: the exit code is also 1 if the path is wrong, or if you may not connect, and that does not change by waiting. For example, this waits for at least 30 seconds before it gives up:

  ```sh
  tivisor run … --api /run/vm1/api &
  tries=0
  until tivisor status --api /run/vm1/api >/dev/null 2>&1; do
      kill -0 $! 2>/dev/null || { echo "the VM has ended" >&2; exit 1; }
      tries=$((tries + 1))
      [ $tries -lt 300 ] || { tivisor status --api /run/vm1/api; exit 1; }
      sleep 0.1
  done
  ```

  The VM can still be in preparation then, and `tivisor status` shows that. Other programs try again in the same way when `connect` fails with `ENOENT` or `ECONNREFUSED`. With `--api-fd`, this is not necessary, because the socket accepts connections before `tivisor` starts.
- There must be nothing at the path. The socket is removed when the process ends, but not if it is killed or aborts, or if the host does not support Landlock. Remove it then, after making sure that the process has ended.
- Put the socket into a local file system, for example below `/run`. If a file system does not respond, for example that of a server in the network, the process can wait for it at its start, and at its end for the removal of the socket. No signal except for SIGKILL ends it then.
- Use a directory that contains nothing else. If a guest takes over the process, it can remove the other files in this directory and below.
