# UEFI variables

**This is experimental.** Without the argument `--variables-with`, a VM does not keep its UEFI variables: each start begins with those of the firmware image. With it, another process, `tivisor-variables`, keeps them in a directory, the *store* of the VM. What is missing:

- **There is no Secure Boot.** No command can set its keys yet, and the guest cannot enroll any.
- `tivisor-variables` is not in the archive of a release. Build it from the source.
- Only Linux guests were tested.

## Start a VM that keeps its variables

With systemd, [the examples](systemd.md#a-vm-that-keeps-its-uefi-variables) do all of this for you. This section is for a VM that you start yourself.

Both programs have to come from the same version of the source. Build them and the image of the firmware, which is another one than for other VMs:

```sh
cargo build --release
scripts/build-firmware.sh variables      # writes .tmp/firmware/OVMF-variables.fd and .info
```

Create the store and the ownership record, once for each VM. The store has to be a directory that only its user can access:

```sh
mkdir -m 0700 store
generation=$(tivisor-variables create store --template none)
tivisor ownership create record --variables "$generation"
```

`tivisor-variables create` writes the name of the first generation to its standard output. The store cannot be used without it, so `create` refuses to make a store if the output is closed or is `/dev/null`.

For each start, first start the process with the variables. It waits for the VM, serves only this one, and ends with it:

```sh
tivisor-variables serve store --socket variables.sock --peer-user "$(id -u)" &
tivisor run \
    --firmware .tmp/firmware/OVMF-variables.fd \
    --variables-with socket=variables.sock \
    --ownership record --ownership-claim continues \
    --disk disk.raw --cpus 2 --memory-mib 2048
```

- **Use two users for a VM that you do not trust:** one for `tivisor`, and another one for `tivisor-variables` and the store. `--peer-user` is the number of the first one. With the same user, as above, TiVisor warns: a guest that has taken over `tivisor` can then also change the store. [`tivisor-launch`](launcher.md#uefi-variables) starts both with their users, and connects them without a socket in the file system.
- `tivisor` waits up to 5 seconds for the socket. If `tivisor-variables` was killed, it leaves the file of the socket, and the next `serve` refuses to start. Remove the file then.
- A program that starts both can also connect them itself: `--fd N` of `tivisor-variables` and `--variables-with fd=N` are the two ends of one socket pair (`SOCK_SEQPACKET`). `tivisor-variables` then warns if its own user has made the socket pair. It cannot find out who uses the other end: the warning also appears if `tivisor` has another user, and it is missing if, for example, root has made the pair and both programs have the same user.
- **If `tivisor-variables` ends or does not answer while the VM runs, the VM ends at once**, as after a power cut, with the exit code 3. A reset is not possible. Start both again. A change of a variable that the guest was told to be stored is still there. With `tivisor-variables keep`, a reset can help: see [If the process with the variables fails](#if-the-process-with-the-variables-fails).
- Every change is written to the disk before the guest continues. So the store needs a file system that keeps its promise after `fsync`, and a slow one makes the guest wait. After 15 seconds, the VM ends.
- **`BootOrder`:** a new order that the guest sets stays, but the firmware sorts it at each start: the disks of the command line come first, in that order. TiVisor cannot turn this off yet.
- **Before you start the VM from an older copy of its disks, read [Start from the disks](#start-from-the-disks).** The store and the record are not a part of the disks.

## If the process with the variables fails

Without the arguments below, the VM ends at once, with the exit code 3. With them, it stays, and `tivisor reset` starts it again with another process for the variables.

**[`tivisor-launch`](launcher.md#uefi-variables) does the first part,** and only needs `--failure-timeout`. [The services for systemd](systemd.md#if-the-process-with-the-variables-fails) have both, and their page has the steps.

If another program starts the two, it has to create two connections. Each of them is a socket pair (`SOCK_SEQPACKET`):

- `tivisor-variables keep store --fd N --control-fd M` instead of `serve`. It starts `serve` itself, and starts it again when TiVisor asks for that through `M`, up to 100 times in all.
- `tivisor run` or `tivisor restore` with `--variables-with renew-fd=M,fd=N`, `--failure-timeout SECONDS` and `--api`. Without `--failure-timeout`, the VM ends as before when the process fails, so `renew-fd=` has no effect.
- Do not turn `SO_PASSRIGHTS` off for the socket pair of `M` and `renew-fd=`, if the kernel has this option: TiVisor gets the new connection through it.

What to expect:

- **The guest restarts as after a power cut.** What it had not written to its disks is lost. Every change of a variable that it was told to be stored is still there. The last one can be there even if the guest got no answer.
- The VM waits for `tivisor reset` as long as `--failure-timeout` says, and has the exit code 3 if nobody resets it in time. `tivisor status` shows `failed, but a reset can start their process again`. The reset can take more than a minute if something does not answer.
- **If the reset fails, the VM ends**, with the exit code 3, and nobody can try the reset again. The same is true if the process fails while the VM restarts, because no VM is there that could wait.
- The event `uefi_variables_not_renewable` (on the standard error of `tivisor`: `no other process can be started for the UEFI variables any more`) says that `keep` has ended, or that it does not start another process any more. The VM goes on, but the next failure ends it. Restart it with new processes when that is convenient.

## Save and restore such a VM

`tivisor save` works as for [every other VM](save-restore.md), and everything on that page applies here too. The saved data contain all UEFI variables. For a restore, start the process with the variables with `--for-restore`:

```sh
tivisor-variables serve store --socket variables.sock --peer-user "$(id -u)" --for-restore &
tivisor restore vm1.saved \
    --variables-with socket=variables.sock \
    --ownership record --ownership-claim continues \
    --disk disk.raw
```

- **Use `--for-restore` only for this.** With it, the VMM can replace all variables, also the keys, until the VM continues. The process waits 30 seconds for `tivisor restore`, and ends with the VM. Start it without this argument the next time.
- **`continues` is right if nothing has happened since the save.** The store has to have the variables of the save, and nothing about them changes. TiVisor refuses the restore if somebody has changed the store since then.
- **`rolled-back` is right after you have set all disks back to the moment of the save.** Leave the store and the record as they are. The VM gets the variables of the save, and the store gets them as its newest ones. So changes after the save are lost, also those of the keys and of the revocation list (dbx): make them again.
- **If `tivisor restore` ends before the VM has continued,** its messages tell what you can do. With the exit code 1, nothing has changed. If it had already asked for the variables, for example because you have pressed Ctrl+C at that moment, it depends on how it has ended. If the record is as before, the message says so, and the same command works again. That is the usual case with `continues`. If the message says instead that the record does not accept these saved data any more, for example because `tivisor-variables` has not answered or because you have used `rolled-back`, the disks are still the same, and the message has the ID of the saved data and tells what to do.

### After a restore that has not run the VM

If `tivisor restore` with `rolled-back` is killed at the wrong moment, or cannot write the record at its end, the record can name the variables of the save although the VM has never run with them. Then `tivisor restore` or the next `tivisor run` warns, and names two generations: the one that the restore has made, and the one from before. **There is no warning if it was killed at the last moment before the guest runs**, because the variables of the save are then in use like all others. So if a restore was killed, and the disks are newer than the save, make all changes of the keys after the save again, and install the updates of the dbx again. What to do depends on the disks:

- **They are from the moment of the save, and you want the saved VM:** use the same `tivisor restore` with `rolled-back` again.
- **They are from the moment of the save, and you give up what was in the memory of the guest:** use `tivisor run`. The variables of the save are the right ones.
- **The message names no generation from before:** no VM has run with this store yet. After `--new-store`, the variables from before were in the old store. If you still have that one, it can be the right one: go to [If TiVisor refuses to start a VM](#if-tivisor-refuses-to-start-a-vm) before you start the VM.
- **They are newer,** so the restore was a mistake: do not use the saved data. Go back to the variables from before, or the VM has old keys and an old revocation list. **This is only possible before the VM has run.** If it runs already, end it first. If `set-variables` or the next start then refuses the generation, it is gone: start the VM without this step, make all changes of the keys after the save again, and install the updates of the dbx again.

```sh
tivisor ownership show record                    # prints the line Revision
tivisor ownership set-variables record --revision REVISION --to GENERATION-FROM-BEFORE
```

Then start the VM with `tivisor run` and `--ownership-claim continues`.

## If the owner or the permissions of the store are wrong

`tivisor-variables` only uses a store that nobody else can change: the directory belongs to the user of `tivisor-variables`, with the permissions `0700`, and each file in it belongs to this user too, and nobody else may write to it. It refuses any other store, and changes nothing. The usual reason is that root has copied the store back from a backup.

**If the store is your own,** you do not need the steps below. The directory and all files in it have to belong to you, no VM may use it, and you have to know that nobody else has changed anything in it. Then correct the permissions, as yourself and **not as root**:

```sh
chmod 700 store
chmod 600 store/*
```

**All other commands in this section are for root,** so use for example `sudo -i` first. In them, the store is `/var/lib/tivisor/vm1/variables`, and its user and group are both `tivars-vm1`. If the main group of the user has another name, which `id -gn tivars-vm1` prints, use that one.

**They are only for a store in a directory that belongs to root:** in the whole path above the store, nobody but root may be able to write. Otherwise somebody could replace a directory while the commands run, and they would read or change other files of the host. If your store is somewhere else, for example in a home directory, do not use the commands there. Create such a directory, for example with `install -d -m 0711 /var/lib/tivisor /var/lib/tivisor/vm1`, and copy the store from the backup into it instead. Then use the steps, and start the VM with the new path.

If `tivisor-variables create` has refused a new, empty directory, this is enough, and then `create` again:

```sh
install -d -m 0700 -o tivars-vm1 -g tivars-vm1 /var/lib/tivisor/vm1/variables
```

For a store with files in it:

1. **Make sure that nothing uses the store.** The VM has ended ([how to check it with systemd](systemd.md#if-a-process-is-left)), nothing starts it by itself, and `pgrep -l -u tivars-vm1` prints nothing.

2. **Find out whether somebody else can have changed the store.** `ls -lan /var/lib/tivisor/vm1/variables` shows the owners and the permissions.

    - Somebody else can have changed it if another user than root and `tivars-vm1` can write to the directory or to a file, or owns one of them. If you are not certain that this user has changed nothing, for example because it is your own account, do not use this store. It could have other keys, and TiVisor cannot notice that. Go to [If TiVisor refuses to start a VM](#if-tivisor-refuses-to-start-a-vm), and treat this store as lost.
    - Except for `.` and `..`, each line has to begin with `-`, for a normal file, and the number after the permissions has to be 1. TiVisor puts no directories and no links into a store, so if there are any, treat it as lost too. A larger number means that the file has another name somewhere, and the copy in step 4 could give the user a file that is not its own. Only go on if you know that you have made all these names yourself, for example with `cp -al` for a backup, and use step 4 then, not step 3.

3. **If the directory and all files in it belong to the right user,** and only the permissions are wrong, let this user correct them:

    ```sh
    setpriv --reuid tivars-vm1 --regid tivars-vm1 --clear-groups \
        sh -c 'chmod 0700 /var/lib/tivisor/vm1/variables && chmod 0600 /var/lib/tivisor/vm1/variables/*'
    ```

    **Never use this `chmod` as root.** This user can have put a link into the directory, and `chmod` would change the file to which it leads.

4. **Otherwise, make a new copy,** and give it to the user only when it is complete. First make sure that `/var/lib/tivisor/vm1` contains no `variables.new` and no `variables.old`: give a `variables.old` from before another name.

    ```sh
    (
        set -e
        umask 077
        cd /var/lib/tivisor/vm1
        chown -h root:root variables
        chmod 0700 variables
        mkdir variables.new
        cp -RPT --no-preserve=mode variables variables.new
        chown -h tivars-vm1:tivars-vm1 variables.new/*
        chown -h tivars-vm1:tivars-vm1 variables.new
        sync
        mv -T variables variables.old
        mv -T variables.new variables
        sync
        echo "the store is ready"
    )
    ```

    **Keep the order.** First, root takes the old directory, so that nobody can replace a file in it while it is copied. The user gets the new directory last. After that, do not use `chmod`, `chown` or `cp` in it as root any more.

    **Only go on if it has printed `the store is ready`.** Otherwise, correct the reason of the error first. What to do next depends on the names in `/var/lib/tivisor/vm1`:

    | `variables` | `variables.new` | `variables.old` | What to do |
    |---|---|---|---|
    | yes | no | no | Nothing was copied. Use the commands of this step again |
    | yes | yes | no | The copy is perhaps not complete. Remove it with `rm -r /var/lib/tivisor/vm1/variables.new`, and use the commands of this step again |
    | no | yes | yes | The copy is complete. Use `mv -T /var/lib/tivisor/vm1/variables.new /var/lib/tivisor/vm1/variables`, and then `sync` |
    | yes | no | yes | Everything is in its place. Only use `sync` |

    In all other cases, a name is from before these commands: do not remove anything until you know what it is. **When you use the commands again, begin with this step, and not with step 3:** `variables` can belong to root now, which is right.

5. Start the VM in the usual way. This has not changed any variable, so the claims for the ownership record are the same as before. **If the store comes from a backup, first make sure that it is the newest one** ([how to find out](#2-find-out-which-ones-belong-together)): TiVisor refuses an older one only if the record is newer. When the VM runs, never use `variables.old` again, because the VM changes only the new one. When you have checked the VM, you can remove it with `rm -r /var/lib/tivisor/vm1/variables.old`.

## If TiVisor refuses to start a VM

A VM that keeps its UEFI variables consists of four things that have to fit to each other:

- its **disks**,
- its **store**, the directory with the UEFI variables,
- its **ownership record**, the directory of `--ownership`,
- and, if it was saved, its **saved data**.

If they do not fit, TiVisor refuses to start or to restore the VM. The VM has not run then, and its disks, its record, its saved data and the UEFI variables that it uses are as before. TiVisor cannot find out which of these things is right, so do the steps below in their order.

**Never set a disk, a store or a record back to an older copy only because the others are older.** The newest disks can be the only ones with the last work of the guest, and the newest store the only one with its last keys. A start or a restore with things that do not fit can destroy the file systems of the guest.

### 1. Keep everything as it is

1. Do not start or restore the VM, and turn off whatever does that by itself.
2. Make sure that the VM does not run on another host, and that nobody starts it there ([how to check it with systemd](systemd.md#if-a-process-is-left)).
3. Copy all four things to another place, each to its own directory. Do the same with all older copies that you find. Do not delete or overwrite any of them before the VM has run again and you have checked it.

### 2. Find out which ones belong together

**If the VM has run on two hosts, or with two copies of its record or store, since they were the same,** neither side is simply the newer one. Take the last line of the table in step 3. If both sides have used the same disks, the file systems of the guest are probably damaged.

**First the disks.** The VM has to continue from the moment of its disks, and everything else has to fit to that. The right ones are those with which the VM ran last, on any host. The only exception is that somebody has given up everything since an earlier moment on purpose, and has set all disks back to it.

**Then the others.** Answer these questions about the ones that you have now. The message has the numbers, and `tivisor ownership show DIR` prints what a record says.

| Question | How to find out |
|---|---|
| Is the **record** the last one? | It is the one that the last start of the VM has used, on any host. It is an older copy if it comes from a backup or a snapshot, or if the VM has run or was saved after this record was written. So look for all saved data and disks of the VM: **if some are newer than what the record says, the record is an older copy.** If the message warns about an older copy, find out what has happened before you go on. **If there is no warning, that proves nothing:** TiVisor cannot notice an older copy if the UEFI variables have not changed since then |
| Is the **store** the newest one? | It is the one that the last start of the VM has used, or in which somebody has changed the keys since then. Keep using it also if you have set the disks back: only this one has the last keys and the last revocation list. All generations of one store begin with the same 32 digits. After them comes the number: a larger one is newer, and the part before the `-` counts first. If two have the same number, but other digits at the end, the store was copied and both copies were used: take the last line of the table |
| Do the **saved data** fit to the disks? | `tivisor saved show DIR` prints the ID of the saved data in `DIR`, and runs nothing. **To the newest disks**, only those fit that the last record names in its line `Last saved VM`. If it says `none`, there are none, with one exception: at the end of the VM, `tivisor` could not write the record and said `The disks still fit to`. [This page](save-restore.md#preventing-that-a-vm-runs-twice) tells when that is still true. **All others** only fit to disks that were set back to exactly the moment of that save |

### 3. Do what applies

Read from the top, and take the first line that is certainly true. **If you are not sure about one of its conditions, take the last line.**

| | What is true | What to do |
|---|---|---|
| **a** | The disks are the newest ones, but the VM has run after the newest record that you have was written: it was started with another record, with another copy of this one, or without any record | Do not use this record any more, and not any saved data that it knows: the disks are newer than those. If the last record is certainly lost, [create a new record](#create-a-new-record), if the conditions there are true, and give the saved data up. Otherwise, the last line |
| **b** | The path of the store or of the record is wrong, its file system is not mounted, or it belongs to another VM. And the VM has not run with another record, or without any, after the right one was written | Use the right path. Start with `--ownership-claim continues` if the disks are the newest ones. If they were set back, go on with the next line |
| **c** | Somewhere there is a newer record, or a newer store, than the command has used | Use the newest ones from now on, and leave the disks as they are. Start with `--ownership-claim continues` if the disks are the newest ones. If they were set back, go on with the next line |
| **d** | The message says that the VM belongs to another host, or no record of this VM is left, not even an older copy | If the other host still works, start the VM there. You have found the right one if `tivisor ownership show` with this record prints `Host: this` on it. Otherwise, [create a new record](#create-a-new-record), if the conditions there are true. If they are not, the last line |
| **e** | You want to continue a saved VM, and its saved data fit to the disks | [Restore it](#restore-with-the-variables-of-the-save) |
| **f** | No store of this VM is left, not even an older copy, or all of them are damaged. And there are no saved data that fit to the disks, or you give up what was in the memory of the guest | [Give the VM a new store](#give-the-vm-a-new-store). It loses its UEFI variables |
| **g** | There are no saved data that fit to the disks, or you give up what was in the memory of the guest | [Start it from its disks](#start-from-the-disks) |
| **h** | The VM has run on two hosts or with two copies, something else is true, you are not sure, or TiVisor still refuses after one of the other lines | Do nothing with the VM, and keep all copies. This page has no steps for this case yet, for example for choosing one of several stores |

### Restore with the variables of the save

**Only if the saved data fit to the disks.** If the disks are the newest ones, the ID of the saved data has to be the one in the line `Last saved VM` of the last record. (A record that you have just [created](#create-a-new-record) knows none. The conditions there replace this.) Saved data with another ID are only right after all disks were set back to the moment of that save. TiVisor cannot check that.

1. `tivisor saved show DIR` prints the ID. Compare it first: `tivisor restore` prints it too, but does not wait for an answer.
2. Start `tivisor-variables serve` with `--for-restore`, also for a store that exists already.
3. **If the disks are the newest ones, first use `tivisor restore` with `--ownership-claim continues`.** It refuses all saved data but those that the record names, and changes nothing then. If it refuses because of the saved data, do not go on: look again which ones are right.
4. Use `--ownership-claim rolled-back` only if you have set the disks back, if the store or the record is new, or if step 3 has refused only because of the UEFI variables. They are then those of the save, with its keys and its revocation list (dbx).

- If you still have the store of this VM, use that. If it is lost, create an empty directory for a new one, and start `tivisor-variables serve` with `--new-store` in addition. If that attempt fails, use another empty directory for the next one. Never use the old store or a copy of it after that, even if somebody finds it later.
- If somebody has changed the keys or the revocation list after the save, make this change again.

### Start from the disks

The guest starts as after a power failure. What was in its memory at a save is lost, and none of its saved data can be used with these disks after that.

**If the disks are the newest ones, first use `tivisor run` with `--ownership-claim continues`,** if you have not done that yet with these things. It keeps the protection, and changes nothing if it refuses.

**If the store is the last one, use `tivisor run` with `--ownership-claim discards-saved`,** for disks that were set back, and to give up the VM in the line `Last saved VM` of the record. It gives the VM a new VM Generation ID. TiVisor still refuses an older store then, and changes nothing. If the VM is a service, [these are the steps](systemd.md#go-back-to-a-backup-or-replace-a-lost-record).

- **Use the newest store, also with older disks.** It has the last keys and the last revocation list (dbx). Do not set it back together with the disks.

**Only if the last store is lost,** use `tivisor run` with `--ownership-claim rolled-back`:

- Use the newest copy of the store that is left. TiVisor accepts an older one with this claim, if it is from the same store and the same owner number, and if the VM had already been started with this store when the copy was made. The keys and the revocation list are then old too: install the updates of the dbx again. Do not set the disks back for that.
- **If the store and the record are both older copies, nothing refuses and nothing warns,** for example after a snapshot of the whole host was set back. The keys and the revocation list are old then too. Install the updates of the dbx again.
- If the last record is lost, a choice of `tivisor ownership set-variables` that was made after your copy of it is lost too. Look at the keys in the guest, and make the change again.
- Never use the stores and the copies that you have not chosen again.

**Use `rolled-back` and `discards-saved` for this one command only**, also after a restore, and never write them into anything that starts the VM by itself. `rolled-back` turns off the protection against old copies, and `discards-saved` gives up a saved VM.

### Give the VM a new store

**All UEFI variables of the VM are lost:** its boot order, names of boot loaders, settings of the firmware, and what programs in the guest have stored there. With a later version, also its keys and the revocation list (dbx). The disks stay as they are. If the boot loader of the guest is only at a place that a variable has named, and not at `\EFI\BOOT\BOOTX64.EFI`, the VM does not find it any more.

1. Check once more that no store of this VM is left, on any host and in any backup. **After these steps, never use an old store or a copy of it again, even if somebody finds it later.** TiVisor refuses it then, because its first 32 digits are different.
2. Create a store in an empty directory: `mkdir -m 0700 NEW`, then `tivisor-variables create NEW --template none`. It prints the generation.
3. `tivisor ownership show DIR` prints the line `Revision`, for the record in `DIR`.
4. `tivisor ownership set-variables DIR --revision REVISION --to GENERATION`, with the values from 3 and 2. If the record has a `Last saved VM`, this refuses. Add `--discard-saved` only if you give up what was in the memory of the guest: that saved VM can never be used again. If it says that the record was changed, find out who has done that before you try again.
5. Start the VM with the new store. Use `--ownership-claim continues` if the disks are the newest ones. If they were set back, or if you have used `--discard-saved`, use `discards-saved`, for this one start only.

### Create a new record

**This turns off the protection against running the VM twice, and two VMs with the same disks destroy them.** A VM with the old record and one with the new record do not notice each other. Do it only if all of this is true:

- The host that the record names, and each other host that has ever run the VM, can never start it again. It is not enough that you cannot reach a host: switch it off, or take its access to the disks away.
- These are the newest disks, or all of them were set back on purpose.

Then:

1. Move the directory of the old record, on all hosts, to where nothing uses it to start the VM. Keep it.
2. Create a new one with `tivisor ownership create`, in another directory.
3. **Only if you want what was in the memory of the guest at a save, and these saved data fit to the disks:** the new record does not know any, so you have to be certain that the VM has not run after that save, on any host. Then [restore the VM](#restore-with-the-variables-of-the-save) with the new record, and with an empty directory for a new store. Do not use `tivisor run` before that. Otherwise, give the saved data up, and go on with step 4.
4. Use `tivisor run` with the new record, the last store of the VM, and `--ownership-claim discards-saved`. **It refuses, because the new record knows no variables,** and shows those of the store in the line that begins with `store: variables`. If you have an older copy of the record, `tivisor ownership show` prints its line `Variables`: the first 32 digits must be the same, and the number after them, which is hexadecimal, must not be larger than that of the store. **If the numbers are the same, all digits after the last colon must be the same too.** If they are not, both copies of a store were used: stop here, and take the last line of [the table](#3-do-what-applies). TiVisor cannot warn you, because the new record knows no variables. [This page](systemd.md#the-ownership-record-is-lost) has an example.
5. `tivisor ownership show DIR` prints the line `Revision` of the new record. Then use `tivisor ownership set-variables DIR --revision REVISION --to GENERATION`, with what step 4 has shown after `store: variables` as `GENERATION`. Use the command of step 4 again.
